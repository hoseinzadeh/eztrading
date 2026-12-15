// The Options view: an option chain (calls and puts by strike, with implied volatility and
// greeks) from the simulated account or any brokerage connection, and the option positions
// held by deployments and by the chosen account. Read-only: it places no orders.
// Uses the helpers of app.js ($, el, api, fmtNum, symbolLabel).
'use strict';

const optView = { loaded: false, chain: null };

async function openOptions() {
  if (!optView.loaded) {
    optView.loaded = true;
    $('opt-load').addEventListener('click', () => loadChain());
    $('opt-refresh').addEventListener('click', () => loadOptionPositions());
    $('opt-expiry').addEventListener('change', () => loadChain());
    $('opt-source').addEventListener('change', () => { optionSourceChanged(); loadOptionPositions(); });
    $('opt-symbol').addEventListener('change', () => { $('opt-expiry').value = ''; });
    $('opt-symbol').addEventListener('keydown', (e) => { if (e.key === 'Enter') { $('opt-expiry').value = ''; loadChain(); } });
  }
  await optionSources();
  loadOptionPositions();
}

async function optionSources() {
  const src = $('opt-source');
  const prov = $('opt-provider');
  const keepSrc = src.value;
  const keepProv = prov.value;
  let s = { brokers: [], data_providers: [] };
  try { s = await api('GET', '/api/options/sources'); } catch (e) { optMsg(e.message); }
  src.textContent = '';
  src.append(el('option', { value: 'simulated', textContent: 'Simulated account (model prices)' }));
  for (const b of s.brokers || []) {
    const label = `${b.name}${b.real_money ? ' (real money account, read only here)' : b.environment === 'paper' ? ' (paper)' : ''}${b.ready ? '' : ' – not ready'}`;
    src.append(el('option', { value: b.name, textContent: label, disabled: !b.ready }));
  }
  if ([...src.options].some((o) => o.value === keepSrc && !o.disabled)) src.value = keepSrc;
  prov.textContent = '';
  prov.append(el('option', { value: '', textContent: 'none' }));
  for (const p of (s.data_providers || []).filter((x) => x.history && x.ready)) prov.append(el('option', { value: p.name, textContent: p.name }));
  if ([...prov.options].some((o) => o.value === keepProv)) prov.value = keepProv;
  optionSourceChanged();
}

function optionSourceChanged() {
  const sim = $('opt-source').value === 'simulated';
  document.querySelectorAll('.opt-sim').forEach((n) => { n.hidden = !sim; });
  $('opt-expiry').value = '';
  $('opt-spot').value = '';
}

// A price typed for one underlying must not be sent for another: it would centre the
// chain far from the real price. (Changing the source clears it, see above.)
let lastUnderlying = '';
function forgetPriceOfOtherUnderlying(symbol) {
  if (lastUnderlying && symbol !== lastUnderlying) $('opt-spot').value = '';
  lastUnderlying = symbol;
}

function optMsg(text) { $('opt-msg').textContent = text || ''; }

function numberOrNull(id) {
  const v = $(id).value.trim();
  return v === '' ? null : Number(v);
}

async function loadChain() {
  const symbol = $('opt-symbol').value.trim().toUpperCase();
  if (!symbol) { optMsg('Enter the underlying, e.g. SPY.'); return; }
  forgetPriceOfOtherUnderlying(symbol);
  const vol = numberOrNull('opt-vol');
  const body = {
    source: $('opt-source').value,
    symbol,
    expiry: $('opt-expiry').value || null,
    spot: numberOrNull('opt-spot'),
    volatility: vol === null ? null : vol / 100,
    provider: $('opt-provider').value || null,
    strikes_around: numberOrNull('opt-around') ?? 15,
  };
  optMsg('Loading…');
  $('opt-load').disabled = true;
  try {
    const c = await api('POST', '/api/options/chain', body);
    optView.chain = c;
    drawChain(c);
    optMsg('');
  } catch (e) {
    optMsg(e.message);
  } finally {
    $('opt-load').disabled = false;
  }
}

function drawChain(c) {
  const exp = $('opt-expiry');
  exp.textContent = '';
  exp.append(el('option', { value: '', textContent: 'nearest, a week or more out' }));
  for (const e of c.expirations) exp.append(el('option', { value: e, textContent: e }));
  exp.value = c.expiry;

  const parts = [`${c.symbol} options expiring ${c.expiry} (${fmtNum(c.days_left, 1)} days)`];
  if (c.spot) parts.push(`price ${fmtNum(c.spot)} (${c.spot_source})`);
  if (c.volatility) parts.push(`priced at ${fmtNum(c.volatility * 100, 1)}% volatility`);
  parts.push(c.rows.length < c.strikes_total ? `${c.rows.length} of ${c.strikes_total} strikes` : `${c.strikes_total} strikes`);
  $('opt-head').textContent = parts.join(' · ');
  const notes = $('opt-notes');
  notes.textContent = '';
  for (const n of c.notes || []) notes.append(el('div', { textContent: n }));

  const body = document.querySelector('#opt-chain tbody');
  body.textContent = '';
  let marked = false;
  let atm = null;
  if (c.spot) for (const r of c.rows) if (atm === null || Math.abs(r.strike - c.spot) < Math.abs(atm - c.spot)) atm = r.strike;
  for (const r of c.rows) {
    const tr = el('tr');
    if (r.strike === atm) tr.classList.add('atm');
    if (c.spot && !marked && r.strike >= c.spot) { tr.classList.add('spot-line'); marked = true; }
    const callItm = c.spot && r.strike < c.spot;
    const putItm = c.spot && r.strike > c.spot;
    for (const td of side(r.call, callItm)) tr.append(td);
    tr.append(el('td', { className: 'opt-strike', textContent: fmtNum(r.strike, r.strike % 1 ? 2 : 0) }));
    for (const td of side(r.put, putItm)) tr.append(td);
    tr.title = [r.call, r.put].filter(Boolean).map((q) => {
      const g = q.greeks;
      return `${symbolLabel(q.symbol)} (${q.symbol})${g ? `: gamma ${fmtNum(g.gamma, 4)}, vega ${fmtNum(g.vega, 3)}` : ''}`;
    }).join('\n');
    body.append(tr);
  }
  if (!c.rows.length) { const tr = el('tr'); tr.append(el('td', { colSpan: 17, className: 'muted', textContent: 'No contracts listed for this expiry.' })); body.append(tr); }
  $('opt-chain-box').hidden = false;
}

// The eight cells of one side (bid, ask, last, volume, open interest, IV, delta, theta).
function side(q, itm) {
  const cls = itm ? 'itm' : '';
  if (!q) return Array.from({ length: 8 }, () => el('td', { className: cls, textContent: '' }));
  const model = q.greeks_source === 'model';
  const mark = model ? '*' : '';
  const price = (x) => (x > 0 ? fmtNum(x) : '–');
  const count = (x) => (x === undefined || x === null ? '–' : fmtNum(x, 0));
  const cells = [
    [price(q.bid)], [price(q.ask)], [price(q.last)], [count(q.volume)], [count(q.open_interest)],
    [q.iv ? fmtNum(q.iv * 100, 1) + '%' + mark : '–', model],
    [q.greeks ? fmtNum(q.greeks.delta, 2) + mark : '–', model],
    [q.greeks ? fmtNum(q.greeks.theta, 3) + mark : '–', model],
  ];
  return cells.map(([t, m]) => el('td', { textContent: t, className: `${cls}${m ? ' model' : ''}` }));
}

async function loadOptionPositions() {
  const body = document.querySelector('#opt-positions tbody');
  const source = $('opt-source').value;
  let res;
  try {
    res = await api('GET', '/api/options/positions' + (source && source !== 'simulated' ? `?source=${encodeURIComponent(source)}` : ''));
  } catch (e) {
    body.textContent = '';
    const tr = el('tr');
    tr.append(el('td', { colSpan: 9, className: 'muted', textContent: e.message }));
    body.append(tr);
    return;
  }
  body.textContent = '';
  const rows = [];
  for (const d of res.deployments || []) for (const p of d.positions) rows.push([`${d.name} (${d.execution})`, p]);
  if (res.account && res.account.positions) for (const p of res.account.positions) rows.push([`${res.account.name} account`, p]);
  for (const [who, p] of rows) {
    const tr = el('tr');
    const pnl = p.unrealized_pnl;
    const cells = [
      [who], [`${symbolLabel(p.symbol)}`], [fmtNum(p.days_left, 1)], [fmtNum(p.contracts, 0)], [fmtNum(p.avg_cost)], [fmtNum(p.last_price)],
      [p.underlying_price ? fmtNum(p.underlying_price) : '–'], [fmtNum(p.value)], [fmtNum(pnl), pnl > 0 ? 'buy' : pnl < 0 ? 'sell' : ''],
    ];
    for (const [t, c] of cells) tr.append(el('td', { textContent: t, className: c || '' }));
    tr.title = p.symbol;
    body.append(tr);
  }
  if (res.account && res.account.error) {
    const tr = el('tr');
    tr.append(el('td', { colSpan: 9, className: 'muted', textContent: `${res.account.name}: ${res.account.error}` }));
    body.append(tr);
  }
  if (!rows.length && !(res.account && res.account.error)) {
    const tr = el('tr');
    tr.append(el('td', { colSpan: 9, className: 'muted', textContent: 'No option positions.' }));
    body.append(tr);
  }
}
