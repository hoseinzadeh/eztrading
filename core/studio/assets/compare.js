// The Compare view: backtests several strategies on the same prices and draws them together.
// Uses the helpers of app.js ($, el, api, fmtNum, baseChartOptions, PALETTE, state).
'use strict';

const compare = { builtins: null, charts: [], kit: null, running: false };
const COMPARE_DEFAULTS = ['buy_and_hold', 'rebalance', 'trailing_stop', 'long_average'];

async function openCompare() {
  try {
    if (!compare.builtins) {
      compare.builtins = (await api('GET', '/api/builtin-strategies')).strategies;
      const day = (d) => d.toISOString().slice(0, 10);
      const now = new Date();
      $('cmp-start').value = `${now.getFullYear() - 4}-01-01`;
      // A week ago: finished days stay saved, so each strategy doesn't download them again.
      $('cmp-end').value = day(new Date(now.getTime() - 6 * 86400000));
    }
    // Every time: a key may have been added in Settings since the last look.
    await compareProviders();
    await loadFiles();
    compareList();
  } catch (e) {
    compareMessage(e.message);
  }
}

async function compareProviders() {
  const sel = $('cmp-provider');
  const before = sel.options.length ? sel.value : null;
  let providers = [];
  let failed = '';
  try { providers = (await api('GET', '/api/data-providers')).providers || []; } catch (e) { failed = `The data providers could not be listed: ${e.message}`; }
  sel.textContent = '';
  const why = [];
  // One that can't be used stays in the list, greyed out, with the reason under the box.
  // A mapping that can't be read has no address and no history to speak of; it is listed too.
  for (const p of providers.filter((x) => x.history || !x.hosts.length)) {
    const usable = p.history && p.ready;
    sel.append(el('option', { value: p.name, textContent: usable ? p.name : `${p.name} (not ready)`, disabled: !usable }));
    if (usable) continue;
    const key = p.keys.find((k) => !k.origin && k.note);
    why.push(`${p.name}: ${(key && key.note) || p.error || 'not ready'}`);
  }
  sel.append(el('option', { value: '', textContent: 'Made-up prices (for trying it out)' }));
  const ready = [...sel.options].filter((o) => !o.disabled);
  // Keep the choice made before, but leave made-up prices once real ones become usable.
  sel.value = before && ready.some((o) => o.value === before) ? before : ready[0].value;
  if (failed) why.push(failed);
  else if (!providers.some((x) => x.history)) why.push('No provider with price history is set up yet. Import one in Settings.');
  $('cmp-provider-why').textContent = why.join('\n');
  $('cmp-provider-why').hidden = !why.length;
  compareDates();
}

function compareDates() {
  const real = !!$('cmp-provider').value;
  document.querySelectorAll('.cmp-real').forEach((n) => { n.hidden = !real; });
}

function compareList() {
  const box = $('cmp-list');
  const checked = new Set([...box.querySelectorAll('input:checked')].map((i) => i.value));
  const first = !box.children.length;
  box.textContent = '';
  const item = (value, name, description, on) => {
    const label = el('label', { className: 'cmp-item' });
    label.append(el('input', { type: 'checkbox', value, checked: on }));
    const text = el('span');
    text.append(el('b', { textContent: name }));
    if (description) text.append(el('small', { textContent: description }));
    label.append(text);
    box.append(label);
  };
  box.append(el('h3', { textContent: 'Built in' }));
  for (const b of compare.builtins) item('builtin:' + b.id, b.name, b.description, first ? COMPARE_DEFAULTS.includes(b.id) : checked.has('builtin:' + b.id));
  const mine = state.files.filter((f) => f.kind === 'strategy');
  if (mine.length) box.append(el('h3', { textContent: 'Your strategies' }));
  for (const f of mine) item('file:' + f.name, f.name.replace(/\.sm$/, ''), '', checked.has('file:' + f.name));
}

function compareMessage(text) { $('cmp-msg').textContent = text; }

async function compareStrategy(value) {
  const [kind, id] = [value.slice(0, value.indexOf(':')), value.slice(value.indexOf(':') + 1)];
  if (kind === 'builtin') {
    const b = compare.builtins.find((x) => x.id === id);
    return { name: b.name, source: b.source };
  }
  const { content } = await api('GET', '/api/files/' + encodeURIComponent(id));
  return { name: id.replace(/\.sm$/, ''), source: content };
}

function compareData() {
  const symbols = $('cmp-symbols').value.trim();
  if ($('cmp-provider').value) {
    const data = { kind: 'provider', provider: $('cmp-provider').value, symbol: symbols, bar_size: '1day', start: $('cmp-start').value };
    if ($('cmp-end').value) data.end = $('cmp-end').value;
    return data;
  }
  return { kind: 'generate', symbol: symbols, generator: { kind: 'random_walk', bars: 1000, seed: 7, start: 100, vol: 0.015, period: 60 } };
}

// Free data plans allow only a few downloads a minute; what did arrive is saved, so wait and go on.
async function compareBacktest(request, name) {
  for (let attempt = 0; ; attempt++) {
    const r = await api('POST', '/api/backtest', request);
    const message = r.ok ? '' : String((r.error && r.error.message) || r.error);
    if (r.ok || attempt >= 4 || !/429|API credits|rate limit/i.test(message)) return r;
    compareMessage(`The data provider's per-minute limit was reached. Continuing with ${name} in a minute…`);
    await new Promise((done) => setTimeout(done, 62000));
  }
}

async function runCompare() {
  if (compare.running) return;
  const picked = [...$('cmp-list').querySelectorAll('input:checked')].map((i) => i.value);
  if (!picked.length) return compareMessage('Tick at least one strategy.');
  if (!$('cmp-symbols').value.trim()) return compareMessage('Enter at least one symbol.');
  compare.running = true;
  $('cmp-run').disabled = true;
  const cash = Number($('cmp-cash').value);
  const data = compareData();
  const results = [];
  try {
    for (const [i, value] of picked.entries()) {
      const s = await compareStrategy(value);
      compareMessage(`Running ${i + 1} of ${picked.length}: ${s.name}…`);
      const color = PALETTE[i % PALETTE.length];
      try {
        const r = await compareBacktest({ source: s.source, params: {}, data, bar_seconds: 86400, initial_cash: cash, slippage_bps: Number($('cmp-slippage').value) }, s.name);
        if (r.ok) results.push({ name: s.name, color, cash, equity: r.backtest.equity, labels: r.backtest.bars.map((b) => b.label), trades: r.backtest.trades.length, warnings: r.backtest.warnings });
        else results.push({ name: s.name, color, error: String((r.error && r.error.message) || r.error) });
      } catch (e) {
        results.push({ name: s.name, color, error: e.message });
      }
      renderCompare(results);
    }
    const ok = results.find((r) => !r.error);
    compareMessage(ok ? `${ok.labels[0].slice(0, 10)} to ${ok.labels[ok.labels.length - 1].slice(0, 10)}, ${ok.labels.length} days` : 'No strategy could run.');
  } catch (e) {
    compareMessage(e.message);
  } finally {
    compare.running = false;
    $('cmp-run').disabled = false;
  }
}

function compareStats(r) {
  const end = r.equity[r.equity.length - 1];
  let peak = r.cash;
  const drops = r.equity.map((e) => { peak = Math.max(peak, e); return (e / peak - 1) * 100; });
  const years = (Date.parse(r.labels[r.labels.length - 1]) - Date.parse(r.labels[0])) / (365.25 * 86400000);
  return {
    end,
    total: (end / r.cash - 1) * 100,
    yearly: years >= 1 ? (Math.pow(end / r.cash, 1 / years) - 1) * 100 : null,
    drop: -Math.min(...drops),
    drops,
  };
}

function renderCompare(results) {
  const ran = results.filter((r) => !r.error).map((r) => ({ ...r, stats: compareStats(r) })).sort((a, b) => b.stats.end - a.stats.end);
  $('cmp-results').hidden = false;
  $('cmp-empty').hidden = true;

  const body = $('cmp-table').querySelector('tbody');
  body.textContent = '';
  const row = (r, cells) => {
    const tr = el('tr');
    const name = el('td');
    const swatch = el('span', { className: 'cmp-swatch' });
    swatch.style.background = r.color;
    name.append(swatch, document.createTextNode(r.name));
    tr.append(name, ...cells);
    body.append(tr);
  };
  const cell = (text, className) => el('td', { textContent: text, className: className || '' });
  const pct = (x) => (x === null ? '–' : `${x > 0 ? '+' : ''}${x.toFixed(1)}%`);
  for (const r of ran) {
    const s = r.stats;
    row(r, [cell('$' + Math.round(s.end).toLocaleString()), cell(pct(s.total), s.total >= 0 ? 'cmp-good' : 'cmp-bad'), cell(pct(s.yearly)), cell(s.drop.toFixed(1) + '%'), cell(String(r.trades))]);
  }
  for (const r of results.filter((x) => x.error)) row(r, [el('td', { colSpan: 5, textContent: r.error, className: 'cmp-bad' })]);

  const notes = [...new Set(ran.flatMap((r) => r.warnings.map((w) => `${r.name}: ${w}`)))];
  $('cmp-notes').hidden = !notes.length;
  $('cmp-notes').textContent = notes.slice(0, 8).join('\n');

  if (compare.kit) compare.kit.destroy();
  compare.kit = null;
  compare.charts.forEach((c) => c.destroy());
  compare.charts = [];
  if (!ran.length) return;
  const labels = ran[0].labels;
  const chart = (canvas, title, values, format) => {
    const options = baseChartOptions({ labels }, title);
    options.scales.y.ticks.callback = format;
    options.interaction = { mode: 'index', intersect: false };
    options.plugins.tooltip = {
      itemSorter: (a, b) => b.parsed.y - a.parsed.y,
      callbacks: { title: (c) => (labels[c[0].parsed.x] || '').slice(0, 10), label: (c) => `${c.dataset.label}: ${format(c.parsed.y)}` },
    };
    // One legend, on the first chart; a click hides the line in both.
    if (compare.charts.length) options.plugins.legend = { display: false };
    else options.plugins.legend.onClick = (_, item) => {
      const show = !compare.charts[0].isDatasetVisible(item.datasetIndex);
      for (const c of compare.charts) { c.setDatasetVisibility(item.datasetIndex, show); c.update(); }
      compare.kit.showPins();
    };
    compare.charts.push(new window.Chart($(canvas), {
      type: 'line',
      data: { datasets: ran.map((r) => ({ label: r.name, data: values(r).map((y, x) => ({ x, y })), borderColor: r.color, backgroundColor: r.color, borderWidth: 1.6, pointRadius: 0 })) },
      options,
    }));
  };
  chart('cmp-value', 'Account value', (r) => r.equity, (v) => '$' + Math.round(v).toLocaleString());
  chart('cmp-drop', 'Drop from the highest point so far', (r) => r.stats.drops, (v) => v.toFixed(0) + '%');
  compare.kit = ChartKit.create({
    key: 'cmp',
    identity: $('cmp-symbols').value.trim().toUpperCase(),
    box: $('cmp-charts'),
    bars: true,
    labelOf: (x) => (labels[Math.round(x)] || '').slice(0, 10),
    xOf: (day) => { const i = labels.findIndex((l) => l.slice(0, 10) === day); return i < 0 ? undefined : i; },
    charts: [
      { chart: compare.charts[0], name: 'value', log: true, compare: true },
      { chart: compare.charts[1], name: 'drop', hideable: 'drawdown' },
    ],
  });
  compare.kit.setData(0, Math.max(labels.length - 1, 1));
}

$('view-compare').addEventListener('click', () => setView('compare'));
$('cmp-run').addEventListener('click', runCompare);
$('cmp-provider').addEventListener('change', compareDates);
