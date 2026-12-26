// The Paper view: start paper runs (sandbox or simulated account, no real money) and follow
// their results over days and weeks. Results come from the database, so they survive restarts.
// Uses the helpers of app.js ($, el, api, baseChartOptions, setView, state, say).
'use strict';

const paper = { info: null, selected: null, charts: [], timer: null };

const ppPct = (x) => (x === null || x === undefined ? '–' : `${x > 0 ? '+' : ''}${x.toFixed(1)}%`);
const ppUsd = (x) => '$' + Math.round(x).toLocaleString();

async function openPaper() {
  clearTimeout(paper.timer);
  try {
    paper.info = await api('GET', '/api/paper');
    paperForm();
    paperList();
    if (!paper.selected && paper.info.runs.length) paper.selected = paper.info.runs[0].id;
    if (paper.selected) await paperShow(paper.selected);
    $('pp-msg').textContent = paper.info.storage ? `Results are kept in ${paper.info.storage}.` : 'Studio has no database open, so results are not kept.';
  } catch (e) {
    $('pp-msg').textContent = e.message;
  }
  // Daily bars change slowly; a minute is plenty.
  paper.timer = setTimeout(() => { if (live.view === 'paper') openPaper(); }, 60000);
}

function paperForm() {
  const conn = $('pp-conn');
  const keep = conn.value;
  conn.textContent = '';
  conn.append(el('option', { value: '', textContent: 'Simulated account in Studio' }));
  for (const c of paper.info.connections.filter((x) => x.sandbox)) {
    conn.append(el('option', { value: c.name, textContent: c.name + (c.ready ? '' : ' (needs its key in Settings)') }));
  }
  if (keep) conn.value = keep;
  else if (paper.info.connections.some((x) => x.sandbox && x.ready)) conn.value = paper.info.connections.find((x) => x.sandbox && x.ready).name;
  const prov = $('pp-provider');
  const keepP = prov.value;
  prov.textContent = '';
  for (const p of paper.info.providers) prov.append(el('option', { value: p.name, textContent: p.name + (p.ready ? '' : ' (needs its key in Settings)') }));
  if (keepP) prov.value = keepP;
  const none = !paper.info.providers.length;
  $('pp-noprov').hidden = !none;
  $('pp-start').disabled = none;
  const refused = paper.info.connections.filter((x) => !x.sandbox).map((x) => x.name);
  $('pp-refused').hidden = !refused.length;
  $('pp-refused').textContent = refused.length ? `Not offered for paper runs (real money or not a sandbox): ${refused.join(', ')}.` : '';
}

function paperList() {
  const box = $('pp-runs');
  box.textContent = '';
  if (!paper.info.runs.length) {
    box.append(el('li', { className: 'muted', textContent: 'No paper runs yet.' }));
    return;
  }
  for (const r of paper.info.runs) {
    const li = el('li', { className: 'pp-run' + (r.id === paper.selected ? ' active' : '') });
    li.append(el('b', { textContent: r.name }));
    const beat = r.days ? `${ppPct(r.return_pct)} vs ${ppPct(r.buy_hold_pct)} holding` : 'waiting for its first day';
    li.append(el('small', { textContent: `${r.symbols.join(', ')} · ${r.days} days · ${beat}` }));
    li.append(el('small', { textContent: r.deployed ? r.status : 'deployment removed; results kept' }));
    li.addEventListener('click', () => { paper.selected = r.id; paperList(); paperShow(r.id); });
    box.append(li);
  }
}

async function paperShow(id) {
  let r;
  try { r = await api('GET', '/api/paper/' + encodeURIComponent(id)); } catch (e) { $('pp-msg').textContent = e.message; return; }
  const s = r.summary;
  $('pp-detail').hidden = false;
  $('pp-title').textContent = s.name;
  $('pp-sub').textContent = `${s.symbols.join(', ')} · ${s.execution === 'simulated' ? 'simulated account' : 'orders go to ' + s.execution} · started ${new Date(s.created_ms).toLocaleDateString()}` + (s.reason ? ` · ${s.reason}` : '') + (r.costs ? `. ${r.costs.note}` : '');
  const kpis = $('pp-kpis');
  kpis.textContent = '';
  const kpi = (label, value, good) => {
    const d = el('div', { className: 'pp-kpi' });
    d.append(el('small', { textContent: label }), el('b', { textContent: value, className: good === undefined ? '' : good ? 'cmp-good' : 'cmp-bad' }));
    kpis.append(d);
  };
  kpi('Account value', ppUsd(s.equity));
  kpi('Profit or loss', (s.pnl >= 0 ? '+' : '-') + ppUsd(Math.abs(s.pnl)), s.pnl >= 0);
  kpi('Return', ppPct(s.return_pct), s.return_pct >= s.buy_hold_pct);
  kpi('Buying and holding', ppPct(s.buy_hold_pct));
  kpi('Worst drop', s.max_drawdown_pct.toFixed(1) + '%');
  kpi('Worst drop holding', s.buy_hold_max_drawdown_pct.toFixed(1) + '%');
  kpi('Trades', String(s.fills));
  kpi('Winning trades', r.win_rate_pct === null ? '–' : r.win_rate_pct.toFixed(0) + '%');
  if (r.costs) kpi('Trading costs', ppUsd(r.costs.total_paid));
  if (r.costs && r.costs.total_paid) kpi('Return before costs', ppPct(r.costs.return_before_costs_pct));
  kpi('Days', String(s.days));

  paper.charts.forEach((c) => c.destroy());
  paper.charts = [];
  const labels = r.labels;
  $('pp-charts').hidden = labels.length < 2;
  if (labels.length >= 2) {
    const chart = (canvas, title, sets, format) => {
      const options = baseChartOptions({ labels }, title);
      options.scales.x.max = labels.length - 1;
      options.scales.y.ticks.callback = format;
      options.interaction = { mode: 'index', intersect: false };
      options.plugins.tooltip = { callbacks: { title: (c) => (labels[c[0].parsed.x] || '').slice(0, 10), label: (c) => `${c.dataset.label}: ${format(c.parsed.y)}` } };
      paper.charts.push(new window.Chart($(canvas), {
        type: 'line',
        data: { datasets: sets.map(([label, data, color]) => ({ label, data: data.map((y, x) => ({ x, y })), borderColor: color, backgroundColor: color, borderWidth: 1.6, pointRadius: 0 })) },
        options,
      }));
    };
    chart('pp-equity', 'Account value', [['Strategy', r.equity, PALETTE[0]], ['Buying and holding', r.buy_hold, PALETTE[1]]], (v) => ppUsd(v));
    chart('pp-dd', 'Drop from the highest point so far', [['Strategy', r.drawdown_pct, PALETTE[0]], ['Buying and holding', r.buy_hold_drawdown_pct, PALETTE[1]]], (v) => v.toFixed(0) + '%');
  }

  const pos = $('pp-positions').querySelector('tbody');
  pos.textContent = '';
  for (const p of r.positions) pos.append(el('tr', {}, el('td', { textContent: p.symbol }), el('td', { textContent: String(p.shares) }), el('td', { textContent: ppUsd(p.avg_cost) }), el('td', { textContent: ppUsd(p.value) })));
  if (!r.positions.length) pos.append(el('tr', {}, el('td', { colSpan: 4, className: 'muted', textContent: 'No open positions.' })));
  const fills = $('pp-fills').querySelector('tbody');
  fills.textContent = '';
  for (const f of [...r.fills].reverse()) {
    fills.append(el('tr', {}, el('td', { textContent: f.label.slice(0, 10) }), el('td', { textContent: f.symbol }), el('td', { textContent: f.side }), el('td', { textContent: String(f.shares) }), el('td', { textContent: '$' + f.price.toFixed(2) }), el('td', { textContent: f.pnl === null || f.pnl === undefined ? '' : (f.pnl >= 0 ? '+' : '-') + ppUsd(Math.abs(f.pnl)), className: f.pnl > 0 ? 'cmp-good' : f.pnl < 0 ? 'cmp-bad' : '' })));
  }
  if (!r.fills.length) fills.append(el('tr', {}, el('td', { colSpan: 6, className: 'muted', textContent: 'No trades yet.' })));
  $('pp-delete').hidden = s.deployed;
}

async function paperStrategy() {
  const pick = $('pp-strategy').value;
  if (pick === 'default') return { name: 'Trend rider', source: paper.info.default_strategy.source, file: null };
  const { content } = await api('GET', '/api/files/' + encodeURIComponent(pick));
  return { name: pick.replace(/\.sm$/, ''), source: content, file: pick };
}

async function paperStrategies() {
  await loadFiles();
  const sel = $('pp-strategy');
  const keep = sel.value;
  sel.textContent = '';
  sel.append(el('option', { value: 'default', textContent: 'Trend rider (default)' }));
  for (const f of state.files.filter((x) => x.kind === 'strategy')) sel.append(el('option', { value: f.name, textContent: f.name }));
  if (keep) sel.value = keep;
}

async function startPaper() {
  const symbols = $('pp-symbols').value.split(',').map((x) => x.trim().toUpperCase()).filter(Boolean);
  const num = (id) => ($(id).value.trim() === '' ? null : Number($(id).value));
  $('pp-start').disabled = true;
  try {
    const strat = await paperStrategy();
    const body = {
      name: $('pp-name').value.trim() || `${strat.name} on ${symbols.join(', ')} (paper)`,
      source: strat.source,
      strategy_file: strat.file,
      paper: true,
      warmup_bars: num('pp-warmup'),
      feed: { kind: 'data', provider: $('pp-provider').value, symbols, bar_size: '1day', interval_secs: Number($('pp-interval').value) || 300 },
      bar_seconds: 86400,
      initial_cash: Number($('pp-cash').value),
      max_drawdown_pct: num('pp-maxdd'),
      start: true,
    };
    if ($('pp-conn').value) body.execution = { kind: 'broker', broker: $('pp-conn').value };
    const s = await api('POST', '/api/live', body);
    paper.selected = s.id;
    say(`Paper run “${s.name}” started`, 'ok');
    await openPaper();
  } catch (e) {
    $('pp-msg').textContent = e.message;
  } finally {
    $('pp-start').disabled = !paper.info || !paper.info.providers.length;
  }
}

async function deletePaper() {
  if (!paper.selected) return;
  try {
    await api('DELETE', '/api/paper/' + encodeURIComponent(paper.selected));
    paper.selected = null;
    $('pp-detail').hidden = true;
    await openPaper();
  } catch (e) {
    $('pp-msg').textContent = e.message;
  }
}

$('view-paper').addEventListener('click', () => { setView('paper'); paperStrategies(); });
$('pp-start').addEventListener('click', startPaper);
$('pp-delete').addEventListener('click', deletePaper);
