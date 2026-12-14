// Interactive charts: zoom, pan, full screen, settings, comparing points, drawing, and
// buy/sell markers that are all shown. It works on a group of Chart.js line charts that
// share their x axis. x is a bar number, or a time for charts that have no bars.
'use strict';

const ChartKit = (() => {
  const SETTINGS_KEY = 'ezt.chart.settings';
  const DEFAULTS = { grid: true, crosshair: true, readout: true, trades: true, prices: false, log: false, equity: true, drawdown: true };
  const settings = { ...DEFAULTS };
  try { Object.assign(settings, JSON.parse(localStorage.getItem(SETTINGS_KEY) || '{}')); } catch (e) { /* defaults */ }

  const groups = new Set();
  const memory = new Map(); // key -> what survives a redraw: zoom, pinned points, tool
  const TOOLS = [
    ['pan', '✋ Pan', 'Drag to move along time. Drag the price scale to stretch it.'],
    ['compare', '⌖ Compare', 'Click points to compare their dates and values'],
    ['line', '╱ Line', 'Drag to draw a line'],
    ['level', '― Level', 'Click to draw a horizontal line'],
    ['box', '▭ Box', 'Drag to draw a box'],
    ['text', 'T Note', 'Click to write a note'],
    ['erase', '⌫ Erase', 'Click a drawing to remove it'],
  ];
  const DRAW_COLOR = '#e6b422';
  const BUY = '#2fcf7a';
  const SELL = '#ff5c5c';

  const node = (tag, props = {}, ...children) => {
    const n = Object.assign(document.createElement(tag), props);
    n.append(...children);
    return n;
  };
  const button = (text, title, onclick) => node('button', { type: 'button', className: 'ck-btn', textContent: text, title, onclick });
  const num = (v) => (Math.abs(v) >= 10000 ? Math.round(v).toLocaleString() : v.toLocaleString(undefined, { maximumFractionDigits: 2 }));
  const percent = (a, b) => (b ? `${a >= b ? '+' : ''}${(((a - b) / Math.abs(b)) * 100).toFixed(2)}%` : '–');

  /** Index of the last item of `list` (sorted by x) at or before `x`, or 0. */
  function indexAt(list, x) {
    let lo = 0;
    let hi = list.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (list[mid].x <= x) lo = mid;
      else hi = mid - 1;
    }
    return lo;
  }

  function nearest(list, x) {
    if (!list.length) return null;
    const i = indexAt(list, x);
    const next = list[i + 1];
    return next && next.x - x < x - list[i].x ? next : list[i];
  }

  class Group {
    /**
     * o: { key, identity, box, charts: [{ chart, name, log, hideable, compare }],
     *      bars: true when x is a bar number, labelOf(x), xOf(label), onRange(min, max) }
     */
    constructor(o) {
      this.o = o;
      this.full = [0, 1];
      this.hover = null;
      this.drag = null;
      this.pointers = new Map();
      let m = memory.get(o.key);
      if (!m || m.identity !== o.identity) {
        m = { identity: o.identity, view: null, pins: [], tool: m ? m.tool : 'pan' };
        memory.set(o.key, m);
      }
      this.m = m;
      this.buildBar();
      this.readout = node('div', { className: 'ck-readout', hidden: true });
      this.table = node('div', { className: 'ck-pins', hidden: true });
      o.box.append(this.readout, this.table);
      for (const c of o.charts) this.attach(c);
      this.onKey = (ev) => {
        if (ev.key === 'Escape' && o.box.classList.contains('ck-expanded')) this.expand(false);
      };
      document.addEventListener('keydown', this.onKey);
      groups.add(this);
    }

    attach(c) {
      const chart = c.chart;
      chart.$ck = { group: this, spec: c, y: null, markers: [], drawings: this.load(c) };
      chart.options.plugins.tooltip.enabled = false;
      const y = chart.options.scales.y;
      // A logarithmic scale otherwise crowds its labels at one end: space them evenly.
      y.afterBuildTicks = (scale) => {
        if (scale.type !== 'logarithmic' || !(scale.min > 0)) return;
        const step = Math.pow(scale.max / scale.min, 1 / 5);
        scale.ticks = [0, 1, 2, 3, 4, 5].map((i) => ({ value: scale.min * step ** i }));
      };
      const canvas = chart.canvas;
      canvas.style.touchAction = 'pan-y';
      const on = (type, fn, options) => canvas.addEventListener(type, fn, options);
      chart.$ck.listeners = [
        ['pointerdown', (e) => this.down(chart, e)],
        ['pointermove', (e) => this.move(chart, e)],
        ['pointerup', (e) => this.up(chart, e)],
        ['pointercancel', (e) => { this.pointers.delete(e.pointerId); this.drag = null; }],
        ['pointerleave', () => { if (!this.drag) { this.hover = null; this.readout.hidden = true; this.redraw(); } }],
        ['dblclick', () => this.reset()],
      ];
      for (const [type, fn] of chart.$ck.listeners) on(type, fn);
      const wheel = (e) => this.wheel(chart, e);
      chart.$ck.listeners.push(['wheel', wheel]);
      on('wheel', wheel, { passive: false });
    }

    destroy() {
      document.removeEventListener('keydown', this.onKey);
      for (const { chart } of this.o.charts) {
        if (!chart.$ck) continue;
        for (const [type, fn] of chart.$ck.listeners) chart.canvas && chart.canvas.removeEventListener(type, fn);
        delete chart.$ck;
      }
      this.bar.remove();
      this.readout.remove();
      this.table.remove();
      groups.delete(this);
    }

    // ---- the toolbar -----------------------------------------------------------

    buildBar() {
      const tools = node('span', { className: 'ck-group' });
      this.toolButtons = TOOLS.map(([id, text, title]) => {
        const b = button(text, title, () => { this.m.tool = id; this.showTool(); });
        b.dataset.tool = id;
        tools.append(b);
        return b;
      });
      const zoom = node('span', { className: 'ck-group' },
        button('＋', 'Zoom in (pinch, or ⌘/Ctrl + scroll)', () => this.zoom(0.6)),
        button('－', 'Zoom out', () => this.zoom(1 / 0.6)),
        button('Fit', 'Show everything (or double-click a chart)', () => this.reset()));
      const edit = node('span', { className: 'ck-group' },
        button('Undo', 'Remove the last drawing', () => this.undo()),
        button('Clear', 'Remove all drawings and compared points', () => this.clear()));
      this.panel = node('div', { className: 'ck-settings', hidden: true });
      const boxes = [
        ['grid', 'Grid lines'], ['crosshair', 'Crosshair'], ['readout', 'Values under the pointer'], ['trades', 'Buy and sell markers'],
        ['prices', 'Prices next to the markers'], ['log', 'Logarithmic scale'], ['equity', 'Show the second chart'], ['drawdown', 'Show the drawdown chart'],
      ];
      this.checks = boxes.map(([id, text]) => {
        const input = node('input', { type: 'checkbox', checked: settings[id] });
        input.onchange = () => set(id, input.checked);
        this.panel.append(node('label', {}, input, document.createTextNode(text)));
        return [id, input];
      });
      const gear = node('span', { className: 'ck-group ck-gear' },
        button('⚙ Settings', 'Grid, markers, scale and what is shown', () => { this.panel.hidden = !this.panel.hidden; }),
        this.panel);
      this.expandButton = button('⛶ Expand', 'Fill the window (Esc to go back)', () => this.expand(!this.o.box.classList.contains('ck-expanded')));
      this.status = node('span', { className: 'ck-status', role: 'status' });
      this.extra = node('span', { className: 'ck-group' });
      this.bar = node('div', { className: 'ck-bar' }, this.extra, tools, zoom, edit, gear, this.expandButton, this.status);
      this.o.box.prepend(this.bar);
      this.showTool();
    }

    showTool() {
      for (const b of this.toolButtons) b.setAttribute('aria-pressed', String(b.dataset.tool === this.m.tool));
      for (const { chart } of this.o.charts) if (chart.canvas) chart.canvas.style.cursor = this.m.tool === 'pan' ? 'grab' : this.m.tool === 'erase' ? 'pointer' : 'crosshair';
    }

    expand(on) {
      this.o.box.classList.toggle('ck-expanded', on);
      this.expandButton.textContent = on ? '✕ Close' : '⛶ Expand';
    }

    // ---- what is shown ---------------------------------------------------------

    /**
     * Call after the charts' data changed: `min` and `max` are the whole x range. `period`, if
     * given, says which dates the data covers: what was zoomed or pinned on other dates is dropped.
     */
    setData(min, max, period) {
      if (period !== undefined) {
        if (this.m.period !== undefined && this.m.period !== period) {
          this.m.view = null;
          this.m.pins = [];
          for (const { chart } of this.o.charts) if (chart.$ck) chart.$ck.y = null;
        }
        this.m.period = period;
      }
      const old = this.full;
      this.full = [min, Math.max(max, min + (this.o.bars ? 1 : 1e-9))];
      const v = this.m.view;
      // A view that ends at the newest point follows it.
      if (v && v[1] >= old[1] - 1e-9 && this.full[1] > old[1] && old[1] > 1) this.m.view = [v[0] + this.full[1] - old[1], this.full[1]];
      // A view reaching past the data (which got shorter) would show mostly nothing.
      const now = this.m.view;
      if (now && (now[0] < this.full[0] - 1e-9 || now[1] > this.full[1] + 1e-9)) this.m.view = null;
      this.apply();
    }

    range() { return this.m.view || this.full; }

    setView(min, max) {
      const [a, b] = this.full;
      const least = this.o.bars ? Math.min(5, b - a) : (b - a) / 1000;
      let span = Math.min(Math.max(max - min, least), b - a);
      let from = Math.min(Math.max(min - (span - (max - min)) / 2, a), b - span);
      this.m.view = span >= b - a - 1e-9 ? null : [from, from + span];
      this.apply();
    }

    zoom(factor, anchor) {
      const [a, b] = this.range();
      const at = anchor === undefined ? (a + b) / 2 : anchor;
      this.setView(at - (at - a) * factor, at + (b - at) * factor);
    }

    /** Brings `x` to the middle, zoomed in enough to see it. */
    focus(x) {
      const span = this.o.bars ? Math.min(60, this.full[1] - this.full[0]) : (this.full[1] - this.full[0]) / 8;
      this.hover = x;
      this.setView(x - span / 2, x + span / 2);
    }

    reset() {
      this.m.view = null;
      for (const { chart } of this.o.charts) if (chart.$ck) chart.$ck.y = null;
      this.apply();
    }

    /** `markers`: [{ x, y, side: 'buy' | 'sell', text }] for one of the charts. */
    setMarkers(chart, markers) {
      if (chart.$ck) chart.$ck.markers = markers.slice().sort((p, q) => p.x - q.x);
    }

    apply() {
      const [min, max] = this.range();
      for (const { chart, name, log, hideable, fixedMax } of this.o.charts) {
        if (!chart.$ck) continue;
        const x = chart.options.scales.x;
        const y = chart.options.scales.y;
        x.min = min;
        x.max = max;
        x.grid.display = settings.grid;
        y.grid.display = settings.grid;
        const type = log && settings.log ? 'logarithmic' : 'linear';
        if (y.type !== type) { y.type = type; chart.$ck.y = null; }
        y.min = chart.$ck.y ? chart.$ck.y[0] : undefined;
        y.max = chart.$ck.y ? chart.$ck.y[1] : fixedMax;
        y.grace = chart.$ck.y || fixedMax !== undefined ? 0 : '6%';
        if (hideable) chart.canvas.parentElement.hidden = !settings[hideable];
        chart.update('none');
      }
      if (this.o.onRange) this.o.onRange(min, max);
      this.count();
      this.showPins();
    }

    redraw() {
      for (const { chart } of this.o.charts) if (chart.$ck && chart.canvas.offsetParent) chart.draw();
    }

    count() {
      const [min, max] = this.range();
      let all = 0;
      let seen = 0;
      for (const { chart } of this.o.charts) {
        const list = chart.$ck ? chart.$ck.markers : [];
        if (!list.length) continue;
        all = list.length;
        seen = list.filter((t) => t.x >= min && t.x <= max).length;
        break;
      }
      this.status.textContent = all ? `${seen === all ? all : `${seen} of ${all}`} buys and sells in view` : '';
    }

    // ---- the pointer -----------------------------------------------------------

    point(chart, e) {
      const r = chart.canvas.getBoundingClientRect();
      const px = e.clientX - r.left;
      const py = e.clientY - r.top;
      const a = chart.chartArea;
      return {
        px, py,
        x: chart.scales.x.getValueForPixel(px),
        y: chart.scales.y.getValueForPixel(py),
        inside: px >= a.left && px <= a.right && py >= a.top && py <= a.bottom,
        onScale: px < a.left && py >= a.top && py <= a.bottom,
      };
    }

    snap(x) { return this.o.bars ? Math.round(x) : x; }

    wheel(chart, e) {
      const p = this.point(chart, e);
      const expanded = this.o.box.classList.contains('ck-expanded');
      const step = Math.exp(Math.max(-60, Math.min(60, e.deltaY)) * 0.006);
      if (p.onScale) {
        e.preventDefault();
        this.stretch(chart, (step - 1) * (chart.chartArea.height / 2));
      } else if (p.inside && (e.ctrlKey || e.metaKey || (expanded && Math.abs(e.deltaY) >= Math.abs(e.deltaX)))) {
        e.preventDefault();
        this.zoom(step, p.x);
      } else if (p.inside && this.m.view && Math.abs(e.deltaX) > Math.abs(e.deltaY)) {
        e.preventDefault();
        this.pan(chart, -e.deltaX);
      }
    }

    pan(chart, dx) {
      const [a, b] = this.range();
      const shift = (-dx / chart.chartArea.width) * (b - a);
      const span = b - a;
      const from = Math.min(Math.max(a + shift, this.full[0]), this.full[1] - span);
      if (this.m.view) this.setView(from, from + span);
    }

    /** Stretches the value scale by `d` pixels at each end. */
    stretch(chart, d) {
      const s = chart.scales.y;
      const a = chart.chartArea;
      const high = s.getValueForPixel(a.top - d);
      const low = s.getValueForPixel(a.bottom + d);
      if (Number.isFinite(low) && Number.isFinite(high) && high > low) {
        chart.$ck.y = [low, high];
        this.apply();
      }
    }

    down(chart, e) {
      const p = this.point(chart, e);
      if (!p.inside && !p.onScale) return;
      this.panel.hidden = true;
      this.pointers.set(e.pointerId, p);
      chart.canvas.setPointerCapture(e.pointerId);
      if (this.pointers.size === 2) {
        const [q, r] = [...this.pointers.values()];
        this.drag = { kind: 'pinch', gap: Math.abs(q.px - r.px) || 1 };
        return;
      }
      const tool = this.m.tool;
      if (p.onScale) this.drag = { kind: 'scale', py: p.py };
      else if (tool === 'pan') this.drag = { kind: 'pan', px: p.px, py: p.py };
      else if (tool === 'line' || tool === 'box') this.drag = { kind: 'draw', chart, shape: { type: tool, x1: this.snap(p.x), y1: p.y, x2: this.snap(p.x), y2: p.y } };
      else this.drag = { kind: 'click', px: p.px, py: p.py };
    }

    move(chart, e) {
      const p = this.point(chart, e);
      if (this.pointers.has(e.pointerId)) this.pointers.set(e.pointerId, p);
      const d = this.drag;
      if (d && d.kind === 'pinch' && this.pointers.size === 2) {
        const [q, r] = [...this.pointers.values()];
        const gap = Math.abs(q.px - r.px) || 1;
        this.zoom(d.gap / gap, chart.scales.x.getValueForPixel((q.px + r.px) / 2));
        d.gap = gap;
        return;
      }
      if (d && d.kind === 'pan') {
        const dx = p.px - d.px;
        const dy = p.py - d.py;
        d.px = p.px;
        d.py = p.py;
        const s = chart.scales.y;
        const a = chart.chartArea;
        // A scale that was stretched by hand also moves up and down.
        if (chart.$ck.y && dy) chart.$ck.y = [s.getValueForPixel(a.bottom - dy), s.getValueForPixel(a.top - dy)];
        if (this.m.view) this.pan(chart, dx);
        else if (chart.$ck.y) this.apply();
      } else if (d && d.kind === 'scale') {
        this.stretch(chart, p.py - d.py);
        d.py = p.py;
      } else if (d && d.kind === 'draw') {
        d.shape.x2 = this.snap(p.x);
        d.shape.y2 = p.y;
      }
      this.hover = p.inside ? this.snap(p.x) : null;
      this.showReadout(chart, p, e);
      this.redraw();
    }

    up(chart, e) {
      const p = this.point(chart, e);
      this.pointers.delete(e.pointerId);
      const d = this.drag;
      this.drag = null;
      if (!d) return;
      if (d.kind === 'draw') {
        const s = d.shape;
        if (Math.abs(chart.scales.x.getPixelForValue(s.x2) - chart.scales.x.getPixelForValue(s.x1)) > 3 || Math.abs(chart.scales.y.getPixelForValue(s.y2) - chart.scales.y.getPixelForValue(s.y1)) > 3) this.add(chart, s);
      } else if (d.kind === 'click' && p.inside && Math.abs(p.px - d.px) < 5) {
        const tool = this.m.tool;
        if (tool === 'compare') this.pin(this.snap(p.x));
        else if (tool === 'level') this.add(chart, { type: 'level', y1: p.y });
        else if (tool === 'text') this.note(chart, p, e);
        else if (tool === 'erase') this.erase(chart, p);
      }
      this.redraw();
    }

    showReadout(chart, p, e) {
      if (!settings.readout || !p.inside || this.drag) {
        this.readout.hidden = true;
        return;
      }
      const x = this.snap(p.x);
      this.readout.textContent = '';
      this.readout.append(node('b', { textContent: this.o.labelOf(x) }));
      chart.data.datasets.forEach((set, i) => {
        if (!chart.isDatasetVisible(i) || set.marks) return;
        const at = nearest(chart.data.datasets[i].data, x);
        if (!at) return;
        const line = node('div', {}, node('i', {}), document.createTextNode(`${set.label}: ${num(at.y)}`));
        line.firstChild.style.background = set.borderColor;
        this.readout.append(line);
      });
      if (settings.trades) {
        const near = chart.$ck.markers.filter((t) => Math.abs(chart.scales.x.getPixelForValue(t.x) - p.px) <= 6);
        for (const t of near.slice(0, 10)) this.readout.append(node('div', { className: t.side === 'buy' ? 'ck-buy' : 'ck-sell', textContent: `${t.side === 'buy' ? '▲' : '▼'} ${t.text}` }));
        if (near.length > 10) this.readout.append(node('div', { textContent: `… ${near.length - 10} more: zoom in` }));
      }
      const host = this.o.box.getBoundingClientRect();
      this.readout.hidden = false;
      const w = this.readout.offsetWidth;
      let left = e.clientX - host.left + 14;
      if (left + w > host.width) left = e.clientX - host.left - w - 14;
      this.readout.style.left = Math.max(0, left) + 'px';
      this.readout.style.top = (e.clientY - host.top + this.o.box.scrollTop + 14) + 'px';
    }

    // ---- compared points -------------------------------------------------------

    pin(x) {
      const i = this.m.pins.indexOf(x);
      if (i >= 0) this.m.pins.splice(i, 1);
      else this.m.pins.push(x);
      this.m.pins.sort((a, b) => a - b);
      this.showPins();
      this.redraw();
    }

    showPins() {
      const pins = this.m.pins.filter((x) => x >= this.full[0] && x <= this.full[1]);
      this.table.hidden = !pins.length;
      this.table.textContent = '';
      if (!pins.length) return;
      const head = node('tr', {}, node('th', { textContent: 'Compared points' }));
      pins.forEach((x, i) => {
        const remove = button('✕', 'Remove this point', () => this.pin(x));
        head.append(node('th', {}, document.createTextNode(`${i + 1} · ${this.o.labelOf(x)} `), remove));
      });
      const rows = [head];
      for (const { chart, compare } of this.o.charts) {
        if (!compare || !chart.$ck) continue;
        chart.data.datasets.forEach((set, i) => {
          if (!chart.isDatasetVisible(i) || set.marks) return;
          const values = pins.map((x) => (nearest(chart.data.datasets[i].data, x) || {}).y);
          const row = node('tr', {}, node('td', { textContent: set.label }));
          values.forEach((v, k) => {
            const cell = node('td', { textContent: v === undefined ? '–' : num(v) });
            if (k && v !== undefined) {
              const last = `${percent(v, values[k - 1])} from ${k}`;
              const first = k > 1 ? `, ${percent(v, values[0])} from 1` : '';
              cell.append(node('small', { className: v >= values[k - 1] ? 'ck-buy' : 'ck-sell', textContent: ` ${last}${first}` }));
            }
            row.append(cell);
          });
          rows.push(row);
        });
      }
      if (pins.length > 1) {
        const row = node('tr', {}, node('td', { textContent: this.o.bars ? 'Bars between' : 'Time between' }), node('td', { textContent: '' }));
        for (let k = 1; k < pins.length; k++) {
          const gap = pins[k] - pins[k - 1];
          row.append(node('td', { textContent: this.o.bars ? String(Math.round(gap)) : gap >= 3600 ? `${(gap / 3600).toFixed(1)} h` : `${Math.round(gap / 60)} min` }));
        }
        rows.push(row);
      }
      this.table.append(node('table', {}, ...rows));
    }

    // ---- drawings --------------------------------------------------------------

    // Saved by date rather than bar number, so they stay put when the range changes.
    storeKey(c) { return `ezt.chart.draw.${this.o.key}.${this.o.identity}.${c.name}`; }

    load(c) {
      try { return JSON.parse(localStorage.getItem(this.storeKey(c)) || '[]'); } catch (e) { return []; }
    }

    save(chart) {
      try { localStorage.setItem(this.storeKey(chart.$ck.spec), JSON.stringify(chart.$ck.drawings)); } catch (e) { /* kept until the page closes */ }
    }

    add(chart, s) {
      const d = { type: s.type, y1: s.y1, y2: s.y2, text: s.text, at: Date.now() };
      if (s.x1 !== undefined) d.a = this.o.bars ? this.o.labelOf(s.x1) : s.x1;
      if (s.x2 !== undefined) d.b = this.o.bars ? this.o.labelOf(s.x2) : s.x2;
      chart.$ck.drawings.push(d);
      this.save(chart);
    }

    /** A saved drawing in this chart's x values, or null when its dates are not loaded. */
    place(d) {
      const xOf = (v) => (v === undefined ? undefined : this.o.bars ? this.o.xOf(v) : v);
      const x1 = xOf(d.a);
      const x2 = xOf(d.b);
      if ((d.a !== undefined && x1 === undefined) || (d.b !== undefined && x2 === undefined)) return null;
      return { ...d, x1, x2 };
    }

    note(chart, p, e) {
      const host = this.o.box.getBoundingClientRect();
      const input = node('input', { className: 'ck-note', maxLength: 80, placeholder: 'Note, then Enter' });
      input.style.left = e.clientX - host.left + 'px';
      input.style.top = e.clientY - host.top + this.o.box.scrollTop - 10 + 'px';
      let done = false;
      const finish = (keep) => {
        if (done) return;
        done = true;
        const text = input.value.trim();
        input.remove();
        if (keep && text && chart.$ck) { this.add(chart, { type: 'text', x1: this.snap(p.x), y1: p.y, text }); this.redraw(); }
      };
      input.onkeydown = (k) => {
        k.stopPropagation();
        if (k.key === 'Enter') finish(true);
        else if (k.key === 'Escape') finish(false);
      };
      input.onblur = () => finish(true);
      this.o.box.append(input);
      setTimeout(() => input.focus(), 0);
    }

    erase(chart, p) {
      const X = (v) => chart.scales.x.getPixelForValue(v);
      const Y = (v) => chart.scales.y.getPixelForValue(v);
      const far = (d) => {
        const s = this.place(d);
        if (!s) return Infinity;
        if (s.type === 'level') return Math.abs(p.py - Y(s.y1));
        if (s.type === 'text') return Math.hypot(Math.max(0, X(s.x1) - p.px, p.px - X(s.x1) - s.text.length * 7), p.py - Y(s.y1));
        const [ax, ay, bx, by] = [X(s.x1), Y(s.y1), X(s.x2), Y(s.y2)];
        if (s.type === 'box') return segments([[ax, ay, bx, ay], [bx, ay, bx, by], [bx, by, ax, by], [ax, by, ax, ay]], p);
        return segments([[ax, ay, bx, by]], p);
      };
      const list = chart.$ck.drawings;
      let best = -1;
      list.forEach((d, i) => { if (far(d) <= 8 && (best < 0 || far(d) < far(list[best]))) best = i; });
      if (best >= 0) { list.splice(best, 1); this.save(chart); }
    }

    undo() {
      let last = null;
      for (const { chart } of this.o.charts) {
        const d = chart.$ck && chart.$ck.drawings[chart.$ck.drawings.length - 1];
        if (d && (!last || d.at > last.at)) last = { chart, at: d.at };
      }
      if (!last) return;
      last.chart.$ck.drawings.pop();
      this.save(last.chart);
      this.redraw();
    }

    clear() {
      this.m.pins.length = 0;
      for (const { chart } of this.o.charts) if (chart.$ck) { chart.$ck.drawings.length = 0; this.save(chart); }
      this.showPins();
      this.redraw();
    }
  }

  function segments(list, p) {
    return Math.min(...list.map(([ax, ay, bx, by]) => {
      const len = (bx - ax) ** 2 + (by - ay) ** 2;
      const t = len ? Math.max(0, Math.min(1, ((p.px - ax) * (bx - ax) + (p.py - ay) * (by - ay)) / len)) : 0;
      return Math.hypot(p.px - ax - t * (bx - ax), p.py - ay - t * (by - ay));
    }));
  }

  // ---- drawn on top of each chart ----------------------------------------------

  // Buys point up from under the price and sells down from above it, so one never hides the
  // other. Markers of one side that would overlap are stacked, and none is left out.
  function drawMarkers(chart, ctx) {
    const { chartArea: a, scales: { x, y } } = chart;
    const placed = { buy: [], sell: [] };
    const labelled = { buy: -Infinity, sell: -Infinity };
    // A click on "Buy" or "Sell" in the legend hides that side.
    const shown = { buy: true, sell: true };
    chart.data.datasets.forEach((s, i) => { if (s.marks) shown[s.marks] = chart.isDatasetVisible(i); });
    for (const t of chart.$ck.markers) {
      if (t.x < x.min || t.x > x.max || !shown[t.side]) continue;
      const px = x.getPixelForValue(t.x);
      const py = y.getPixelForValue(t.y);
      const dir = t.side === 'buy' ? 1 : -1;
      const near = placed[t.side].filter((q) => px - q.px < 8 && Math.abs(py - q.base) < 30);
      const level = near.length ? Math.max(...near.map((q) => q.level)) + 1 : 0;
      placed[t.side].push({ px, base: py, level });
      if (placed[t.side].length > 40) placed[t.side].shift();
      // A tall stack starts a second column inside the chart instead of leaving it.
      const room = Math.max(1, Math.floor((dir > 0 ? a.bottom - py : py - a.top) / 7));
      const tip = Math.min(a.bottom - 11, Math.max(a.top + 11, py + dir * (level % room) * 8));
      const side = px + Math.floor(level / room) * 6;
      ctx.beginPath();
      ctx.moveTo(side, tip);
      ctx.lineTo(side - 6.5, tip + dir * 11);
      ctx.lineTo(side + 6.5, tip + dir * 11);
      ctx.closePath();
      ctx.fillStyle = dir > 0 ? BUY : SELL;
      ctx.strokeStyle = '#120d0a';
      ctx.lineWidth = 1;
      ctx.fill();
      ctx.stroke();
      if (settings.prices && px - labelled[t.side] >= 40) {
        labelled[t.side] = px;
        ctx.fillStyle = dir > 0 ? BUY : SELL;
        ctx.textAlign = 'center';
        ctx.textBaseline = dir > 0 ? 'top' : 'bottom';
        ctx.fillText(num(t.y), px, tip + dir * 12);
      }
    }
  }

  function drawShape(chart, ctx, s) {
    const { chartArea: a, scales: { x, y } } = chart;
    const X = (v) => x.getPixelForValue(v);
    const Y = (v) => y.getPixelForValue(v);
    ctx.strokeStyle = DRAW_COLOR;
    ctx.fillStyle = DRAW_COLOR;
    ctx.lineWidth = 1.5;
    ctx.beginPath();
    if (s.type === 'level') {
      ctx.moveTo(a.left, Y(s.y1));
      ctx.lineTo(a.right, Y(s.y1));
      ctx.stroke();
      ctx.textAlign = 'right';
      ctx.textBaseline = 'bottom';
      ctx.fillText(num(s.y1), a.right - 2, Y(s.y1) - 2);
    } else if (s.type === 'text') {
      ctx.textAlign = 'left';
      ctx.textBaseline = 'middle';
      ctx.fillText(s.text, X(s.x1), Y(s.y1));
    } else if (s.type === 'box') {
      ctx.strokeRect(X(s.x1), Y(s.y1), X(s.x2) - X(s.x1), Y(s.y2) - Y(s.y1));
      ctx.globalAlpha = 0.1;
      ctx.fillRect(X(s.x1), Y(s.y1), X(s.x2) - X(s.x1), Y(s.y2) - Y(s.y1));
      ctx.globalAlpha = 1;
    } else {
      ctx.moveTo(X(s.x1), Y(s.y1));
      ctx.lineTo(X(s.x2), Y(s.y2));
      ctx.stroke();
      ctx.textAlign = 'left';
      ctx.textBaseline = 'bottom';
      ctx.fillText(percent(s.y2, s.y1), X(s.x2) + 4, Y(s.y2));
    }
  }

  const plugin = {
    id: 'chartkit',
    afterDatasetsDraw(chart) {
      const ck = chart.$ck;
      if (!ck) return;
      const g = ck.group;
      const { ctx, chartArea: a, scales: { x } } = chart;
      ctx.save();
      ctx.beginPath();
      // A little wider than the plot, so a marker on the first or last bar is whole.
      ctx.rect(a.left - 7, a.top, a.width + 14, a.height);
      ctx.clip();
      ctx.font = '11px system-ui, sans-serif';
      for (const d of ck.drawings) { const s = g.place(d); if (s) drawShape(chart, ctx, s); }
      if (g.drag && g.drag.kind === 'draw' && g.drag.chart === chart) drawShape(chart, ctx, g.drag.shape);
      if (settings.trades) drawMarkers(chart, ctx);
      const upright = (v, color, dash) => {
        if (v < x.min || v > x.max) return false;
        ctx.strokeStyle = color;
        ctx.lineWidth = 1;
        ctx.setLineDash(dash);
        ctx.beginPath();
        ctx.moveTo(x.getPixelForValue(v), a.top);
        ctx.lineTo(x.getPixelForValue(v), a.bottom);
        ctx.stroke();
        ctx.setLineDash([]);
        return true;
      };
      g.m.pins.forEach((v, i) => {
        if (!upright(v, '#5aa2ff', [4, 3])) return;
        ctx.fillStyle = '#5aa2ff';
        ctx.textAlign = 'left';
        ctx.textBaseline = 'top';
        ctx.fillText(String(i + 1), x.getPixelForValue(v) + 3, a.top + 2);
      });
      if (settings.crosshair && g.hover !== null) upright(g.hover, '#9c908788', [2, 3]);
      ctx.restore();
    },
  };

  function set(id, value) {
    settings[id] = value;
    try { localStorage.setItem(SETTINGS_KEY, JSON.stringify(settings)); } catch (e) { /* for this page only */ }
    for (const g of groups) {
      for (const [key, input] of g.checks) input.checked = settings[key];
      g.apply();
    }
  }

  let registered = false;
  return {
    create(o) {
      if (!registered) { window.Chart.register(plugin); registered = true; }
      return new Group(o);
    },
  };
})();
