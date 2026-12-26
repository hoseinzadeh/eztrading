'use strict';
// Strategy Studio front end. Talks to the JSON API in core/studio/src/server.rs.

const MONACO_CDN = 'https://cdn.jsdelivr.net/npm/monaco-editor@0.50.0/min';
const $ = (id) => document.getElementById(id);
const PALETTE = ['#5aa2ff', '#e8914d', '#2fcf7a', '#c586c0', '#e6b422', '#4ec9b0', '#ff7a7a', '#9aa0ff', '#b5cea8', '#d7ba7d'];
const MUTED = '#9c9087';
const GRID = '#2a231f';
const Y_AXIS_WIDTH = 66;
const PLOT_PAD_RIGHT = 8;

const state = {
  file: null,
  dirty: false,
  loading: false,
  files: [],
  machine: null,
  analysis: null,
  compileDiags: [],
  simDiags: [],
  backtest: null,
  golden: null,
  testsFile: null,
  testsDirty: false,
  lastMermaid: '',
  charts: {},
  holders: {},
  ai: { enabled: false },
  chat: { messages: [], busy: false },
};

let editor = null;
let monacoRef = null;

// ---- small helpers ---------------------------------------------------------

function el(tag, props, ...children) {
  const node = document.createElement(tag);
  Object.assign(node, props || {});
  for (const c of children) node.append(c);
  return node;
}

async function api(method, path, body) {
  const headers = body === undefined ? {} : { 'Content-Type': 'application/json' };
  // A Studio that listens beyond loopback can require a token to change settings.
  const guarded = (path.startsWith('/api/settings') && (method !== 'GET' || path === '/api/settings/export')) || (/^\/api\/(inference|brokers|calendars)\//.test(path) && method !== 'GET');
  const token = guarded ? sessionStorage.getItem('ezt-settings-token') : null;
  if (token) headers['X-Settings-Token'] = token;
  const res = await fetch(path, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  let data = null;
  try { data = await res.json(); } catch { /* not JSON */ }
  // The session ended: show the sign-in page.
  if (res.status === 401 && !path.startsWith('/api/auth/')) window.location.reload();
  if (!res.ok) throw Object.assign(new Error((data && data.error) || `${res.status} ${res.statusText}`), { status: res.status });
  return data;
}

function say(message, kind) {
  const node = $('status');
  node.textContent = message || '';
  node.className = 'status ' + (kind || '');
  clearTimeout(say.timer);
  if (message && kind) say.timer = setTimeout(() => say(''), 7000);
}

function fmtNum(x, digits = 2) {
  if (x === null || x === undefined || Number.isNaN(x)) return '–';
  return x.toLocaleString(undefined, { minimumFractionDigits: digits, maximumFractionDigits: digits });
}

// An OCC option symbol (SPY250117C00500000) in words: "SPY 2025-01-17 500 call". Anything else as it is.
function parseOption(sym) {
  const m = /^([A-Z][A-Z0-9]{0,5})(\d{2})(\d{2})(\d{2})([CP])(\d{8})$/.exec(String(sym || '').replace(/\s+/g, ''));
  if (!m) return null;
  return { root: m[1], expiry: `20${m[2]}-${m[3]}-${m[4]}`, right: m[5] === 'C' ? 'call' : 'put', strike: Number(m[6]) / 1000 };
}

function symbolLabel(sym) {
  const o = parseOption(sym);
  return o ? `${o.root} ${o.expiry} ${fmtNum(o.strike, o.strike % 1 ? 2 : 0)} ${o.right}` : sym;
}

function fmtJson(obj) {
  // Pretty-print, but keep arrays of plain values (price series) on one line.
  return JSON.stringify(obj, null, 2).replace(/\[\s+([^\[\]{}]*?)\s+\]/g, (_m, inner) => '[' + inner.replace(/\s*\n\s*/g, ' ') + ']');
}

function baseName(file) { return file.replace(/\.test\.json$/, '').replace(/\.sm$/, ''); }

// ---- editor ----------------------------------------------------------------

function bootEditor() {
  return new Promise((resolve) => {
    window.MonacoEnvironment = {
      getWorkerUrl: () => 'data:text/javascript;charset=utf-8,' + encodeURIComponent(
        `self.MonacoEnvironment={baseUrl:'${MONACO_CDN}/'};importScripts('${MONACO_CDN}/vs/base/worker/workerMain.js');`),
    };
    window.require.config({ paths: { vs: MONACO_CDN + '/vs' } });
    window.require(['vs/editor/editor.main'], () => {
      monacoRef = window.monaco;
      registerSml(monacoRef);
      editor = monacoRef.editor.create($('editor'), {
        value: '', language: 'sml', theme: 'ezt-dark', automaticLayout: true, minimap: { enabled: false },
        fontSize: 13, tabSize: 4, scrollBeyondLastLine: false, fixedOverflowWidgets: true,
      });
      editor.onDidChangeModelContent(onEdit);
      editor.addCommand(monacoRef.KeyMod.CtrlCmd | monacoRef.KeyCode.KeyS, () => saveFile());
      resolve();
    });
  });
}

let analyzeTimer = 0;
let analyzeSeq = 0;

function onEdit() {
  if (state.loading) return;
  setDirty(true);
  clearTimeout(analyzeTimer);
  analyzeTimer = setTimeout(analyze, 350);
}

function setDirty(flag) {
  state.dirty = flag;
  $('dirty').hidden = !flag;
}

async function analyze() {
  const seq = ++analyzeSeq;
  try {
    const r = await api('POST', '/api/analyze', { source: editor.getValue(), machine: state.machine });
    if (seq !== analyzeSeq) return; // a newer edit superseded this answer
    state.analysis = r;
    renderAnalysis();
  } catch (e) {
    say(e.message, 'err');
  }
}

// ---- problems and markers ----------------------------------------------------

function allProblems() {
  const a = (state.analysis && state.analysis.diagnostics) || [];
  const tag = (list, source) => list.map((d) => ({ ...d, source }));
  return [...tag(state.compileDiags, 'compiler'), ...tag(state.simDiags, 'simulator'), ...tag(a, 'analysis')];
}

function renderProblems() {
  const problems = allProblems();
  const list = $('problem-list');
  list.textContent = '';
  $('problem-count').textContent = String(problems.length);
  if (!problems.length) {
    list.append(el('li', { className: 'empty', textContent: 'No problems found.' }));
  }
  for (const d of problems) {
    const li = el('li', { title: d.source });
    li.append(
      el('span', { className: 'sev ' + d.severity, textContent: d.severity }),
      el('span', { className: 'pos', textContent: `${d.line}:${d.col}` }),
      el('span', { textContent: d.message }),
    );
    li.addEventListener('click', () => reveal(d.line, d.col));
    list.append(li);
  }
  const model = editor && editor.getModel();
  if (!model) return;
  const sev = { error: monacoRef.MarkerSeverity.Error, warning: monacoRef.MarkerSeverity.Warning, info: monacoRef.MarkerSeverity.Info };
  for (const owner of ['compiler', 'simulator', 'analysis']) {
    const markers = problems.filter((d) => d.source === owner).map((d) => markerFor(model, d, sev[d.severity]));
    monacoRef.editor.setModelMarkers(model, 'studio-' + owner, markers);
  }
}

function markerFor(model, d, severity) {
  const line = Math.min(Math.max(d.line, 1), model.getLineCount());
  const max = model.getLineMaxColumn(line);
  let start = d.col, end;
  if (d.col <= 1) {
    start = Math.max(1, model.getLineFirstNonWhitespaceColumn(line));
    end = max;
  } else {
    const word = model.getWordAtPosition({ lineNumber: line, column: d.col });
    end = word ? word.endColumn : Math.min(d.col + 1, max);
  }
  return { severity, message: d.message, startLineNumber: line, endLineNumber: line, startColumn: start, endColumn: Math.max(end, start + 1) };
}

function reveal(line, col) {
  editor.revealLineInCenter(line);
  editor.setPosition({ lineNumber: line, column: Math.max(col, 1) });
  editor.focus();
}

// ---- analysis: diagram and parameter form --------------------------------------

function renderAnalysis() {
  const a = state.analysis;
  renderProblems();
  renderMachineSelect(a.machines || []);
  renderParams(a.params || []);
  if (!$('deploy-modal').hidden) renderParams(a.params || [], 'dp-params');
  renderDiagram(a);
}

function renderMachineSelect(machines) {
  const select = $('machine-select');
  const wanted = state.machine && machines.includes(state.machine) ? state.machine : machines[0] || '';
  if (select.dataset.key !== machines.join('|')) {
    select.textContent = '';
    for (const m of machines) select.append(el('option', { value: m, textContent: m }));
    select.dataset.key = machines.join('|');
  }
  select.value = wanted;
  state.machine = wanted || null;
}

function renderParams(params, boxId = 'params') {
  const box = $(boxId);
  const previous = readParamInputs(boxId);
  const key = JSON.stringify(params.map((p) => [p.name, p.type, p.default]));
  if (box.dataset.key === key) return;
  box.dataset.key = key;
  box.textContent = '';
  // A strategy without settings of its own shows no empty box for them.
  const wrap = $(boxId + '-wrap');
  if (wrap) {
    wrap.hidden = !params.length;
    $(boxId + '-count').textContent = String(params.length);
    if (params.some((p) => p.required)) wrap.open = true;
  } else if (!params.length) box.append(el('span', { className: 'muted', textContent: 'This machine has no parameters.' }));
  for (const p of params) {
    const label = el('label', { title: `${p.name}: ${p.type}` });
    label.append(document.createTextNode((p.label || p.name) + (p.required ? ' *' : '')));
    let input;
    if (p.options && p.options.length) {
      input = el('select');
      input.append(el('option', { value: '', textContent: '(default)' }));
      for (const o of p.options) input.append(el('option', { value: o.value, textContent: o.label || o.value }));
    } else {
      input = el('input', { placeholder: p.default !== null && p.default !== undefined ? String(p.default) : (p.hint || p.type) });
    }
    input.dataset.param = p.name;
    input.dataset.type = p.type;
    if (previous[p.name] !== undefined) input.value = previous[p.name];
    label.append(input);
    box.append(label);
  }
}

function readParamInputs(boxId = 'params') {
  const out = {};
  document.querySelectorAll(`#${boxId} [data-param]`).forEach((i) => { out[i.dataset.param] = i.value; });
  return out;
}

function readParams(boxId = 'params') {
  const out = {};
  document.querySelectorAll(`#${boxId} [data-param]`).forEach((i) => {
    const raw = i.value.trim();
    if (!raw) return;
    if (i.dataset.type.startsWith('Vec')) out[i.dataset.param] = raw.split(',').map((s) => s.trim()).filter(Boolean);
    else if (raw === 'true' || raw === 'false') out[i.dataset.param] = raw === 'true';
    else if (!Number.isNaN(Number(raw))) out[i.dataset.param] = Number(raw);
    else out[i.dataset.param] = raw; // e.g. "5 min", parsed by the simulator
  });
  return out;
}

let diagramSeq = 0;

async function renderDiagram(a) {
  const box = $('diagram');
  if (!a.ok) {
    if (!state.lastMermaid) box.textContent = 'Fix the syntax error to see the diagram.';
    box.title = 'showing the last valid version while the source has a syntax error';
    box.style.opacity = state.lastMermaid ? '0.45' : '1';
    return;
  }
  box.style.opacity = '1';
  box.title = '';
  const text = a.diagram && a.diagram.mermaid;
  if (!text) { box.textContent = 'No machine to draw.'; state.lastMermaid = ''; return; }
  if (text === state.lastMermaid) return;
  const mySeq = ++diagramSeq;
  try {
    const { svg } = await window.mermaid.render('mmd' + mySeq, text);
    if (mySeq !== diagramSeq) return;
    box.innerHTML = svg; // generated by Mermaid in strict mode from escaped labels
    state.lastMermaid = text;
  } catch (e) {
    box.textContent = 'Could not draw the diagram: ' + (e.message || e);
  }
}

// ---- files -------------------------------------------------------------------

async function loadFiles() {
  state.files = (await api('GET', '/api/files')).files;
  const list = $('file-list');
  list.textContent = '';
  // A strategy's tests are part of its row; tests without a strategy get their own.
  const names = new Set(state.files.map((f) => f.name));
  for (const f of state.files) {
    if (f.kind === 'tests' && names.has(baseName(f.name) + '.sm')) continue;
    const open = (name) => openFile(name).catch((e) => say(e.message, 'err'));
    const li = el('li', { className: f.name === state.file || f.name === state.testsFile ? 'active' : '' }, el('span', { textContent: f.kind === 'tests' ? f.name : baseName(f.name), title: f.name }));
    const tests = f.kind === 'tests' ? f.name : baseName(f.name) + '.test.json';
    if (names.has(tests)) {
      const tag = el('span', { className: 'tag', textContent: 'tests', title: 'Open ' + tests });
      tag.addEventListener('click', (ev) => { ev.stopPropagation(); open(tests); });
      li.append(tag);
    }
    li.addEventListener('click', () => open(f.name));
    list.append(li);
  }
}

function confirmDiscard() {
  return !(state.dirty || state.testsDirty) || window.confirm('You have unsaved changes. Discard them?');
}

async function openFile(name) {
  if (!confirmDiscard()) return;
  const isTests = name.endsWith('.test.json');
  const strategy = isTests ? baseName(name) + '.sm' : name;
  if (strategy !== state.file && state.files.some((f) => f.name === strategy)) {
    const { content } = await api('GET', '/api/files/' + encodeURIComponent(strategy));
    state.loading = true;
    editor.setValue(content);
    state.loading = false;
    state.file = strategy;
    state.machine = null; // the machine list belongs to the file
    $('machine-select').dataset.key = '';
    $('file-name').textContent = strategy;
    setDirty(false);
    state.compileDiags = [];
    state.simDiags = [];
    state.lastMermaid = '';
    $('bt-results').hidden = true;
    $('bt-error').hidden = true;
    await analyze();
  }
  // The tests that belong to this strategy.
  const testsName = baseName(state.file || strategy) + '.test.json';
  if (state.files.some((f) => f.name === testsName)) {
    const { content } = await api('GET', '/api/files/' + encodeURIComponent(testsName));
    $('tests-text').value = content;
    state.testsFile = testsName;
  } else {
    $('tests-text').value = '';
    state.testsFile = null;
  }
  state.testsDirty = false;
  $('test-results').textContent = '';
  setTestsPill(null);
  if (isTests) switchTab('tests', false);
  await loadFiles();
}

async function saveFile() {
  if (!state.file) {
    if (editor) await createFile(editor.getValue());
    return;
  }
  try {
    if (state.dirty) {
      await api('PUT', '/api/files/' + encodeURIComponent(state.file), { content: editor.getValue() });
      setDirty(false);
    }
    const testsText = $('tests-text').value;
    if (state.testsDirty && testsText.trim()) {
      const name = baseName(state.file) + '.test.json';
      await api('PUT', '/api/files/' + encodeURIComponent(name), { content: testsText });
      state.testsFile = name;
      state.testsDirty = false;
    }
    await loadFiles();
    say('Saved', 'ok');
    if ($('run-on-save').checked && $('tests-text').value.trim()) runTests(false);
  } catch (e) {
    say(e.message, 'err');
  }
}

const NEW_TEMPLATE = `// New strategy
use std::*;

machine MyStrategy {
    param equities: Vec<Symbol> as "Equities";

    init { launch (watch(sym), WAIT) for sym in equities; }

    process watch(sym: Symbol) every 1 day {
        listen Tickers[sym];

        // Add states and goto transitions, e.g.
        //   state WAIT: goto BUY on Tickers[sym] < 10;
        state WAIT;
    }
}
`;

function askName() {
  return new Promise((resolve) => {
    const modal = $('modal');
    const input = $('modal-input');
    input.value = '';
    modal.hidden = false;
    input.focus();
    const done = (value) => {
      modal.hidden = true;
      $('modal-form').onsubmit = null;
      $('modal-cancel').onclick = null;
      resolve(value);
    };
    $('modal-form').onsubmit = (ev) => { ev.preventDefault(); done(input.value.trim()); };
    $('modal-cancel').onclick = () => done(null);
  });
}

async function createFile(content) {
  if (!confirmDiscard()) return;
  const raw = await askName();
  if (!raw) return;
  const name = raw.endsWith('.sm') ? raw : raw + '.sm';
  if (state.files.some((f) => f.name === name)) { say(`${name} already exists`, 'err'); return; }
  try {
    await api('PUT', '/api/files/' + encodeURIComponent(name), { content });
    await loadFiles();
    state.dirty = false;
    state.testsDirty = false;
    await openFile(name);
  } catch (e) {
    say(e.message, 'err');
  }
}

// ---- compile -----------------------------------------------------------------

async function compile() {
  say('Compiling…');
  try {
    const r = await api('POST', '/api/compile', { source: editor.getValue() });
    state.compileDiags = r.diagnostics;
    renderProblems();
    const analysisErrors = ((state.analysis && state.analysis.diagnostics) || []).filter((d) => d.severity === 'error').length;
    if (!r.ok) say('The compiler reported problems (see Problems).', 'err');
    else if (analysisErrors) say('The compiler accepted the syntax, but the analysis found errors it does not check (see Problems).', 'err');
    else say('The compiler accepted this strategy.', 'ok');
  } catch (e) {
    say(e.message, 'err');
  }
}

// ---- backtest ----------------------------------------------------------------

// On narrow windows the editor and the results take turns (see .pane-switch in app.css).
function showPane(which) {
  const layout = document.querySelector('.layout');
  layout.classList.toggle('show-code', which === 'code');
  layout.classList.toggle('show-results', which === 'results');
  $('pane-code').classList.toggle('active', which === 'code');
  $('pane-results').classList.toggle('active', which === 'results');
}

function switchTab(name, reveal = true) {
  if (reveal) showPane('results');
  document.querySelectorAll('.tab').forEach((t) => t.classList.toggle('active', t.dataset.tab === name));
  document.querySelectorAll('.panel').forEach((p) => p.classList.toggle('active', p.id === 'tab-' + name));
}

function providerHistoryRequest(symbol) {
  const data = {
    kind: 'provider',
    provider: $('hist-provider').value,
    symbol,
    bar_size: $('hist-size').value.trim() || '1day',
    refresh: $('hist-refresh').checked,
  };
  if ($('hist-detail').value) data.detail_bar_size = $('hist-detail').value;
  if ($('hist-mode').value === 'recent') {
    data.bars = Number($('hist-bars').value);
  } else {
    data.start = $('hist-start').value;
    if ($('hist-end').value) data.end = $('hist-end').value;
  }
  return data;
}

// Fills the provider list of the backtest's data card from the saved market-data providers.
async function loadHistoryProviders() {
  const sel = $('hist-provider');
  const keep = sel.value;
  let providers = [];
  try { providers = (await api('GET', '/api/data-providers')).providers || []; } catch (e) { /* shown when running */ }
  const usable = providers.filter((p) => p.history);
  // Without a usable provider, say what to do instead of failing on Run.
  const kept = usable.find((p) => p.name === keep) || usable[0];
  $('hist-none').hidden = $('data-kind').value !== 'provider' || !!(kept && kept.ready);
  $('hist-none').querySelector('span').textContent = kept && !kept.ready ? `${kept.name} still needs its key.` : 'Real history needs a market-data connection.';
  sel.textContent = '';
  for (const p of usable) sel.append(el('option', { value: p.name, textContent: p.ready ? p.name : `${p.name} (key missing)` }));
  if (keep && usable.some((p) => p.name === keep)) sel.value = keep;
  if (!usable.length) sel.append(el('option', { value: '', textContent: 'none set up yet' }));
  const chosen = usable.find((p) => p.name === sel.value);
  const sizes = $('hist-sizes');
  sizes.textContent = '';
  for (const b of (chosen ? chosen.bar_sizes : [])) sizes.append(el('option', { value: b }));
}

function showDataFields(kind) {
  const provider = kind === 'provider';
  const recent = $('hist-mode').value === 'recent';
  $('gen-kind-wrap').hidden = $('gen-fields').hidden = kind !== 'generate';
  $('csv-fields').hidden = kind !== 'csv';
  $('provider-fields').hidden = !provider;
  document.querySelectorAll('.prov').forEach((n) => { n.hidden = !provider; });
  document.querySelectorAll('.hist-range').forEach((n) => { n.hidden = !provider || recent; });
  document.querySelectorAll('.hist-recent').forEach((n) => { n.hidden = !provider || !recent; });
  $('bar-seconds-wrap').hidden = provider;
  $('hist-none').hidden = true;
  if (provider) loadHistoryProviders();
}

// News and AI choices apply to any kind of price data.
function newsAndAi() {
  const extra = {};
  if ($('bt-news').value) extra.news = { provider: $('bt-news').value };
  if ($('bt-ai').value !== 'off') extra.ai = { mode: $('bt-ai').value };
  return extra;
}

async function loadNewsProviders() {
  const sel = $('bt-news');
  const keep = sel.value;
  let providers = [];
  try { providers = (await api('GET', '/api/data-providers')).providers || []; } catch (e) { return; }
  sel.textContent = '';
  sel.append(el('option', { value: '', textContent: 'None' }));
  for (const p of providers.filter((x) => x.news)) sel.append(el('option', { value: p.name, textContent: p.ready ? p.name : `${p.name} (key missing)` }));
  if ([...sel.options].some((o) => o.value === keep)) sel.value = keep;
}

// What a field holds, or null when it is empty (then the server uses the value in Settings).
function optionalNumber(id) {
  const v = $(id).value.trim();
  return v === '' ? null : Number(v);
}

// Shows, in the empty fee and slippage fields and the fill choice, the values that Settings gives them.
function showDefaultCosts(costs) {
  if (!costs) return;
  for (const [id, v] of [['fee', costs.fee_bps], ['dp-fee', costs.fee_bps], ['slippage', costs.slippage_bps], ['dp-slippage', costs.slippage_bps]]) $(id).placeholder = `${v} (from Settings)`;
  $('bt-fill').options[0].textContent = `${costs.fill === 'next_open' ? 'The next open' : 'The same close'} (from Settings)`;
}

function backtestRequest() {
  const kind = $('data-kind').value;
  const symbol = $('data-symbol').value.trim() || 'TEST';
  if (kind === 'provider') {
    return {
      source: editor.getValue(),
      machine: state.machine,
      params: readParams(),
      data: providerHistoryRequest($('data-symbol').value.trim()),
      initial_cash: Number($('cash').value),
      fee_bps: optionalNumber('fee'),
      slippage_bps: optionalNumber('slippage'),
      fill: $('bt-fill').value || null,
      ...newsAndAi(),
    };
  }
  const data = kind === 'generate'
    ? {
        kind, symbol,
        generator: {
          kind: $('gen-kind').value,
          bars: Number($('gen-bars').value),
          seed: Number($('gen-seed').value),
          start: Number($('gen-start').value),
          vol: Number($('gen-vol').value) / 100,
          period: Number($('gen-period').value),
        },
      }
    : { kind, symbol, csv: $('csv-text').value };
  return {
    source: editor.getValue(),
    machine: state.machine,
    params: readParams(),
    data,
    bar_seconds: Number($('bar-seconds').value),
    initial_cash: Number($('cash').value),
    fee_bps: optionalNumber('fee'),
    slippage_bps: optionalNumber('slippage'),
    fill: $('bt-fill').value || null,
    ...newsAndAi(),
  };
}

async function runBacktest() {
  switchTab('backtest');
  const msg = $('bt-msg');
  msg.textContent = 'running…';
  $('btn-run').disabled = $('btn-run2').disabled = true;
  state.simDiags = [];
  try {
    const req = backtestRequest();
    const r = await api('POST', '/api/backtest', req);
    if (!r.ok) {
      showBacktestError(r.error);
      return;
    }
    $('bt-error').hidden = true;
    state.backtest = r.backtest;
    state.golden = r.golden;
    renderBacktest(r.backtest, r.results);
    startDone('backtest');
    msg.textContent = `${r.backtest.stats.bars} bars, ${r.backtest.stats.fills} fills`;
    if (r.data) {
      const d = r.data;
      const where = d.fetched && d.from_cache ? `${d.from_cache} saved, ${d.fetched} fetched` : d.fetched ? 'fetched' : 'saved history';
      msg.textContent += ` · ${d.symbol} ${d.bar_size} from ${d.provider}, ${d.first.slice(0, 10)} to ${d.last.slice(0, 10)} (${where})`;
      if (d.cache_note) msg.textContent += ` · ${d.cache_note}`;
    }
  } catch (e) {
    showBacktestError({ message: e.message });
  } finally {
    $('btn-run').disabled = $('btn-run2').disabled = false;
    renderProblems();
  }
}

function showBacktestError(err) {
  $('bt-msg').textContent = '';
  $('bt-results').hidden = true;
  const box = $('bt-error');
  box.hidden = false;
  box.textContent = (err.line ? `Line ${err.line}: ` : '') + err.message + (err.bar !== undefined && err.bar !== null ? `  (bar ${err.bar})` : '');
  if (err.line) {
    state.simDiags = [{ line: err.line, col: 1, severity: 'error', message: err.message }];
    box.style.cursor = 'pointer';
    box.onclick = () => reveal(err.line, 1);
  } else {
    box.onclick = null;
    box.style.cursor = 'default';
  }
}

function statCard(label, value, cls, sub) {
  const card = el('div', { className: 'stat' });
  card.append(el('div', { className: 'k', textContent: label }), el('div', { className: 'v ' + (cls || ''), textContent: value }));
  if (sub) card.append(el('div', { className: 's', textContent: sub }));
  return card;
}

// "costs 120.50, before costs +2.9%": what the return would have been without them.
function costsText(c) {
  if (c.total_paid === 0) return c.fee_bps === 0 && c.slippage_bps === 0 ? 'no trading costs counted' : 'no costs paid';
  return `costs ${fmtNum(c.total_paid)}, before them ${fmtNum(c.return_before_costs_pct)}%`;
}

// Fills a table with `rows` of [text, class] cells: the first 500 at once, the others on request.
function fillRows(body, rows, what) {
  body.textContent = '';
  const add = (row) => {
    const tr = el('tr', row.onclick ? { className: 'ck-row', title: 'Show on the chart', onclick: row.onclick } : {});
    for (const [text, cls] of row.cells) tr.append(el('td', { textContent: text, className: cls || '' }));
    body.append(tr);
  };
  rows.slice(0, 500).forEach(add);
  if (rows.length <= 500) return;
  const tr = el('tr');
  const all = el('button', { type: 'button', className: 'btn', textContent: `Show the other ${rows.length - 500} ${what}` });
  all.onclick = () => { tr.remove(); rows.slice(500).forEach(add); };
  const cell = el('td', { colSpan: rows[0].cells.length });
  cell.append(all);
  tr.append(cell);
  body.append(tr);
}

const gain = (x) => (x > 0 ? 'buy' : x < 0 ? 'sell' : '');

// Sales by reason, and each day's profit and loss.
function renderSums(r) {
  $('bt-reasons-wrap').hidden = !r.by_reason.length;
  fillRows(document.querySelector('#bt-reasons tbody'), r.by_reason.map((x) => ({ cells: [[x.reason || 'no reason given'], [String(x.sales)], [String(x.wins)], [fmtNum(x.pnl), gain(x.pnl)]] })), 'reasons');
  const held = (d) => Object.entries(d.held_at_end).map(([s, n]) => `${fmtNum(n, 4)} ${symbolLabel(s)}`).join(', ');
  const nights = r.days.filter((d) => held(d)).length;
  $('bt-days-note').textContent = `A day is a date of ${r.days_by}. ${nights} of ${r.days.length} ended with something held.`;
  fillRows(document.querySelector('#bt-days tbody'), r.days.map((d) => ({ cells: [[d.day], [fmtNum(d.pnl), gain(d.pnl)], [fmtNum(d.pnl_pct)], [fmtNum(d.realized), gain(d.realized)], [String(d.trades)], [held(d)]] })), 'days');
}

function renderBacktest(b, results) {
  $('bt-results').hidden = false;
  const s = b.stats;
  const sign = (x) => (x > 0 ? 'good' : x < 0 ? 'bad' : '');
  const stats = $('stats');
  stats.textContent = '';
  stats.append(
    statCard('Strategy return', fmtNum(s.total_return_pct) + '%', sign(s.total_return_pct), costsText(s.costs)),
    statCard('Buy & hold', fmtNum(s.buy_hold_return_pct) + '%', sign(s.buy_hold_return_pct), b.symbols && b.symbols.length > 1 ? 'equal mix of ' + b.symbols.join(', ') : b.symbol),
    statCard('Final equity', fmtNum(s.final_equity), '', 'from ' + fmtNum(s.initial_cash, 0)),
    statCard('Max drawdown', fmtNum(s.max_drawdown_pct) + '%', s.max_drawdown_pct > 0 ? 'bad' : ''),
    statCard('Fills', String(s.fills), '', s.closed_trades + ' closed'),
    statCard('Win rate', s.win_rate_pct === null ? '–' : fmtNum(s.win_rate_pct, 0) + '%'),
    statCard('Realized P&L', fmtNum(s.realized_pnl), sign(s.realized_pnl)),
    statCard('Time invested', fmtNum(s.exposure_pct, 0) + '%'),
  );
  const longest = results.longest_holding;
  if (longest) stats.append(statCard('Longest holding', longest.time, '', `${symbolLabel(longest.symbol)}, from ${longest.from}${longest.still_held ? ', still held' : ''}`));
  renderSums(results);
  $('bt-costs').textContent = s.costs.note;
  $('bt-fill-note').textContent = s.fill_note;

  const warn = $('warnings');
  const notes = [...b.warnings];
  if (!s.fills) notes.push('The strategy never traded on these prices. Its buy condition may not have been met: try another pattern, other prices, or change its settings.');
  warn.hidden = !notes.length;
  warn.textContent = notes.join('\n');

  const shown = state.holders.bt && (b.symbols || []).includes(state.holders.bt.symbol) ? state.holders.bt.symbol : b.symbol;
  showBacktestCharts(b, shown);
  drawStrips($('strip'), b.timelines, b.bars.map((x) => x.label));

  const tradeRow = (t) => ({
    onclick: () => {
      if (state.holders.bt.symbol !== t.symbol && (b.symbols || []).includes(t.symbol)) showBacktestCharts(b, t.symbol);
      state.holders.bt.kit.focus(t.bar);
      $('bt-charts').scrollIntoView({ block: 'nearest' });
    },
    cells: [
      [String(t.bar)], [t.label], [b.symbols && b.symbols.length > 1 || t.symbol !== b.symbol ? t.side + ' ' + symbolLabel(t.symbol) : t.side, t.side], [fmtNum(t.shares, 4)], [fmtNum(t.price, 4)], [t.process], [t.state],
      [t.pnl === null ? '' : fmtNum(t.pnl), gain(t.pnl)], [t.reason || ''],
    ],
  });
  fillRows(document.querySelector('#trades tbody'), b.trades.map(tradeRow), 'trades');
  $('logs-wrap').hidden = !b.logs.length;
  $('logs').textContent = b.logs.slice(0, 200).join('\n');
  const more = $('logs-all');
  more.hidden = b.logs.length <= 200;
  more.textContent = `Show all ${b.logs.length} lines`;
  more.onclick = () => { more.hidden = true; $('logs').textContent = b.logs.join('\n'); };
}

// Charts are shared by the backtest view and the live dashboard. A "holder"
// keeps the labels the tick/tooltip callbacks read, so a chart can be updated in
// place (new bars appended) instead of being rebuilt every second.

function baseChartOptions(holder, title) {
  // ISO timestamps (live quote feeds) are shortened to `MM-DD HH:MM:SS` so the axis stays readable
  const short = (t) => { const m = /^\d{4}-(\d\d-\d\d)T(\d\d:\d\d(?::\d\d)?)/.exec(t); return m ? `${m[1]} ${m[2]}` : t; };
  const label = (v) => short(holder.labels[Math.round(v)] || '');
  return {
    parsing: false, normalized: true, animation: false, maintainAspectRatio: false,
    interaction: { mode: 'nearest', intersect: false, axis: 'x' },
    layout: { padding: { right: PLOT_PAD_RIGHT } },
    scales: {
      x: {
        type: 'linear', min: 0, max: 1,
        ticks: { callback: label, maxTicksLimit: 4, color: MUTED, align: 'inner', maxRotation: 0 },
        grid: { color: GRID },
      },
      y: {
        ticks: { color: MUTED, callback: (v) => v.toLocaleString(undefined, { maximumFractionDigits: 2 }) }, grid: { color: GRID },
        afterFit: (scale) => { scale.width = Y_AXIS_WIDTH; },
      },
    },
    plugins: {
      title: { display: !!title, text: title, color: '#cfc6be', align: 'start', font: { weight: '600', size: 12 } },
      legend: { align: 'end', labels: { color: MUTED, boxWidth: 12 } },
      decimation: { enabled: true, algorithm: 'lttb', samples: 900 },
    },
  };
}

function destroyCharts(prefix) {
  if (state.holders[prefix] && state.holders[prefix].kit) state.holders[prefix].kit.destroy();
  for (const name of ['price', 'equity', 'dd']) {
    const key = prefix + name;
    if (state.charts[key]) { state.charts[key].destroy(); delete state.charts[key]; }
  }
  delete state.holders[prefix];
}

function createCharts(prefix, ids, data) {
  destroyCharts(prefix);
  const holder = { labels: data.labels };
  state.holders[prefix] = holder;
  const title = (c) => holder.labels[Math.round(c[0].parsed.x)] || '';
  const mk = (name, canvasId, config) => { state.charts[prefix + name] = new window.Chart($(canvasId), config); };

  const priceOpts = baseChartOptions(holder, 'Price · ' + data.symbol);
  priceOpts.plugins.tooltip = {
    callbacks: {
      title,
      label: (c) => {
        const t = c.raw && c.raw.t;
        return t ? `${t.side} ${fmtNum(t.shares, 4)} @ ${fmtNum(t.price, 4)}` + (t.pnl !== null ? `  P&L ${fmtNum(t.pnl)}` : '')
                 : `${c.dataset.label}: ${fmtNum(c.parsed.y, 4)}`;
      },
    },
  };
  mk('price', ids.price, {
    type: 'line',
    data: {
      datasets: [
        { label: 'Close', data: [], borderColor: '#e8914d', borderWidth: 1.4, pointRadius: 0, order: 3 },
        // Legend entries only: charts.js draws the markers so that none hides another.
        { label: 'Buy', marks: 'buy', data: [], backgroundColor: '#2fcf7a', borderColor: '#2fcf7a' },
        { label: 'Sell', marks: 'sell', data: [], backgroundColor: '#ff5c5c', borderColor: '#ff5c5c' },
      ],
    },
    options: priceOpts,
  });

  const eqOpts = baseChartOptions(holder, 'Equity');
  eqOpts.plugins.tooltip = { callbacks: { title, label: (c) => `${c.dataset.label}: ${fmtNum(c.parsed.y)}` } };
  mk('equity', ids.equity, {
    type: 'line',
    data: {
      datasets: [
        { label: 'Strategy', data: [], borderColor: '#2fcf7a', borderWidth: 1.6, pointRadius: 0 },
        { label: 'Buy & hold', data: [], borderColor: '#8a8178', borderDash: [5, 4], borderWidth: 1.2, pointRadius: 0 },
      ],
    },
    options: eqOpts,
  });

  const ddOpts = baseChartOptions(holder, 'Drawdown (%)');
  ddOpts.scales.y.max = 0;
  ddOpts.plugins.legend = { display: false };
  ddOpts.plugins.tooltip = { callbacks: { title, label: (c) => `drawdown ${fmtNum(c.parsed.y)}%` } };
  mk('dd', ids.dd, {
    type: 'line',
    data: { datasets: [{ label: 'Drawdown', data: [], borderColor: '#ff5c5c', backgroundColor: 'rgba(255,92,92,.22)', fill: 'origin', borderWidth: 1, pointRadius: 0 }] },
    options: ddOpts,
  });

  const chart = (name) => state.charts[prefix + name];
  const stripId = prefix === 'bt' ? 'strip' : 'lv-strip';
  holder.kit = ChartKit.create({
    key: prefix,
    identity: data.identity || data.symbol,
    box: $(prefix === 'bt' ? 'bt-charts' : 'lv-charts'),
    bars: true,
    labelOf: (x) => holder.labels[Math.round(x)] || '',
    xOf: (label) => { const i = holder.labels.indexOf(label); return i < 0 ? undefined : i; },
    onRange: (min, max) => { const box = $(stripId); box.ckRange = [min, max]; if (box.ckDraw) box.ckDraw(); },
    charts: [
      { chart: chart('price'), name: 'price', log: true, compare: true },
      { chart: chart('equity'), name: 'equity', log: true, compare: true, hideable: 'equity' },
      { chart: chart('dd'), name: 'drawdown', hideable: 'drawdown', fixedMax: 0 },
    ],
  });
  if (data.symbols && data.symbols.length > 1 && data.onSymbol) {
    const select = el('select', { className: 'ck-symbol', title: 'Which stock the price chart shows' });
    for (const s of data.symbols) select.append(el('option', { value: s, textContent: s, selected: s === data.symbol }));
    select.onchange = () => data.onSymbol(select.value);
    holder.kit.extra.append(select);
  }
}

/**
 * data: { symbol, labels, close, equity, buyHold, drawdown, trades, offset }
 * `offset` is the absolute bar index of labels[0] (trades carry absolute bars).
 */
function showCharts(prefix, ids, data) {
  const existing = state.charts[prefix + 'price'];
  const identity = data.identity || data.symbol;
  if (!existing || existing.canvas !== $(ids.price) || state.holders[prefix].symbol !== data.symbol || state.holders[prefix].identity !== identity) createCharts(prefix, ids, data);
  const holder = state.holders[prefix];
  holder.labels = data.labels;
  holder.symbol = data.symbol;
  holder.identity = identity;
  const xy = (values) => values.map((y, x) => ({ x, y }));
  const many = data.symbols && data.symbols.length > 1;
  const text = (t) => `${t.side} ${fmtNum(t.shares, 4)}${many || t.symbol !== data.symbol ? ' ' + symbolLabel(t.symbol) : ''} @ ${fmtNum(t.price, 4)}` + (t.pnl === null || t.pnl === undefined ? '' : `  P&L ${fmtNum(t.pnl)}`);
  const visible = data.trades.filter((t) => t.bar >= data.offset);
  const xmax = Math.max(data.labels.length - 1, 1);

  const price = state.charts[prefix + 'price'];
  price.data.datasets[0].data = xy(data.close);
  const eq = state.charts[prefix + 'equity'];
  eq.data.datasets[0].data = xy(data.equity);
  eq.data.datasets[1].data = xy(data.buyHold);
  const dd = state.charts[prefix + 'dd'];
  dd.data.datasets[0].data = xy(data.drawdown);
  const mark = (t, y) => ({ x: t.bar - data.offset, y, side: t.side, text: text(t) });
  // The price chart takes its stock's trades at their price, and the option trades on that
  // stock at the stock's close on that bar (the contract and its price are in the hover text).
  // Trades with no price chart here (another stock of a live run) are marked on the equity
  // chart, so every one can be seen.
  const underlying = (t) => (parseOption(t.symbol) || {}).root || t.symbol;
  const onPrice = [];
  for (const t of visible) {
    if (t.symbol === data.symbol) onPrice.push(mark(t, t.price));
    else if (underlying(t) === data.symbol) {
      const y = data.close[t.bar - data.offset];
      if (y !== undefined && y !== null) onPrice.push(mark(t, y));
    }
  }
  holder.kit.setMarkers(price, onPrice);
  const charted = data.symbols || [data.symbol];
  const elsewhere = visible.filter((t) => !charted.includes(underlying(t)));
  holder.kit.setMarkers(eq, elsewhere.map((t) => mark(t, data.equity[Math.min(t.bar - data.offset, data.equity.length - 1)])));
  // A backtest run over other dates is shown whole; one over the same dates keeps the zoom.
  holder.kit.setData(0, xmax, prefix === 'bt' ? `${data.labels[0]}|${data.labels[data.labels.length - 1]}|${data.labels.length}` : undefined);
}

function backtestChartData(b, symbol = b.symbol) {
  const symbols = b.symbols && b.symbols.length ? b.symbols : [b.symbol];
  const labels = b.bars.map((x) => x.label);
  return {
    symbol, symbols, offset: 0, labels, close: symbol === b.symbol ? b.bars.map((x) => x.close) : (b.closes || {})[symbol] || [],
    equity: b.equity, buyHold: b.buy_hold, drawdown: b.drawdown_pct, trades: b.trades,
    identity: `${symbols.join(',')}:${symbol}`,
    onSymbol: (next) => showBacktestCharts(b, next),
  };
}

function showBacktestCharts(b, symbol) {
  const data = backtestChartData(b, symbol);
  showCharts('bt', { price: 'chart-price', equity: 'chart-equity', dd: 'chart-dd' }, data);
}

const stateColors = new Map();
function colorFor(name) {
  if (!stateColors.has(name)) stateColors.set(name, PALETTE[stateColors.size % PALETTE.length]);
  return stateColors.get(name);
}

const stripObservers = new Map();

/** A lane per process showing which state it was in on each bar, aligned with the charts' plot area. */
function drawStrips(box, timelines, labels) {
  box.textContent = '';
  const n = labels.length;
  if (!n) return;
  const lanes = timelines.map((tl) => {
    const wrap = el('div');
    wrap.append(el('div', { className: 'muted', style: 'font-size:10.5px;margin-left:' + Y_AXIS_WIDTH + 'px', textContent: tl.process }));
    const canvas = el('canvas');
    wrap.append(canvas);
    box.append(wrap);
    return { tl, canvas };
  });
  const legend = el('div', { className: 'strip-legend', style: 'margin-left:' + Y_AXIS_WIDTH + 'px' });
  const seen = new Set();
  for (const { tl } of lanes) {
    for (const name of tl.states) {
      if (seen.has(name)) continue;
      seen.add(name);
      const item = el('span');
      item.append(el('i', { style: 'background:' + colorFor(name) }), document.createTextNode(name));
      legend.append(item);
    }
  }
  box.append(el('div', { className: 'muted', style: 'font-size:11px;margin:4px 0 0 ' + Y_AXIS_WIDTH + 'px', textContent: 'State each process was in when it woke up on each bar' }), legend);

  const draw = () => {
    const w = Math.max(20, box.clientWidth - Y_AXIS_WIDTH - PLOT_PAD_RIGHT);
    const dpr = window.devicePixelRatio || 1;
    const [min, max] = box.ckRange || [0, n - 1];
    for (const { tl, canvas } of lanes) {
      canvas.width = Math.round(w * dpr);
      canvas.height = Math.round(15 * dpr);
      canvas.style.width = w + 'px';
      canvas.style.height = '15px';
      canvas.style.marginLeft = Y_AXIS_WIDTH + 'px';
      const ctx = canvas.getContext('2d');
      ctx.scale(dpr, dpr);
      const x = (i) => (max > min ? ((i - min) / (max - min)) * w : 0);
      let start = 0;
      for (let i = 1; i <= n; i++) {
        if (i === n || tl.series[i] !== tl.series[start]) {
          ctx.fillStyle = colorFor(tl.states[tl.series[start]]);
          const x0 = Math.max(0, x(start));
          const x1 = Math.min(w, x(i === n ? n - 1 : i));
          if (x1 >= 0 && x0 <= w) ctx.fillRect(x0, 0, Math.max(1, x1 - x0), 15);
          start = i;
        }
      }
      canvas.onmousemove = (ev) => {
        const idx = Math.round(min + (ev.offsetX / w) * (max - min));
        const bar = Math.min(Math.max(idx, 0), n - 1);
        canvas.title = `${labels[bar]}: ${tl.states[tl.series[bar]]}`;
      };
    }
  };
  box.ckDraw = draw;
  draw();
  const old = stripObservers.get(box.id);
  if (old) old.disconnect();
  const observer = new ResizeObserver(draw);
  observer.observe(box);
  stripObservers.set(box.id, observer);
}

// ---- tests -------------------------------------------------------------------

function setTestsPill(summary) {
  const pill = $('tests-pill');
  if (!summary) { pill.hidden = true; return; }
  pill.hidden = false;
  pill.textContent = `${summary.passed}/${summary.passed + summary.failed}`;
  pill.className = 'pill ' + (summary.failed ? 'bad' : 'good');
}

async function runTests(focus = true) {
  if (focus) switchTab('tests');
  const box = $('test-error');
  const list = $('test-results');
  try {
    const r = await api('POST', '/api/test', { source: editor.getValue(), tests: $('tests-text').value });
    list.textContent = '';
    if (!r.ok) {
      box.hidden = false;
      box.textContent = r.error;
      setTestsPill(null);
      return;
    }
    box.hidden = true;
    setTestsPill(r);
    for (const t of r.results) {
      const li = el('li', { className: t.passed ? 'pass' : 'fail' });
      li.append(el('div', { className: 'name', textContent: (t.passed ? '✔ ' : '✘ ') + t.name }));
      const detail = t.error ? 'Could not run: ' + t.error : t.failures.join('\n');
      if (detail) li.append(el('div', { className: 'detail', textContent: detail }));
      list.append(li);
    }
    say(`${r.passed} passed, ${r.failed} failed`, r.failed ? 'err' : 'ok');
  } catch (e) {
    say(e.message, 'err');
  }
}

function addGoldenTest() {
  if (!state.golden) return;
  let doc;
  const text = $('tests-text').value.trim();
  try {
    doc = text ? JSON.parse(text) : { tests: [] };
    if (!Array.isArray(doc.tests)) throw new Error('"tests" must be an array');
  } catch (e) {
    say('The test file is not valid JSON: ' + e.message, 'err');
    switchTab('tests');
    return;
  }
  const test = { ...state.golden, name: `captured from backtest #${doc.tests.length + 1}` };
  doc.tests.push(test);
  $('tests-text').value = fmtJson(doc);
  state.testsDirty = true;
  switchTab('tests');
  say('Test added. Save to keep it.', 'ok');
}

const TEST_TEMPLATE = {
  tests: [{
    name: 'describe the behaviour you expect',
    prices: [100, 98, 95, 99, 104, 110],
    params: {},
    expect: { min_trades: 1 },
  }],
};

// ---- AI ----------------------------------------------------------------------

async function loadAiStatus() {
  try {
    const s = await api('GET', '/api/ai/status');
    state.ai.enabled = s.enabled;
    $('ai-status').textContent = s.enabled ? `Using ${s.connection || 'your default AI connection'} (${s.model}). Your AI service may charge for each request.` : (s.note || 'AI is not available.');
    // A connection that isn't set up yet is one button away; other reasons (AI switched off) stay as text.
    $('ai-setup').hidden = s.enabled || /turned off/.test(s.note || '');
    $('ai-status').hidden = !$('ai-setup').hidden;
    renderStart();
    updateChatEnabled();
  } catch (e) {
    $('ai-status').textContent = e.message;
  }
}

/** Shows markdown as safe HTML: marked renders it and DOMPurify cleans it. Plain text if the libraries could not load. */
function renderMarkdown(node, text) {
  if (window.marked && window.DOMPurify) {
    node.classList.remove('plain');
    node.innerHTML = DOMPurify.sanitize(marked.parse(text, { gfm: true, async: false }), { USE_PROFILES: { html: true } });
    node.querySelectorAll('a[href]').forEach((a) => { a.target = '_blank'; a.rel = 'noopener noreferrer'; });
  } else {
    node.classList.add('plain');
    node.textContent = text;
  }
}

/** POSTs `body` and reads the server-sent events that come back. `handlers` maps an event name to a function of its payload; returns the payload of `done`. */
async function sseRequest(url, body, handlers, signal) {
  const res = await fetch(url, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body), signal });
  if (!res.ok || !res.body) {
    let data = null;
    try { data = await res.json(); } catch { /* not JSON */ }
    throw new Error((data && data.error) || `${res.status} ${res.statusText}`);
  }
  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  let result = null;
  const handle = (block) => {
    let event = 'message';
    const data = [];
    for (const line of block.split('\n')) {
      if (line.startsWith('event:')) event = line.slice(6).trim();
      else if (line.startsWith('data:')) data.push(line.slice(5).replace(/^ /, ''));
    }
    if (!data.length) return;
    const payload = JSON.parse(data.join('\n'));
    if (event === 'done') result = payload;
    else if (event === 'error') throw new Error(payload.error);
    else if (handlers[event]) handlers[event](payload);
  };
  for (;;) {
    const { value, done } = await reader.read();
    buffer += decoder.decode(value || new Uint8Array(), { stream: !done });
    let at;
    while ((at = buffer.indexOf('\n\n')) >= 0) {
      handle(buffer.slice(0, at));
      buffer = buffer.slice(at + 2);
    }
    if (done) break;
  }
  if (buffer.trim()) handle(buffer);
  if (!result) throw new Error('the answer stopped before it was complete');
  return result;
}

// ---- AI chat ---------------------------------------------------------------

const CHAT_KEY = 'ezt.chat.v1';
const CHAT_KEEP = 40;

function updateChatEnabled() {
  const off = !state.ai.enabled;
  $('chat-send').disabled = off || state.chat.busy;
  $('chat-input').disabled = off;
  document.querySelectorAll('#chat-chips .chip').forEach((c) => { c.disabled = off || state.chat.busy; });
}

function saveChat() {
  try { localStorage.setItem(CHAT_KEY, JSON.stringify(state.chat.messages.slice(-CHAT_KEEP))); } catch { /* storage full or off */ }
}

function chatScroll(force) {
  const log = $('chat-log');
  if (force || log.scrollHeight - log.scrollTop - log.clientHeight < 80) log.scrollTop = log.scrollHeight;
}

function chatEmptyNote() {
  const log = $('chat-log');
  if (log.children.length) return;
  const n = document.createElement('div');
  n.className = 'chat-empty';
  n.textContent = 'Tell me what you want in plain words: a new strategy, a change ("add a 5% stop-loss"), something to remove, or "test it". I can edit the editor, run tests and run backtests for you.';
  log.appendChild(n);
}

function chatAdd(role, text) {
  const log = $('chat-log');
  log.querySelector('.chat-empty')?.remove();
  const el = document.createElement('div');
  el.className = 'msg ' + role;
  if (role === 'assistant') {
    const md = document.createElement('div');
    md.className = 'md';
    renderMarkdown(md, text);
    el.appendChild(md);
  } else {
    el.textContent = text;
  }
  log.appendChild(el);
  return el;
}

function chatRestore() {
  let saved = [];
  try { saved = JSON.parse(localStorage.getItem(CHAT_KEY) || '[]'); } catch { /* ignore */ }
  state.chat.messages = Array.isArray(saved) ? saved.filter((m) => m && typeof m.content === 'string' && (m.role === 'user' || m.role === 'assistant')) : [];
  $('chat-log').textContent = '';
  for (const m of state.chat.messages) chatAdd(m.role, m.content);
  chatEmptyNote();
  chatScroll(true);
}

/** Puts `text` in the editor as one undoable step; returns what it replaced. */
function chatApplyToEditor(text) {
  const before = editor.getValue();
  editor.pushUndoStop();
  editor.executeEdits('ai-chat', [{ range: editor.getModel().getFullModelRange(), text }]);
  editor.pushUndoStop();
  return before;
}

function chatToolCard(ev) {
  const card = document.createElement('div');
  card.className = 'tool' + (ev.ok ? '' : ' bad');
  const head = document.createElement('div');
  head.className = 'head';
  const dot = document.createElement('span'); dot.className = 'dot';
  const name = document.createElement('span'); name.className = 'name'; name.textContent = ev.name;
  const sum = document.createElement('span'); sum.className = 'sum'; sum.textContent = ev.summary;
  head.append(dot, name, sum);
  if (ev.source != null) {
    const before = chatApplyToEditor(ev.source);
    const undo = document.createElement('button');
    undo.className = 'btn';
    undo.textContent = 'Undo';
    let undone = false;
    undo.onclick = () => {
      chatApplyToEditor(undone ? ev.source : before);
      undone = !undone;
      undo.textContent = undone ? 'Redo' : 'Undo';
    };
    head.appendChild(undo);
  }
  card.appendChild(head);
  if (ev.detail && ev.detail.trim() !== ev.summary.trim()) {
    const d = document.createElement('details');
    const sm = document.createElement('summary'); sm.textContent = 'Details';
    const pre = document.createElement('pre'); pre.textContent = ev.detail;
    d.append(sm, pre);
    card.appendChild(d);
  }
  return card;
}

async function chatSend(text) {
  text = (text || '').trim();
  if (!text || state.chat.busy || !state.ai.enabled) return;
  state.chat.busy = true;
  updateChatEnabled();
  $('chat-input').value = '';
  state.chat.messages.push({ role: 'user', content: text });
  chatAdd('user', text);
  const box = document.createElement('div');
  box.className = 'msg assistant';
  $('chat-log').appendChild(box);
  chatScroll(true);

  const abort = new AbortController();
  const stop = $('chat-stop');
  stop.hidden = false;
  stop.onclick = () => abort.abort();
  const started = Date.now();
  const timer = setInterval(() => { $('chat-busy').textContent = `working… ${Math.round((Date.now() - started) / 1000)}s`; }, 500);

  let cur = null; // the text block being written
  let curText = '';
  let frame = 0;
  let said = '';
  const paint = () => { frame = 0; if (cur) { renderMarkdown(cur, curText); chatScroll(false); } };
  const endText = () => {
    cancelAnimationFrame(frame); frame = 0;
    if (cur) { cur.classList.remove('streaming-text'); renderMarkdown(cur, curText); }
    cur = null; curText = '';
  };
  try {
    const done = await sseRequest('/api/ai/chat/stream', { messages: state.chat.messages.slice(-CHAT_KEEP), source: editor.getValue() }, {
      delta: (p) => {
        if (!cur) {
          cur = document.createElement('div');
          cur.className = 'md streaming-text';
          box.appendChild(cur);
        }
        curText += p.text;
        said += p.text;
        if (!frame) frame = requestAnimationFrame(paint);
      },
      tool: (ev) => { endText(); box.appendChild(chatToolCard(ev)); chatScroll(true); },
    }, abort.signal);
    endText();
    if (!done.ok) throw new Error(done.error);
    state.chat.messages.push({ role: 'assistant', content: done.reply || '(done)' });
    if (!box.children.length) { chatAdd('assistant', done.reply || '(done)'); box.remove(); }
  } catch (e) {
    endText();
    if (said.trim()) state.chat.messages.push({ role: 'assistant', content: said.trim() });
    if (!box.children.length) box.remove();
    const err = document.createElement('div');
    err.className = 'msg error';
    err.textContent = e.name === 'AbortError' ? 'Stopped.' : e.message;
    $('chat-log').appendChild(err);
  } finally {
    clearInterval(timer);
    $('chat-busy').textContent = '';
    stop.hidden = true;
    state.chat.busy = false;
    updateChatEnabled();
    saveChat();
    chatScroll(true);
    $('chat-input').focus();
  }
}

// ---- live deployments -----------------------------------------------------------

const live = { view: 'editor', list: [], meta: null, selected: null, cur: null, last: null, timer: 0, filter: 'all', brokers: { list: [], kill: false, allow_live: false }, brokerTick: 0 };
const LIVE_MAX_POINTS = 20000;
const MAX_ACTIVITY = 600;

// ---- get started ------------------------------------------------------------
// The first steps, with what is already set up ticked off. Only "hidden" and the first backtest are
// remembered in this browser; the rest is read from Studio.

const START_KEY = 'ezt-start';
const startUi = { hidden: false, done: {} };
try {
  const saved = JSON.parse(localStorage.getItem(START_KEY) || '{}');
  startUi.hidden = !!saved.hidden;
  startUi.done.backtest = !!saved.backtest;
} catch { /* a blocked or damaged store starts fresh */ }

function saveStart() {
  try { localStorage.setItem(START_KEY, JSON.stringify({ hidden: startUi.hidden, backtest: !!startUi.done.backtest })); } catch { /* private window */ }
}

function startDone(step) {
  if (startUi.done[step]) return;
  startUi.done[step] = true;
  saveStart();
  renderStart();
}

async function refreshStart() {
  renderStart();
  if (startUi.hidden) return;
  const [data, runs] = await Promise.all([api('GET', '/api/data-providers').catch(() => null), api('GET', '/api/paper').catch(() => null)]);
  if (data) startUi.done.data = (data.providers || []).some((p) => p.ready);
  if (runs) startUi.done.paper = (runs.runs || []).length > 0;
  renderStart();
}

function renderStart() {
  $('tab-btn-start').hidden = startUi.hidden;
  if (startUi.hidden) return;
  startUi.done.ai = state.ai.enabled;
  const steps = [
    ['backtest', 'Run a backtest', 'Studio opened an example strategy. See how it would have done on made-up prices.', 'Run it', runBacktest],
    ['ai', 'Connect an AI', 'Then ask the assistant for a strategy in plain words. You need a key from an AI service.', 'Connect', () => goSettings(AI_SECTION)],
    ['data', 'Connect market data', 'Backtest and run strategies on real prices. Some data services need no key.', 'Connect', () => goSettings(DATA_SECTION)],
    ['paper', 'Start a paper run', 'Follow a strategy for weeks on real prices with practice money.', 'Open Paper', () => $('view-paper').click()],
  ];
  const next = steps.find(([id]) => !startUi.done[id]);
  const ol = $('start-steps');
  ol.textContent = '';
  for (const step of steps) {
    const [id, title, text, action, run] = step;
    const done = !!startUi.done[id];
    const li = el('li', { className: done ? 'done' : '' }, el('div', { className: 'st' }, el('b', { textContent: title }), el('p', { textContent: done ? 'Done.' : text })));
    if (!done) {
      const b = el('button', { type: 'button', className: step === next ? 'btn primary' : 'btn', textContent: action });
      b.addEventListener('click', run);
      li.append(b);
    }
    ol.append(li);
  }
}

function closeMenus(except) {
  document.querySelectorAll('details.menu[open]').forEach((m) => { if (m !== except) m.open = false; });
}

function setView(view) {
  $('view-editor').classList.toggle('active', view === 'editor');
  if (view === 'editor' && live.view !== view) { loadAiStatus(); refreshStart(); if ($('data-kind').value === 'provider') loadHistoryProviders(); }
  live.view = view;
  $('view-live').classList.toggle('active', view === 'live');
  document.querySelector('.layout').hidden = view !== 'editor';
  document.querySelector('.file-actions').hidden = view !== 'editor';
  document.querySelector('.run-actions').hidden = view !== 'editor';
  $('live-view').hidden = view !== 'live';
  $('compare-view').hidden = view !== 'compare';
  $('view-compare').classList.toggle('active', view === 'compare');
  $('options-view').hidden = view !== 'options';
  $('view-options').classList.toggle('active', view === 'options');
  $('paper-view').hidden = view !== 'paper';
  $('view-paper').classList.toggle('active', view === 'paper');
  $('cluster-view').hidden = view !== 'cluster';
  $('view-cluster').classList.toggle('active', view === 'cluster');
  $('settings-view').hidden = view !== 'settings';
  $('view-settings').classList.toggle('active', view === 'settings');
  // Compare, Options and Cluster sit under More, which shows the one that is open.
  const extra = { compare: 'Compare', options: 'Options', cluster: 'Cluster' }[view];
  $('more-label').textContent = extra || 'More';
  $('more-label').classList.toggle('active', !!extra);
  closeMenus();
  clearTimeout(live.timer);
  clearTimeout(cluster.timer);
  if (view === 'live') liveLoop(true);
  if (view === 'compare') openCompare();
  if (view === 'options') openOptions();
  if (view === 'paper') openPaper();
  else if (typeof paper !== 'undefined') clearTimeout(paper.timer);
  if (view === 'cluster') clusterLoop(true);
  if (view === 'settings') openSettings();
}

// ---- settings -----------------------------------------------------------------
// The page is built from the schema that GET /api/settings returns, so sections that other
// parts of the platform register (data providers, brokerages, databases, AI providers…) show
// up here without changes to this file. Secrets are write-only: the server only says whether
// one is set.

const SETTINGS_TOKEN_KEY = 'ezt-settings-token';
const settingsUi = { data: null, section: null, conn: null };

function settingsSection(id) {
  return settingsUi.data && settingsUi.data.schema.find((s) => s.id === id);
}

function sourceText(view) {
  if (!view) return '';
  if (view.locked) return view.source;
  if (view.source === 'default') return 'default';
  if (view.source === 'saved') return 'saved here';
  return view.source;
}

// One input for a field. read() returns undefined for "unchanged", null for "reset or clear"
// and the new value otherwise.
function settingsInput(f, view, opts = {}) {
  const editable = settingsUi.data.editable && !(view && view.locked);
  const id = 'sf-' + Math.random().toString(36).slice(2);
  const wrap = el('div', { className: 'fi' });
  const current = view && 'value' in view ? view.value : f.default;
  let input;
  let cleared = false;
  if (isSignIn(f)) {
    // Nothing to type: the brokerage gives it, after a sign-in in the browser.
    input = el('input', { type: 'hidden', id });
    if (!(view && view.set)) wrap.append(el('span', { className: 'muted', textContent: 'Save first, then press Sign in next to the connection.' }));
  } else if (f.kind === 'bool') {
    input = el('input', { type: 'checkbox', id, checked: !!current });
  } else if (f.kind === 'select') {
    input = el('select', { id });
    f.options.forEach((o, i) => input.append(el('option', { value: o, textContent: o === '' ? (f.emptyLabel || '(not set)') : (f.option_labels || [])[i] || o })));
    input.value = current == null ? '' : String(current);
  } else if (f.kind === 'map') {
    input = el('textarea', { id, rows: 4, spellcheck: false });
    input.value = current && typeof current === 'object' ? Object.entries(current).map(([k, v]) => `${k} = ${v}`).join('\n') : '';
    input.placeholder = f.placeholder || 'one name = value per line';
  } else if (f.kind === 'secret') {
    input = el('input', { type: 'password', id, autocomplete: 'new-password', spellcheck: false });
    input.placeholder = view && view.set ? 'saved: leave empty to keep' : (f.placeholder || 'not set');
  } else {
    const numeric = f.kind === 'integer' || f.kind === 'number';
    input = el('input', { type: numeric ? 'number' : 'text', id, spellcheck: false });
    if (numeric) {
      input.step = f.kind === 'integer' ? '1' : 'any';
      if (f.min != null) input.min = f.min;
      if (f.max != null) input.max = f.max;
    }
    if (f.kind === 'list') input.value = Array.isArray(current) ? current.join(', ') : '';
    else input.value = current == null ? '' : String(current);
    input.placeholder = f.placeholder || (f.kind === 'list' ? 'comma separated' : (f.default != null && f.default !== '' ? String(f.default) : ''));
  }
  input.disabled = !editable;
  wrap.append(input);
  if (f.kind === 'secret' && view) {
    if (view.set) wrap.append(el('span', { className: 'badge set', textContent: view.env ? 'from ${' + view.env + '}' : isSignIn(f) ? 'signed in' : 'set' }));
    if (view.set && editable && view.source !== 'default' && !String(view.source).startsWith('environment')) {
      const clear = el('button', { type: 'button', className: 'linkish', textContent: 'Clear' });
      clear.addEventListener('click', () => { cleared = !cleared; clear.textContent = cleared ? 'Will be cleared (undo)' : 'Clear'; input.disabled = cleared; });
      wrap.append(clear);
    }
  }
  if (view && view.locked) wrap.append(el('span', { className: 'badge locked', textContent: 'set by ' + view.source, title: 'Change or remove the command-line flag to edit this here' }));
  else if (view && opts.showSource && f.kind !== 'secret') wrap.append(el('span', { className: 'badge', textContent: sourceText(view) }));
  if (f.restart) wrap.append(el('span', { className: 'badge restart', textContent: 'restart', title: 'Takes effect when Studio restarts' }));
  let reset = false;
  if (opts.showSource && editable && view && view.source === 'saved' && f.kind !== 'secret') {
    const b = el('button', { type: 'button', className: 'linkish', textContent: 'Reset', title: 'Go back to the environment variable or the default' });
    b.addEventListener('click', () => { reset = !reset; b.textContent = reset ? 'Will reset (undo)' : 'Reset'; input.disabled = reset; });
    wrap.append(b);
  }
  const read = () => {
    if (!editable) return undefined;
    if (reset) return null;
    if (f.kind === 'secret') {
      if (cleared) return null;
      return input.value === '' ? undefined : input.value;
    }
    let v;
    if (f.kind === 'bool') v = input.checked;
    else if (f.kind === 'integer' || f.kind === 'number') v = input.value.trim() === '' ? null : Number(input.value);
    else if (f.kind === 'list') v = input.value.split(/[,\n]/).map((s) => s.trim()).filter(Boolean);
    else if (f.kind === 'map') {
      v = {};
      for (const line of input.value.split('\n')) {
        const i = line.indexOf('=');
        if (line.trim() && i > 0) v[line.slice(0, i).trim()] = line.slice(i + 1).trim();
      }
    }
    else v = input.value.trim() === '' ? null : input.value.trim();
    if (opts.always) return v;
    const before = current == null ? null : current;
    const empty = f.kind === 'list' ? [] : f.kind === 'map' ? {} : null;
    return JSON.stringify(v) === JSON.stringify(before == null ? empty : before) ? undefined : v;
  };
  const row = el('div', { className: 'set-field' });
  const label = el('label', { className: 'fl', htmlFor: id, textContent: f.label });
  if (f.required) label.append(el('span', { className: 'req', textContent: ' *' }));
  row.append(label, wrap);
  const told = isSignIn(f) || (f.help || '').includes('${');
  const help = [f.help, f.env ? `Environment variable: ${f.env}` : '', f.kind === 'secret' && !told ? 'You can also type ${NAME} to read it from an environment variable.' : '']
    .filter(Boolean).map((t, i, all) => (i < all.length - 1 && !/[.!?]$/.test(t) ? t + '.' : t)).join(' ');
  if (help) row.append(el('div', { className: 'fh', textContent: help }));
  return { row, read, now: () => (f.kind === 'bool' ? input.checked : input.value.trim()), key: f.key };
}

function collect(inputs) {
  const values = {};
  for (const i of inputs) {
    const v = i.read();
    if (v !== undefined) values[i.key] = v;
  }
  return values;
}

function renderSteps(ul, r) {
  ul.textContent = '';
  for (const st of r.steps) {
    const li = el('li');
    li.append(el('b', { className: st.ok ? 'ok' : 'no', textContent: st.ok ? '✓' : '✖' }), el('span', { textContent: `${st.name}: ${st.detail}` }));
    ul.append(li);
  }
  if (!r.steps.length) ul.append(el('li', { className: 'muted', textContent: 'The test returned nothing.' }));
}

function afterSave(r, what) {
  const parts = [`${what} saved.`];
  if (r && r.cleared_secrets && r.cleared_secrets.length) parts.push(`Re-enter ${r.cleared_secrets.join(', ')}: the address changed, so the saved secret was not kept.`);
  if (r && r.restart) parts.push('Restart Studio for it to take effect.');
  say(parts.join(' '), 'ok');
}

async function loadSettings() {
  settingsUi.data = await api('GET', '/api/settings');
  const pending = settingsUi.data.restart_pending;
  $('settings-pill').hidden = !pending.length;
  $('settings-pill').textContent = pending.length ? 'restart' : '';
  return settingsUi.data;
}

async function openSettings(sectionId) {
  try { await loadSettings(); } catch (e) { say('Cannot load the settings: ' + e.message, 'err'); return; }
  try { await loadAi(); } catch (e) { aiUi.loadError = e.message; }
  try { await loadGallery(); } catch { /* the buttons are left out; everything can still be added by hand */ }
  const sections = settingsUi.data.schema;
  if (!sections.length) return;
  // AI comes first: it is what most people open Settings for.
  if (sectionId || (!PAGE_SECTIONS.includes(settingsUi.section) && !settingsSection(settingsUi.section))) settingsUi.section = sectionId || AI_SECTION;
  renderSettings();
  openPageSection();
}

async function exportSettings() {
  try {
    const doc = await api('GET', '/api/settings/export');
    const url = URL.createObjectURL(new Blob([JSON.stringify(doc, null, 2) + '\n'], { type: 'application/json' }));
    const a = el('a', { href: url, download: 'eztrading-settings.json' });
    document.body.append(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
    say('Exported. Secret values are not in the file; add them again where you import it, or use ${NAME}.', 'ok');
  } catch (e) { say(e.message, 'err'); }
}

/** Where each kind of record in an `eztrading-config` file is imported. */
const CONFIG_IMPORTS = [
  { kinds: ['broker_mapping', 'brokers'], url: '/api/brokers/import', say: (r) => [
    r.mappings && r.mappings.length ? `brokerage types ${r.mappings.join(', ')}` : '',
    r.connections && r.connections.length ? `accounts ${r.connections.join(', ')}` : '',
  ], errors: (r) => r.errors || [] },
  { kinds: ['inference_provider', 'inference_connection'], url: '/api/inference/import', say: (r) => [
    r.imported && r.imported.providers && r.imported.providers.length ? `AI providers ${r.imported.providers.join(', ')}` : '',
    r.imported && r.imported.connections && r.imported.connections.length ? `AI connections ${r.imported.connections.join(', ')}` : '',
  ], errors: () => [] },
  { kinds: ['data_provider'], url: '/api/data-providers/import', say: (r) => [r.imported && r.imported.length ? `market-data providers ${r.imported.join(', ')}` : ''], errors: () => [] },
];

/** Imports an `eztrading-config` file: brokerage types and accounts, AI providers and connections, market-data providers. */
async function importConfigDoc(doc, name) {
  const records = Array.isArray(doc.configs) ? doc.configs : null;
  const groups = [];
  for (const g of CONFIG_IMPORTS) {
    let part = null;
    if (records) {
      const mine = records.filter((c) => g.kinds.includes(c && c.kind));
      if (mine.length) part = { ...doc, configs: mine };
    } else if (g.url.includes('brokers') && (doc.api || doc.mapping)) part = doc;
    else if (g.url.includes('inference') && doc.provider && doc.model) part = doc;
    if (part) groups.push([g, part]);
  }
  const other = records ? records.filter((c) => !CONFIG_IMPORTS.some((g) => g.kinds.includes(c && c.kind))) : [];
  if (!groups.length) { say(`Nothing was imported: ${name} has no brokerage, AI or market-data records Studio can read here.`, 'err'); return; }
  const names = groups.map(([g]) => (g.url.includes('brokers') ? 'brokerage' : g.url.includes('inference') ? 'AI' : 'market-data')).join(', ');
  const ok = await choose({ title: `Import ${name}?`, text: `It holds ${names} records. Records with the same name are replaced.`, options: [{ id: 'import', label: 'Import', cls: 'primary' }] });
  if (!ok) return;
  const done = [];
  const problems = [];
  for (const [g, part] of groups) {
    try {
      const r = await api('POST', g.url, part);
      done.push(...g.say(r).filter(Boolean));
      problems.push(...g.errors(r));
    } catch (e) { problems.push(e.message); }
  }
  if (other.length) problems.push(`skipped ${other.length} record(s) of other kinds (${[...new Set(other.map((c) => c && c.kind))].join(', ')})`);
  if (done.length) say('Imported: ' + done.join('; ') + (problems.length ? '. Problems: ' + problems.join(' | ') : '.'), problems.length ? 'err' : 'ok');
  else say('Nothing was imported: ' + (problems.join(' | ') || 'no records'), 'err');
  await openSettings();
}

async function importSettings(file) {
  if (!file) return;
  let doc;
  try { doc = JSON.parse(await file.text()); } catch { say('That file is not JSON.', 'err'); return; }
  if (doc && (doc.format === 'eztrading-config' || doc.api || doc.mapping || doc.provider)) { await importConfigDoc(doc, file.name); return; }
  const n = Object.keys((doc && doc.sections) || {}).length;
  const ok = await choose({ title: `Import ${file.name}?`, text: `It changes ${n} section(s): values are replaced and connections with the same name are edited. If any value is invalid, nothing is changed.`, options: [{ id: 'import', label: 'Import', cls: 'primary' }] });
  if (!ok) return;
  try {
    const r = await api('POST', '/api/settings/import', doc);
    const parts = [r.added.length ? `added ${r.added.join(', ')}` : '', r.changed.length ? `changed ${r.changed.join(', ')}` : '', r.skipped.length ? `skipped ${r.skipped.join(', ')} (not in this Studio)` : ''].filter(Boolean);
    say('Imported: ' + (parts.join('; ') || 'nothing to change') + '.', 'ok');
    await openSettings();
  } catch (e) { say('Nothing was imported: ' + e.message, 'err'); }
}

function renderSettingsBanner() {
  const d = settingsUi.data;
  $('set-storage').textContent = d.storage || 'this workspace';
  $('set-file-row').hidden = !d.editable;
  const box = $('set-banner');
  box.textContent = '';
  if (d.storage_warning) box.append(el('div', { className: 'warn-box', textContent: d.storage_warning }));
  if (/^files in /.test(d.storage || '')) box.append(el('div', { className: 'hint', textContent: 'No database is set up, so these settings are kept in files in this workspace. Once a database is set up they are kept there instead.' }));
  if (d.restart_pending.length) box.append(el('div', { className: 'warn-box', textContent: `Restart Studio to apply the changes to: ${d.restart_pending.join(', ')}.` }));
  if (!d.editable) {
    box.append(el('div', { className: 'warn-box', textContent: 'Settings are read-only here because Studio listens beyond this computer. Start it with the environment variable EZT_SETTINGS_TOKEN set to allow changes with that token, or change settings on the server itself.' }));
  } else if (d.needs_token) {
    const has = !!sessionStorage.getItem(SETTINGS_TOKEN_KEY);
    const input = el('input', { type: 'password', placeholder: has ? 'token entered for this tab' : 'settings token', autocomplete: 'off' });
    const save = el('button', { type: 'button', className: 'btn', textContent: 'Use token' });
    save.addEventListener('click', () => {
      if (input.value) sessionStorage.setItem(SETTINGS_TOKEN_KEY, input.value);
      else sessionStorage.removeItem(SETTINGS_TOKEN_KEY);
      input.value = '';
      say(sessionStorage.getItem(SETTINGS_TOKEN_KEY) ? 'Token kept for this browser tab.' : 'Token removed.', 'ok');
      renderSettingsBanner();
    });
    const row = el('div', { className: 'row' }, el('span', { className: 'muted', textContent: 'Changes need the settings token (EZT_SETTINGS_TOKEN). It is kept only for this tab.' }), input, save);
    box.append(row);
  }
}

function renderSettings() {
  const d = settingsUi.data;
  const nav = $('set-sections');
  nav.textContent = '';
  if (settingsUi.section === 'assistant') settingsUi.section = AI_SECTION; // shown in the AI page
  const own = (id) => { const s = settingsSection(id); return s ? [{ id: s.id, title: s.title, count: s.kind === 'connections' ? (d.sections[s.id].connections || []).length : null }] : []; };
  const connections = [
    { id: AI_SECTION, title: 'AI', count: aiUi.connections.length },
    { id: DATA_SECTION, title: 'Market data', count: live.data ? live.data.length : null },
    ...own('brokers'),
    { id: NOTIFY_SECTION, title: 'Notifications', count: null },
    ...own('database'),
  ];
  const shown = [...connections.map((c) => c.id), 'assistant'];
  const rest = d.schema.filter((s) => !shown.includes(s.id)).flatMap((s) => own(s.id));
  rest.push({ id: SAVED_SECRETS, title: 'Saved secrets', count: (d.saved_secrets || []).length });
  for (const [title, items] of [['Connections', connections], ['Studio', rest]]) {
    const ul = el('ul', { className: 'set-list' });
    for (const it of items) {
      const b = el('button', { type: 'button', className: it.id === settingsUi.section ? 'active' : '', textContent: it.title });
      if (it.count !== null) b.append(el('span', { className: 'count', textContent: String(it.count) }));
      b.addEventListener('click', () => { settingsUi.section = it.id; renderSettings(); openPageSection(); });
      ul.append(el('li', {}, b));
    }
    nav.append(el('h3', { className: 'side-h', textContent: title }), ul);
  }
  renderSettingsBanner();
  const body = $('set-body');
  body.textContent = '';
  $('set-data').hidden = settingsUi.section !== DATA_SECTION;
  $('set-notify').hidden = settingsUi.section !== NOTIFY_SECTION;
  if (settingsUi.section === DATA_SECTION || settingsUi.section === NOTIFY_SECTION) return;
  if (settingsUi.section === SAVED_SECRETS) { renderSavedSecrets(body); return; }
  if (settingsUi.section === AI_SECTION) { renderAi(body); return; }
  const s = settingsSection(settingsUi.section);
  body.append(el('h2', { textContent: s.title }));
  if (s.description) body.append(el('p', { className: 'hint', textContent: s.description }));
  if (s.kind === 'single') renderSingleSection(s, body);
  else renderConnectionSection(s, body);
}

// Market data and notifications have their own lists, loaded when their page opens.
function openPageSection() {
  if (settingsUi.section === DATA_SECTION) refreshData().then(() => { if (live.view === 'settings') renderSettings(); }).catch((e) => say(e.message, 'err'));
  if (settingsUi.section === NOTIFY_SECTION) refreshNotify();
}

// Opens Settings on one page, from anywhere else in Studio.
function goSettings(section) {
  settingsUi.section = section;
  setView('settings');
}

function renderSingleSection(s, body, opts = {}) {
  const values = settingsUi.data.sections[s.id].values;
  const inputs = s.fields.map((f) => settingsInput(opts.field ? opts.field(f, values[f.key]) : f, values[f.key], { showSource: true }));
  const box = el('div', { className: 'set-fields' });
  inputs.forEach((i) => box.append(i.row));
  body.append(box);
  const steps = el('ul', { className: 'bt-steps' });
  const row = el('div', { className: 'row' });
  if (settingsUi.data.editable) {
    const save = el('button', { type: 'button', className: 'btn primary', textContent: 'Save' });
    save.addEventListener('click', async () => {
      const changes = collect(inputs);
      if (!Object.keys(changes).length) { say('Nothing changed.'); return; }
      save.disabled = true;
      try {
        const r = await api('PUT', `/api/settings/${encodeURIComponent(s.id)}`, { values: changes });
        afterSave(r, s.title);
        if (s.id === 'cluster') initCluster().catch(() => {});
        await openSettings(opts.reopen || s.id);
      } catch (e) { say(e.message, 'err'); } finally { save.disabled = false; }
    });
    row.append(save);
  }
  if (s.testable && settingsUi.data.editable) {
    const test = el('button', { type: 'button', className: 'btn', textContent: 'Test' });
    test.addEventListener('click', async () => {
      steps.textContent = '';
      steps.append(el('li', { className: 'muted', textContent: 'Testing…' }));
      try { renderSteps(steps, await api('POST', `/api/settings/${encodeURIComponent(s.id)}/test`, { values: collect(inputs) })); } catch (e) { steps.textContent = ''; steps.append(el('li', { className: 'no', textContent: e.message })); }
    });
    row.append(test);
  }
  body.append(row, steps);
}

function typeOf(s, id) { return s.types.find((t) => t.id === id); }

function renderConnectionSection(s, body) {
  const list = settingsUi.data.sections[s.id].connections || [];
  if (!s.types.length) {
    if (settingsUi.data.editable) serviceButtons(s, body);
    else body.append(el('p', { className: 'muted', textContent: 'No connections yet.' }));
    return;
  }
  const ul = el('ul', { className: 'conn-list' });
  const calendars = s.id === 'calendars' ? api('GET', '/api/calendars') : null;
  for (const c of list) {
    const t = typeOf(s, c.type);
    const li = el('li');
    const head = el('div', { className: 'cn' }, el('span', { textContent: c.name }), el('span', { className: 'badge', textContent: t ? t.label : c.type }), el('span', { className: 'grow' }));
    const steps = el('ul', { className: 'bt-steps' });
    if (settingsUi.data.editable) {
      if (t && t.testable) {
        const test = el('button', { type: 'button', className: 'btn', textContent: 'Test' });
        test.addEventListener('click', async () => {
          steps.textContent = '';
          steps.append(el('li', { className: 'muted', textContent: 'Testing…' }));
          try { renderSteps(steps, await api('POST', `/api/settings/${encodeURIComponent(s.id)}/connections/${encodeURIComponent(c.name)}/test`, {})); } catch (e) { steps.textContent = ''; steps.append(el('li', { className: 'no', textContent: e.message })); }
        });
        head.append(test);
      }
      const way = t && t.fields.find(isSignIn);
      if (way) {
        const done = (c.values[way.key] || {}).set;
        const go = el('button', { type: 'button', className: done ? 'btn' : 'btn primary', textContent: done ? 'Sign in again' : 'Sign in', title: `Opens ${t.label}'s own sign-in page in a new tab` });
        go.addEventListener('click', () => brokerSignIn(c.name, steps, go));
        head.append(go);
      }
      const edit = el('button', { type: 'button', className: 'btn', textContent: 'Edit' });
      edit.addEventListener('click', () => openConnection(s, c));
      const remove = el('button', { type: 'button', className: 'btn danger', textContent: 'Remove' });
      remove.addEventListener('click', () => removeConnection(s, c));
      head.append(edit, remove);
    }
    const summary = [];
    for (const f of (t ? t.fields : [])) {
      const v = c.values[f.key];
      if (!v || f.hidden) continue;
      if (isSignIn(f)) summary.push(v.set ? 'Signed in' : 'Not signed in yet');
      else if (f.kind === 'secret') summary.push(`${f.label}: ${v.set ? (v.env ? 'from ${' + v.env + '}' : 'set') : 'not set'}`);
      else if (['url', 'address', 'text', 'select', 'path'].includes(f.kind) && v.value != null && v.value !== '') summary.push(`${f.label}: ${v.value}`);
    }
    li.append(head);
    if (summary.length) li.append(el('div', { className: 'cd', textContent: summary.slice(0, 4).join(' · ') }));
    if (calendars) li.append(...calendarFollows(c, calendars));
    li.append(steps);
    ul.append(li);
  }
  body.append(ul);
  if (calendars && settingsUi.data.editable) body.append(calendarFiller(calendars));
  else if (calendars) calendars.catch(() => {});
  const full = s.max_connections != null && list.length >= s.max_connections;
  if (settingsUi.data.editable && !full) serviceButtons(s, body);
}

// A credential that a sign-in at the brokerage gives, and nobody types.
function isSignIn(f) {
  return f.key === 'sign_in' && f.kind === 'secret';
}

// Opens the brokerage's own sign-in page in a new tab. The page it comes back to
// (/broker-sign-in) finishes the sign-in and tells this one.
async function brokerSignIn(name, steps, button) {
  const tell = (cls, ...what) => { steps.textContent = ''; steps.append(el('li', { className: cls }, ...what)); };
  // Opened now, while the click counts, or the browser blocks it.
  const tab = window.open('', '_blank');
  if (tab) tab.opener = null;
  button.disabled = true;
  tell('muted', 'Asking the brokerage where to sign in…');
  try {
    const { open } = await api('POST', `/api/brokers/connections/${encodeURIComponent(name)}/sign-in`, {});
    if (!/^https?:\/\//.test(open)) throw new Error('the brokerage gave no page to open');
    if (tab) tab.location.replace(open);
    tell('muted', tab ? 'Finish the sign-in in the new tab. ' : 'Your browser blocked the new tab. ', el('a', { href: open, target: '_blank', rel: 'noopener noreferrer', textContent: 'Open the sign-in page' }));
  } catch (e) {
    if (tab) tab.close();
    tell('no', e.message);
  } finally { button.disabled = false; }
}

// Back from a sign-in in another tab: show the connection as it is now.
async function brokerSignedIn(told) {
  if (told.connection) say(`Signed in to ${told.connection}. Press Test to check it.`, 'ok');
  else say('The brokerage sign-in did not work: ' + told.error, 'err');
  refreshBrokers().catch(() => {});
  if (told.connection && !$('settings-view').hidden && $('conn-modal').hidden && settingsUi.section === 'brokers') await openSettings('brokers');
}
if (typeof BroadcastChannel === 'function') new BroadcastChannel('eztrading-broker-sign-in').addEventListener('message', (ev) => brokerSignedIn(ev.data || {}));

// The one-click services of a section, and the two other ways to add a connection.
function serviceButtons(s, body) {
  const group = { brokers: 'broker', database: 'database' }[s.id];
  const list = settingsUi.data.sections[s.id].connections || [];
  const known = !!group && gallery.entries.length > 0;
  if (known) {
    body.append(el('h3', { textContent: list.length ? 'Add another' : group === 'broker' ? 'Pick your broker' : 'Pick your database' }), galleryButtons(group));
    if (group === 'broker') body.append(el('p', { className: 'hint', textContent: 'Tradier and Alpaca connect with an API key and offer practice money. Robinhood has no practice mode: it opens with a sign-in in your browser and trades real money only.' }));
  }
  const row = el('div', { className: 'row other-ways' });
  if (known) row.append(el('span', { className: 'muted', textContent: 'Something else?' }));
  if (s.types.length) {
    const add = el('button', { type: 'button', className: known ? 'btn' : 'btn primary', textContent: known ? 'Fill in a form' : s.id === 'calendars' ? 'Add calendar' : 'Add connection' });
    add.addEventListener('click', () => openConnection(s, null));
    row.append(add);
  }
  const pick = el('button', { type: 'button', className: 'btn', textContent: 'Import a file…' });
  pick.addEventListener('click', () => $('set-import-file').click());
  row.append(pick);
  body.append(row);
}

function renderConnectionFields() {
  const { section: s, existing, start } = settingsUi.conn;
  const t = typeOf(s, $('cn-type').value);
  $('cn-desc').textContent = t.description || '';
  const box = $('cn-fields');
  const more = $('cn-more-fields');
  box.textContent = more.textContent = '';
  const same = existing && existing.type === t.id;
  // What a one-click service fills in.
  const filled = (f) => (start && !existing && start.type === t.id && f.key in start.values ? { value: start.values[f.key] } : undefined);
  settingsUi.conn.inputs = t.fields.filter((f) => !f.hidden).map((f) => settingsInput(f, same ? existing.values[f.key] : filled(f), { always: !same }));
  // Its form shows the few fields it needs; the rest have working defaults.
  const main = (start && start.entry.fields) || t.fields.map((f) => f.key);
  const row = (key) => settingsUi.conn.inputs.find((i) => i.key === key);
  main.map(row).filter(Boolean).forEach((i) => box.append(i.row));
  settingsUi.conn.inputs.filter((i) => !main.includes(i.key)).forEach((i) => more.append(i.row));
  $('cn-more').hidden = !more.childElementCount;
  $('cn-more').open = false;
  databaseNote();
  $('cn-test').hidden = !t.testable;
  $('cn-steps').textContent = '';
}

// A database is used from the next start on, so its form says how to start Studio with it.
function databaseNote() {
  const { section: s, inputs } = settingsUi.conn;
  $('cn-use').hidden = s.id !== 'database';
  if (s.id === 'database') $('cn-command').textContent = databaseCommand($('cn-type').value, Object.fromEntries(inputs.map((i) => [i.key, i.key === 'password' ? null : i.now()])));
}

function openConnection(s, existing, start) {
  settingsUi.conn = { section: s, existing, start, inputs: [] };
  $('cn-title').textContent = start ? `Connect ${start.entry.name}` : existing ? `Edit ${existing.name}` : `Add to ${s.title}`;
  renderGuide($('cn-guide'), start);
  $('cn-type-wrap').hidden = $('cn-desc').hidden = !!start;
  const sel = $('cn-type');
  sel.textContent = '';
  for (const t of s.types) sel.append(el('option', { value: t.id, textContent: t.label }));
  sel.value = existing ? existing.type : start ? start.type : s.types[0].id;
  $('cn-name').value = existing ? existing.name : start ? start.name : '';
  $('cn-error').hidden = true;
  renderConnectionFields();
  $('conn-modal').hidden = false;
  $('conn-modal').scrollTop = $('conn-form').scrollTop = 0;
  ((start && $('cn-fields').querySelector('input')) || $('cn-name')).focus({ preventScroll: true });
}

async function saveConnection(ev) {
  ev.preventDefault();
  const { section: s, existing, inputs } = settingsUi.conn;
  const name = $('cn-name').value.trim();
  const type = $('cn-type').value;
  const values = collect(inputs);
  $('cn-error').hidden = true;
  $('cn-save').disabled = true;
  try {
    let r;
    if (existing) {
      r = await api('PUT', `/api/settings/${encodeURIComponent(s.id)}/connections/${encodeURIComponent(existing.name)}`, { type, rename: name !== existing.name ? name : undefined, values });
    } else {
      r = await api('POST', `/api/settings/${encodeURIComponent(s.id)}/connections`, { name, type, values });
    }
    $('conn-modal').hidden = true;
    afterSave(r, `Connection ${name}`);
    await openSettings(s.id);
  } catch (e) {
    $('cn-error').textContent = e.message;
    $('cn-error').hidden = false;
  } finally { $('cn-save').disabled = false; }
}

async function testConnection() {
  const { section: s, existing, inputs } = settingsUi.conn;
  const ul = $('cn-steps');
  ul.textContent = '';
  ul.append(el('li', { className: 'muted', textContent: 'Testing…' }));
  try {
    const r = await api('POST', `/api/settings/${encodeURIComponent(s.id)}/test`, { name: existing ? existing.name : undefined, type: $('cn-type').value, values: collect(inputs) });
    renderSteps(ul, r);
  } catch (e) { ul.textContent = ''; ul.append(el('li', { className: 'no', textContent: e.message })); }
}

const SAVED_SECRETS = '@secrets';

// Secrets saved by id, for code that refers to one by name.
// Write-only: the page only ever learns the ids.
function renderSavedSecrets(body) {
  const ids = settingsUi.data.saved_secrets || [];
  body.append(el('h2', { textContent: 'Saved secrets' }),
    el('p', { className: 'hint', textContent: 'Secrets that other settings refer to by id. Kept in this workspace in an owner-only file, never shown again after saving. Type ${NAME} to read an environment variable instead.' }));
  const ul = el('ul', { className: 'conn-list' });
  for (const id of ids) {
    const li = el('li', {}, el('div', { className: 'ct' }, el('b', { textContent: id }), el('span', { className: 'badge set', textContent: 'set' })));
    if (settingsUi.data.editable) {
      const rm = el('button', { type: 'button', className: 'linkish', textContent: 'Remove' });
      rm.addEventListener('click', async () => {
        const ok = await choose({ title: `Remove the secret ${id}?`, text: 'Anything that refers to it stops working until you save it again.', options: [{ id: 'remove', label: 'Remove', cls: 'danger' }] });
        if (!ok) return;
        try { await api('DELETE', `/api/settings/saved-secrets/${encodeURIComponent(id)}`); say(`Removed ${id}.`, 'ok'); await openSettings(SAVED_SECRETS); } catch (e) { say(e.message, 'err'); }
      });
      li.firstChild.append(rm);
    }
    ul.append(li);
  }
  if (!ids.length) ul.append(el('li', { className: 'muted', textContent: 'No saved secrets yet.' }));
  body.append(ul);
  if (!settingsUi.data.editable) return;
  const name = el('input', { type: 'text', placeholder: 'id, e.g. tradier-token', spellcheck: false, maxLength: 40 });
  const value = el('input', { type: 'password', placeholder: 'secret (or ${NAME})', autocomplete: 'new-password', spellcheck: false });
  const save = el('button', { type: 'button', className: 'btn primary', textContent: 'Save secret' });
  save.addEventListener('click', async () => {
    const id = name.value.trim();
    if (!id || !value.value) { say('Give an id and a value.', 'err'); return; }
    save.disabled = true;
    try {
      await api('PUT', `/api/settings/saved-secrets/${encodeURIComponent(id)}`, { value: value.value });
      value.value = '';
      say(`Saved ${id}.`, 'ok');
      await openSettings(SAVED_SECRETS);
    } catch (e) { say(e.message, 'err'); } finally { save.disabled = false; }
  });
  body.append(el('div', { className: 'row' }, name, value, save));
}

async function removeConnection(s, c) {
  const ok = await choose({ title: `Remove ${c.name}?`, text: 'Its saved values and secrets are deleted from this workspace. Anything that uses this connection stops working until you add it again.', options: [{ id: 'remove', label: 'Remove', cls: 'danger' }] });
  if (!ok) return;
  try {
    await api('DELETE', `/api/settings/${encodeURIComponent(s.id)}/connections/${encodeURIComponent(c.name)}`);
    say(`Removed ${c.name}.`, 'ok');
    await openSettings(s.id);
  } catch (e) { say(e.message, 'err'); }
}

// ---- AI connections (Settings) ------------------------------------------------------------
// AI providers (JSON mappings that say how to call one kind of API) and the connections that
// use them, kept in the config store like every other connection. Nothing is built in. Keys
// are write-only and are only ever sent to the host they were entered for.

const AI_SECTION = '@ai';
const DATA_SECTION = '@data';
const NOTIFY_SECTION = '@notify';
const PAGE_SECTIONS = [AI_SECTION, DATA_SECTION, NOTIFY_SECTION, SAVED_SECRETS];
const aiUi = { schema: null, providers: [], errors: [], connections: [], apps: null, storage: '', loadError: '', edit: null, provEdit: null };

function hostOf(url) {
  try { return new URL(url).host.toLowerCase(); } catch { return ''; }
}

async function loadAi() {
  const [schema, prov, conns, apps] = await Promise.all([
    api('GET', '/api/inference/schema'),
    api('GET', '/api/inference/providers'),
    api('GET', '/api/inference/connections'),
    api('GET', '/api/connect/apps'),
  ]);
  aiUi.apps = apps;
  aiUi.schema = schema;
  aiUi.providers = prov.providers || [];
  aiUi.errors = prov.errors || [];
  aiUi.connections = conns.connections || [];
  aiUi.storage = conns.storage || '';
  aiUi.loadError = '';
}

function aiProvider(name) { return aiUi.providers.find((p) => p.name === name); }

function aiKeyText(v) {
  if (v.key_source === 'saved') return 'key saved for ' + (v.host || 'its server');
  if (v.key_source === 'environment') return 'key from ${' + v.key_env + '} on the server';
  return 'no key';
}

function aiResult(ul, r) {
  ul.textContent = '';
  const li = el('li');
  if (r.ok) {
    li.append(el('b', { className: 'ok', textContent: '✓' }), el('span', { textContent: `answered in ${(r.ms / 1000).toFixed(1)} s (${r.input_tokens} tokens in, ${r.output_tokens} out)` }));
    li.append(el('div', { className: 'ai-answer', textContent: r.text }));
  } else {
    li.append(el('b', { className: 'no', textContent: '✖' }), el('span', { textContent: r.error }));
  }
  ul.append(li);
}

// Which folded parts of the AI page are open; kept while the page is drawn again.
const aiOpen = { apps: false, assistant: false, providers: false };

/** How to let an AI app write and test strategies here, and the apps that may. */
function renderAiApps(page) {
  const { address, sign_in: signIn, apps } = aiUi.apps;
  const own = ['localhost', '127.0.0.1', '[::1]'].includes(new URL(address).hostname);
  const body = el('details', { className: 'more', id: 'ai-apps', open: aiOpen.apps }, el('summary', { textContent: 'Use EZTrading from Claude, ChatGPT, Muse and other AI apps' + (apps.length ? ` (${apps.length} connected)` : '') }));
  body.addEventListener('toggle', (ev) => { aiOpen.apps = ev.target.open; });
  page.append(body);
  body.append(el('p', { className: 'hint', textContent: 'Ask the AI app you already use to write a strategy, test it and run it as a practice bot here. It uses your subscription there, not a key. It cannot trade real money or see your keys.' }));

  const box = el('input', { type: 'text', id: 'ai-app-address', readOnly: true, value: address });
  box.setAttribute('aria-label', 'Address to give the app');
  box.addEventListener('focus', () => box.select());
  const copy = el('button', { type: 'button', className: 'btn', textContent: 'Copy' });
  copy.addEventListener('click', async () => {
    try { await navigator.clipboard.writeText(address); copy.textContent = 'Copied'; } catch { box.select(); copy.textContent = 'Press Ctrl+C or ⌘C'; }
    setTimeout(() => { copy.textContent = 'Copy'; }, 2000);
  });
  const guide = el('div', { className: 'guide' });
  guide.append(el('div', { className: 'ai-app-address' }, box, copy));
  const site = (href, text) => el('a', { href, target: '_blank', rel: 'noopener noreferrer', textContent: text });
  // The same logo as the service's button, so that taking one away takes it away everywhere.
  const logoOf = (id) => (gallery.entries.find((e) => e.id === id) || {}).logo;
  const app = (name, logo, ...how) => el('li', {}, serviceMark(name, logo), el('div', {}, el('b', { textContent: name + ': ' }), ...how));
  if (own) {
    guide.append(el('p', { className: 'hint', textContent: 'This Studio is on your own computer, so only apps on this computer reach it. Claude, ChatGPT, Muse and other apps on the web need a Studio with a public https address.' }));
  } else {
    guide.append(el('ul', { className: 'ai-app-list' },
      app('Claude', logoOf('claude'), 'open ', site('https://claude.ai/customize/connectors', 'Connectors'), ', choose Add, then Add custom connector, and paste the address.'),
      app('ChatGPT', logoOf('openai'), 'open ', site('https://chatgpt.com/plugins', 'Plugins'), ', choose +, then Add custom MCP server, paste the address and pick OAuth.'),
      app('Muse', logoOf('muse'), 'open Settings, then Connectors, add a custom connector and paste the address.'),
      app('Gemini', logoOf('gemini'), 'open ', site('https://gemini.google.com/apps', 'Connected apps'), ', find Custom apps, choose Add a custom app and paste the address.'),
      app('Grok', logoOf('grok'), 'open ', site('https://grok.com/connectors', 'Connectors'), ', choose New Connector, then Custom, and paste the address.'),
      app('Mistral', logoOf('mistral'), 'open Connectors, choose Add Connector, then Custom MCP Connector, name it eztrading and paste the address.'),
      app('Perplexity', null, 'open Plugins, choose Add custom, then Add MCP connector, then Remote, and paste the address.')),
      el('p', { textContent: 'It then opens this site: sign in and allow it.' }));
  }
  const command = (text) => el('code', { className: 'ai-app-command', textContent: text });
  guide.append(el('details', { className: 'more' }, el('summary', { textContent: 'Apps on your computer: Claude Code, Codex, Gemini CLI, Cursor, VS Code' }),
    el('ul', { className: 'ai-app-list' },
      app('Claude Code', logoOf('claude'), 'run this command', command(`claude mcp add --transport http eztrading ${address}`)),
      app('Codex', logoOf('openai'), 'run this command', command(`codex mcp add eztrading --url ${address}`)),
      app('Gemini CLI', logoOf('gemini'), 'run this command', command(`gemini mcp add --transport http eztrading ${address}`)),
      app('Cursor', 'cursor.svg', 'put this in ~/.cursor/mcp.json', command(JSON.stringify({ mcpServers: { eztrading: { url: address } } }))),
      app('VS Code', null, 'run the command MCP: Add Server, choose HTTP and paste the address.'))));
  guide.append(ownersNote());
  if (!signIn) guide.append(el('p', { className: 'hint', textContent: 'This Studio runs without sign-in, so any program on this computer can use this address.' }));
  body.append(guide);

  if (!apps.length) return;
  const ul = el('ul', { className: 'conn-list' });
  for (const a of apps) {
    const remove = el('button', { type: 'button', className: 'btn danger', textContent: 'Disconnect' });
    remove.addEventListener('click', async () => {
      const ok = await choose({ title: `Disconnect ${a.name}?`, text: 'It can no longer use your Studio. Bots it started keep running.', options: [{ id: 'yes', label: 'Disconnect', cls: 'danger' }] });
      if (!ok) return;
      try { await api('DELETE', `/api/connect/apps/${encodeURIComponent(a.id)}`); say(`Disconnected ${a.name}.`, 'ok'); await openSettings(AI_SECTION); } catch (e) { say(e.message, 'err'); }
    });
    const when = (secs) => new Date(secs * 1000).toLocaleString();
    ul.append(el('li', {},
      el('div', { className: 'cn' }, el('span', { textContent: a.name }), el('span', { className: 'badge', textContent: a.site }), el('span', { className: 'grow' }), remove),
      el('div', { className: 'cd', textContent: [a.bots ? 'Strategies and practice bots' : 'Strategies only', `connected ${when(a.created)}`, a.last_used ? `last used ${when(a.last_used)}` : 'not used yet'].join(' · ') })));
  }
  body.append(ul);
}

function renderAi(body) {
  const editable = settingsUi.data.editable;
  body.append(el('h2', { textContent: 'AI' }),
    el('p', { className: 'hint', textContent: 'Connect an AI service with your own key. The strategy assistant uses it, and strategies can ask it questions while they run.' }));
  if (aiUi.loadError) { body.append(el('div', { className: 'error-box', textContent: 'Cannot load the AI connections: ' + aiUi.loadError })); return; }

  // Connections
  const known = editable && gallery.entries.length > 0;
  const ul = el('ul', { className: 'conn-list' });
  if (aiUi.connections.length) body.append(el('h3', { textContent: 'Connections' }));
  else if (!known) ul.append(el('li', { className: 'muted', textContent: 'No AI connection yet.' }));
  for (const v of aiUi.connections) {
    const c = v.config;
    const li = el('li');
    const head = el('div', { className: 'cn' }, el('span', { textContent: c.name }), el('span', { className: 'badge', textContent: c.provider }));
    if (c.default || aiUi.connections.length === 1) head.append(el('span', { className: 'badge set', textContent: 'default' }));
    head.append(el('span', { className: v.ready ? 'badge set' : 'badge warn', textContent: v.ready ? 'ready' : 'not ready' }), el('span', { className: 'grow' }));
    const steps = el('ul', { className: 'bt-steps' });
    if (editable) {
      const test = el('button', { type: 'button', className: 'btn', textContent: 'Test', title: 'Ask one short question (counts toward its limits, and may cost a little)' });
      test.addEventListener('click', async () => {
        steps.textContent = '';
        steps.append(el('li', { className: 'muted', textContent: 'Asking…' }));
        test.disabled = true;
        try { aiResult(steps, await api('POST', `/api/inference/connections/${encodeURIComponent(c.name)}/test`, {})); } catch (e) { aiResult(steps, { ok: false, error: e.message }); } finally { test.disabled = false; }
      });
      const edit = el('button', { type: 'button', className: 'btn', textContent: 'Edit' });
      edit.addEventListener('click', () => openAiConnection(v));
      const remove = el('button', { type: 'button', className: 'btn danger', textContent: 'Remove' });
      remove.addEventListener('click', () => removeAiConnection(c.name));
      head.append(test, edit, remove);
    }
    const u = v.usage || {};
    const parts = [`Model: ${c.model}`, `Server: ${v.host || '?'}`, aiKeyText(v)];
    if (u.calls_today) parts.push(`today: ${u.calls_today} call${u.calls_today === 1 ? '' : 's'}` + (c.input_cost_per_mtok != null && c.output_cost_per_mtok != null ? `, about ${fmtNum(u.cost_today, 4)} spent` : ''));
    if (c.max_cost_per_day != null) parts.push(`at most ${fmtNum(c.max_cost_per_day)} a day`);
    li.append(head, el('div', { className: 'cd', textContent: parts.join(' · ') }));
    if (v.problem) li.append(el('div', { className: 'cd', textContent: 'Problem: ' + v.problem }));
    if (u.last_error) li.append(el('div', { className: 'cd', textContent: 'Last error: ' + u.last_error }));
    li.append(steps);
    ul.append(li);
  }
  body.append(ul);
  if (editable) {
    if (known) body.append(el('h3', { textContent: aiUi.connections.length ? 'Add another' : 'Pick a service' }), galleryButtons('ai'));
    const row = el('div', { className: 'row other-ways' });
    if (known) row.append(el('span', { className: 'muted', textContent: 'Something else?' }));
    if (aiUi.providers.length) {
      const add = el('button', { type: 'button', className: known ? 'btn' : 'btn primary', textContent: known ? 'Fill in a form' : 'Add connection' });
      add.addEventListener('click', () => openAiConnection(null));
      row.append(add);
    }
    const imp = el('button', { type: 'button', className: 'btn', textContent: 'Import a file…' });
    imp.addEventListener('click', () => $('set-import-file').click());
    row.append(imp);
    body.append(row);
  }
  if (aiUi.apps) renderAiApps(body);
  // The strategy assistant: which connection it uses and how it works.
  const assistant = settingsSection('assistant');
  if (assistant && aiUi.connections.length) {
    const page = body;
    body = el('details', { className: 'more', open: aiOpen.assistant }, el('summary', { textContent: 'Strategy assistant' }));
    body.addEventListener('toggle', (ev) => { aiOpen.assistant = ev.target.open; });
    page.append(body);
    if (assistant.description) body.append(el('p', { className: 'hint', textContent: assistant.description }));
    const names = aiUi.connections.map((v) => v.config.name);
    renderSingleSection(assistant, body, {
      reopen: AI_SECTION,
      // The connection is picked from the list, so a typo can't leave the assistant without one.
      field: (f, view) => {
        if (f.key !== 'connection') return f;
        const current = view && view.value ? String(view.value) : '';
        const options = ['', ...names];
        if (current && !names.includes(current)) options.push(current);
        return { ...f, kind: 'select', options, emptyLabel: '(the default connection)' };
      },
    });
    body = page;
  }

  // Providers: how to call each service. Few people need to look here.
  const advanced = el('details', { className: 'more', open: aiOpen.providers }, el('summary', { textContent: `Advanced: providers (${aiUi.providers.length})` }),
    el('p', { className: 'hint', textContent: 'A provider is a JSON file that says how to call one kind of AI service. A connection adds your key, a model and limits to it. Keys are encrypted, never shown again, and sent only to the address they were entered for.' + (aiUi.storage ? ` Kept in ${aiUi.storage}.` : '') }));
  advanced.addEventListener('toggle', (ev) => { aiOpen.providers = ev.target.open; });
  body.append(advanced);
  body = advanced;
  const pl = el('ul', { className: 'conn-list' });
  if (!aiUi.providers.length) pl.append(el('li', { className: 'muted', textContent: 'No providers yet. Import a file such as examples/inference-providers/openai-chat.json from the project folder, or add one here.' }));
  for (const p of aiUi.providers) {
    const users = aiUi.connections.filter((v) => v.config.provider === p.name).map((v) => v.config.name);
    const li = el('li');
    const head = el('div', { className: 'cn' }, el('span', { textContent: p.name }), el('span', { className: 'grow' }));
    if (editable) {
      const edit = el('button', { type: 'button', className: 'btn', textContent: 'Edit' });
      edit.addEventListener('click', () => openAiProvider(p.name, false));
      const copy = el('button', { type: 'button', className: 'btn', textContent: 'Copy', title: 'A new provider for another server that speaks the same API' });
      copy.addEventListener('click', () => openAiProvider(p.name, true));
      const remove = el('button', { type: 'button', className: 'btn danger', textContent: 'Remove', disabled: users.length > 0, title: users.length ? 'Used by ' + users.join(', ') : '' });
      remove.addEventListener('click', () => removeAiProvider(p.name));
      head.append(edit, copy, remove);
    }
    const key = p.key_env ? 'key from ${' + p.key_env + '} or entered on each connection' : 'key entered on each connection';
    const parts = [p.base_url, key + (p.key_required ? ' (required)' : ' (optional)'), users.length ? 'used by ' + users.join(', ') : 'not used yet'];
    li.append(head);
    if (p.description) li.append(el('div', { className: 'cd', textContent: p.description }));
    li.append(el('div', { className: 'cd', textContent: parts.join(' · ') }));
    pl.append(li);
  }
  body.append(pl);
  for (const e of aiUi.errors) body.append(el('div', { className: 'warn-box', textContent: 'A stored provider is not valid: ' + e }));
  if (editable) {
    const add = el('button', { type: 'button', className: 'btn primary', textContent: 'Add provider' });
    add.addEventListener('click', () => openAiProvider(aiUi.providers.length ? aiUi.providers[0].name : '', true));
    body.append(el('div', { className: 'row' }, add));
  }
}

// -- connection form --

function aiFormConnection() {
  const conn = { name: $('aic-name').value.trim(), provider: $('aic-provider').value };
  for (const i of aiUi.edit.inputs) {
    const v = i.read();
    if (v !== undefined && v !== null) conn[i.key] = v;
  }
  // The provider's own fields, kept under params (an empty value means "not set").
  const params = {};
  for (const i of aiUi.edit.params || []) {
    const v = i.read();
    if (v !== undefined && v !== null && v !== '') params[i.key] = v;
  }
  if (Object.keys(params).length) conn.params = params;
  return conn;
}

function aiKeyHelp() {
  const { existing } = aiUi.edit;
  const p = aiProvider($('aic-provider').value);
  const help = $('aic-key-help');
  help.className = 'fh';
  if (!p) { help.textContent = ''; return; }
  const baseInput = aiUi.edit.inputs.find((i) => i.key === 'base_url');
  const base = (baseInput && baseInput.read()) || p.base_url;
  const host = hostOf(base);
  const typed = $('aic-key').value.trim() !== '';
  const saved = existing && existing.key_source === 'saved' && !$('aic-clear').checked;
  if (typed) {
    help.textContent = host ? `This key will be sent only to ${host}.` : 'Enter a valid server address first.';
    help.className = 'fh ok';
  } else if (saved && existing.host === host) {
    help.textContent = `A key is saved for ${host}. Leave this empty to keep it.`;
  } else if (saved) {
    help.textContent = `The address changed, so the key saved for ${existing.host} will be removed rather than sent to ${host || 'the new address'}. Enter the key for ${host || 'the new address'}.`;
  } else if (p.key_env && host === hostOf(p.base_url)) {
    help.textContent = `Leave empty to use the server's environment variable ${p.key_env}, if it is set. A key entered here will be sent only to ${host}.`;
  } else {
    help.textContent = (p.key_required ? 'This provider needs a key. ' : 'Optional. ') + (host ? `It will be sent only to ${host}.` : '');
  }
}

function renderAiConnectionFields() {
  const { existing, start } = aiUi.edit;
  const c = existing ? existing.config : start ? start.values : {};
  const p = aiProvider($('aic-provider').value);
  $('aic-provider-desc').textContent = p ? `${p.description ? p.description + '. ' : ''}Server: ${p.base_url}` : '';
  // Fields the provider's mapping declares (its "fields"); they change with the provider.
  const pname = p ? p.name : '';
  if (aiUi.edit.paramsFor !== pname) {
    const pbox = $('aic-params');
    pbox.textContent = '';
    const given = (existing ? existing.config.provider === pname : start && start.type === pname) ? (c.params || {}) : {};
    aiUi.edit.params = ((p && p.fields) || []).map((f) => settingsInput(f, f.key in given ? { value: given[f.key] } : undefined, { always: true }));
    aiUi.edit.params.forEach((i) => pbox.append(i.row));
    aiUi.edit.paramsFor = pname;
  }
  if (aiUi.edit.inputs.length) return; // the fields don't depend on the provider; keep what was typed
  $('aic-main').textContent = $('aic-fields').textContent = '';
  aiUi.edit.inputs = (aiUi.schema.common || []).map((f) => settingsInput(f, existing || start ? { value: c[f.key] } : undefined, { always: true }));
  // The model is what everyone sets; the rest has working defaults.
  aiUi.edit.inputs.forEach((i) => $(i.key === 'model' ? 'aic-main' : 'aic-fields').append(i.row));
  $('aic-more').open = false;
  const base = aiUi.edit.inputs.find((i) => i.key === 'base_url');
  if (base) base.row.addEventListener('input', aiKeyHelp);
}

function openAiConnection(existing, provider, start) {
  aiUi.edit = { existing, start, inputs: [], params: [], paramsFor: null };
  $('aic-title').textContent = start ? `Connect ${start.entry.name}` : existing ? `Edit ${existing.config.name}` : 'Add an AI connection';
  renderGuide($('aic-guide'), start);
  // A one-click service needs only the key; its name and provider are filled in.
  $('aic-who').hidden = $('aic-provider-desc').hidden = !!start;
  const sel = $('aic-provider');
  sel.textContent = '';
  for (const p of aiUi.providers) sel.append(el('option', { value: p.name, textContent: p.name }));
  if (existing && !aiProvider(existing.config.provider)) sel.append(el('option', { value: existing.config.provider, textContent: existing.config.provider + ' (missing)' }));
  sel.value = existing ? existing.config.provider : (provider || (aiUi.providers[0] && aiUi.providers[0].name) || '');
  $('aic-name').value = existing ? existing.config.name : start ? start.name : '';
  $('aic-name').readOnly = !!existing;
  $('aic-key').value = '';
  $('aic-key').placeholder = existing && existing.key_source === 'saved' ? 'saved: leave empty to keep' : 'not set';
  $('aic-clear').checked = false;
  $('aic-clear-wrap').hidden = !(existing && existing.key_source === 'saved');
  $('aic-steps').textContent = '';
  $('aic-error').hidden = true;
  renderAiConnectionFields();
  aiKeyHelp();
  const p = aiProvider(sel.value);
  $('aic-key-row').hidden = !!start && !!p && !p.key_required;
  $('ai-conn-modal').hidden = false;
  $('ai-conn-form').scrollTop = 0;
  (existing || start ? $('aic-key') : $('aic-name')).focus({ preventScroll: true });
}

async function saveAiConnection(ev) {
  ev.preventDefault();
  const { existing } = aiUi.edit;
  const conn = aiFormConnection();
  const key = $('aic-key').value.trim();
  const clear = $('aic-clear').checked;
  $('aic-error').hidden = true;
  $('aic-save').disabled = true;
  try {
    const r = await api('PUT', `/api/inference/connections/${encodeURIComponent(conn.name)}`, { ...conn, api_key: key || undefined, clear_key: clear || undefined });
    $('aic-key').value = '';
    $('ai-conn-modal').hidden = true;
    const v = r.connection || {};
    const dropped = existing && existing.key_source === 'saved' && !key && !clear && v.key_source !== 'saved';
    say(dropped ? `Saved ${conn.name}. Enter its key again: it now talks to ${v.host}, so the key saved for ${existing.host} was removed.` : `Saved ${conn.name}.` + (v.ready ? ' Press Test to check it.' : (v.problem ? ' It is not ready: ' + v.problem + '.' : '')), dropped ? 'err' : 'ok');
    await openSettings(AI_SECTION);
  } catch (e) {
    $('aic-error').textContent = e.message;
    $('aic-error').hidden = false;
  } finally { $('aic-save').disabled = false; }
}

async function testAiConnection() {
  const ul = $('aic-steps');
  ul.textContent = '';
  ul.append(el('li', { className: 'muted', textContent: 'Asking…' }));
  $('aic-test').disabled = true;
  try {
    const key = $('aic-key').value.trim();
    aiResult(ul, await api('POST', '/api/inference/test', { ...aiFormConnection(), api_key: key || undefined }));
  } catch (e) { aiResult(ul, { ok: false, error: e.message }); } finally { $('aic-test').disabled = false; }
}

async function removeAiConnection(name) {
  const ok = await choose({ title: `Remove the AI connection ${name}?`, text: 'Its saved key is deleted too. Strategies and the assistant that use it fall back or stop working until you add it again.', options: [{ id: 'remove', label: 'Remove', cls: 'danger' }] });
  if (!ok) return;
  try {
    await api('DELETE', `/api/inference/connections/${encodeURIComponent(name)}`);
    say(`Removed ${name}.`, 'ok');
    await openSettings(AI_SECTION);
  } catch (e) { say(e.message, 'err'); }
}

// -- provider form --

/** A blank mapping to fill in: every field a mapping needs, nothing filled in for any provider. */
const BLANK_MAPPING = { name: '', description: '', base_url: '', path: '', key: { required: true }, headers: {}, body: { model: '{{model}}', prompt: '{{prompt}}' }, response: { text: '' } };

function aiFillProvider(m, copy) {
  $('aip-name').value = copy ? '' : (m.name || '');
  $('aip-base').value = m.base_url || '';
  $('aip-path').value = m.path || '';
  $('aip-desc').value = m.description || '';
  $('aip-required').checked = !!(m.key && m.key.required);
  const env = (m.key && m.key.env) || '';
  $('aip-env').value = copy ? '' : env;
  const note = [];
  if (copy && env) note.push(`The copy does not use ${env}: a key from the server's environment stays with ${m.name}'s address. Enter the key on the connection instead.`);
  if (copy) note.push('Give it a name and the other server\'s address (and path, if it differs).');
  else note.push('If you change the address, connections that use this provider keep their keys for the old address only: enter their keys again.');
  $('aip-note').textContent = note.join(' ');
  $('aip-json').value = JSON.stringify({ ...m, name: copy ? '' : m.name }, null, 2);
}

async function aiProviderFrom() {
  const from = $('aip-from').value;
  $('aip-error').hidden = true;
  if (!from) { aiFillProvider(BLANK_MAPPING, true); $('aip-note').textContent = 'Fill in the whole mapping below. docs/inference.md describes each field, and examples/inference-providers/ has examples.'; $('aip-advanced').open = true; return; }
  try {
    const r = await api('GET', `/api/inference/providers/${encodeURIComponent(from)}`);
    aiFillProvider(r.mapping, true);
  } catch (e) { $('aip-error').textContent = e.message; $('aip-error').hidden = false; }
}

async function openAiProvider(name, copy) {
  aiUi.provEdit = { name: copy ? null : name };
  $('aip-title').textContent = copy ? 'Add an AI provider' : `Edit ${name}`;
  $('aip-from-row').hidden = !copy;
  const sel = $('aip-from');
  sel.textContent = '';
  for (const p of aiUi.providers) sel.append(el('option', { value: p.name, textContent: 'A copy of ' + p.name }));
  sel.append(el('option', { value: '', textContent: 'Blank (write the mapping)' }));
  sel.value = copy ? (name || '') : '';
  $('aip-name').readOnly = !copy;
  $('aip-error').hidden = true;
  $('aip-advanced').open = false;
  if (copy) await aiProviderFrom();
  else {
    try {
      const r = await api('GET', `/api/inference/providers/${encodeURIComponent(name)}`);
      aiFillProvider(r.mapping, false);
    } catch (e) { say(e.message, 'err'); return; }
  }
  $('ai-prov-modal').hidden = false;
  $('aip-name').focus();
}

async function saveAiProvider(ev) {
  ev.preventDefault();
  $('aip-error').hidden = true;
  let m;
  try { m = JSON.parse($('aip-json').value); } catch (e) { $('aip-error').textContent = 'The mapping JSON is not valid: ' + e.message; $('aip-error').hidden = false; $('aip-advanced').open = true; return; }
  if (!m || typeof m !== 'object' || Array.isArray(m)) { $('aip-error').textContent = 'The mapping JSON must be an object.'; $('aip-error').hidden = false; return; }
  const name = $('aip-name').value.trim();
  m.name = name;
  m.base_url = $('aip-base').value.trim();
  m.path = $('aip-path').value.trim();
  const desc = $('aip-desc').value.trim();
  if (desc) m.description = desc; else delete m.description;
  const env = $('aip-env').value.trim();
  m.key = { required: $('aip-required').checked };
  if (env) m.key.env = env;
  const isNew = !aiUi.provEdit.name;
  if (isNew && aiProvider(name)) { $('aip-error').textContent = `There is already a provider named ${name}. Pick another name, or edit that one.`; $('aip-error').hidden = false; return; }
  $('aip-save').disabled = true;
  try {
    await api('PUT', `/api/inference/providers/${encodeURIComponent(name)}`, m);
    $('ai-prov-modal').hidden = true;
    say(`Saved the provider ${name}.`, 'ok');
    await openSettings(AI_SECTION);
    // A new provider is only useful with a connection: open one for it.
    if (isNew && !aiUi.connections.some((v) => v.config.provider === name) && aiProvider(name)) openAiConnection(null, name);
  } catch (e) {
    $('aip-error').textContent = e.message;
    $('aip-error').hidden = false;
  } finally { $('aip-save').disabled = false; }
}

async function removeAiProvider(name) {
  const ok = await choose({ title: `Remove the AI provider ${name}?`, text: 'Its mapping is deleted. You can add it again by importing its file.', options: [{ id: 'remove', label: 'Remove', cls: 'danger' }] });
  if (!ok) return;
  try {
    await api('DELETE', `/api/inference/providers/${encodeURIComponent(name)}`);
    say(`Removed ${name}.`, 'ok');
    await openSettings(AI_SECTION);
  } catch (e) { say(e.message, 'err'); }
}

// ---- server cluster (srvman) ------------------------------------------------------------
const cluster = { configured: false, data: null, timer: 0, task: null, logBot: null, perf: [], perfOpen: null };

/**
 * Redraws without a blink: the new rows are built off the page, and only those that differ
 * replace the ones shown. What did not change keeps its scroll, selection and focus.
 */
function patch(parent, next) {
  const shown = parent.children;
  next.forEach((n, i) => {
    if (!shown[i]) parent.append(n);
    else if (!shown[i].isEqualNode(n)) shown[i].replaceWith(n);
  });
  while (shown.length > next.length) shown[shown.length - 1].remove();
}

function clusterLoop(immediate) {
  clearTimeout(cluster.timer);
  const run = async () => {
    if (live.view !== 'cluster') return;
    if (!document.hidden) { try { await refreshCluster(); } catch (e) { $('cluster-offline').hidden = false; $('cluster-offline').textContent = e.message; } }
    cluster.timer = setTimeout(run, 3000);
  };
  cluster.timer = setTimeout(run, immediate ? 0 : 3000);
}

async function initCluster() {
  try {
    const d = await api('GET', '/api/cluster');
    cluster.configured = !!d.configured;
  } catch { cluster.configured = false; }
  $('view-cluster').hidden = !cluster.configured;
  $('btn-cluster-deploy').hidden = !cluster.configured;
}

async function refreshCluster() {
  const d = await api('GET', '/api/cluster');
  cluster.data = d;
  const off = $('cluster-offline');
  off.hidden = d.connected !== false && !(d.problems && d.problems.length);
  off.textContent = d.connected === false ? clusterDown(d) : (d.problems || []).join('\n');
  $('cluster-addr').textContent = d.addr || '';
  // The servers are the admin's business; everyone else sees their own bots.
  const admin = d.admin !== false;
  $('cluster-servers-h').hidden = !admin;
  $('cluster-servers').hidden = !admin;
  $('cluster-bots-h').textContent = admin ? 'Running bots (everyone)' : 'Your bots';
  patch($('cluster-servers'), (d.servers || []).map((s) => {
    const down = /down$/.test(s);
    return el('li', { className: down ? 'down' : 'up', textContent: (down ? '✖ ' : '● ') + s });
  }));
  const bots = [];
  const users = new Map((d.users || []).map((u) => [u.id, `${u.name} ${u.lastname || ''}`.trim()]));
  let runs = [];
  try { runs = (await api('GET', '/api/cluster/performance')).runs || []; } catch (_) { /* the bots still show */ }
  cluster.perf = runs;
  const running = new Map(runs.filter((r) => r.ended == null).map((r) => [r.run, r]));
  renderPerfHistory(runs, users, admin);
  for (const b of d.bots || []) {
    const tr = el('tr');
    const stop = el('button', { className: 'btn danger', textContent: 'Stop' });
    stop.addEventListener('click', async () => {
      const ok = await choose({ title: `Stop bot ${b.id}?`, text: 'The bot stops and is removed from the database.', options: [{ id: 'yes', label: 'Stop it', cls: 'danger' }] });
      if (!ok) return;
      try { await api('POST', `/api/cluster/bots/${b.id}/stop`, {}); say(`Stopped bot ${b.id}`, 'ok'); } catch (e) { say(e.message, 'err'); }
      refreshCluster().catch(() => {});
    });
    // The bot's AI kill switch: stopped AI calls use their fallbacks; the bot keeps trading.
    const ai = el('button', { className: b.ai_stopped ? 'btn' : 'btn danger', textContent: b.ai_stopped ? 'Allow AI' : 'Stop AI' });
    ai.title = b.ai_stopped ? "Let this bot's AI calls through again" : "Stop this bot's AI calls: every call uses its fallback, and the bot keeps running";
    ai.addEventListener('click', async () => {
      const stopped = !b.ai_stopped;
      if (stopped) {
        const ok = await choose({ title: `Stop AI calls for bot ${b.id}?`, text: 'The bot keeps running, and every AI call it makes uses its fallback until you allow AI again. This holds after a restart.', options: [{ id: 'yes', label: 'Stop AI', cls: 'danger' }] });
        if (!ok) return;
      }
      try {
        await api('POST', `/api/cluster/bots/${b.id}/ai`, { stopped });
        say(stopped ? `Stopped AI calls for bot ${b.id}` : `AI calls are allowed again for bot ${b.id}`, 'ok');
      } catch (e) { say(e.message, 'err'); }
      refreshCluster().catch(() => {});
    });
    const log = el('button', { className: 'btn', textContent: 'Log', title: 'What this bot printed lately' });
    log.addEventListener('click', () => { cluster.logBot = b.id; $('cluster-log').textContent = 'Loading…'; refreshBotLog().catch(() => {}); });
    // Only the admin can allow AI calls: they use the admin's AI account.
    ai.hidden = !admin && b.ai_stopped;
    const act = el('td'); act.append(log, ' ', ai, ' ', stop);
    tr.append(el('td', { textContent: String(b.id) }), el('td', { textContent: b.plugin_name }), el('td', { textContent: b.machine.replace(/^.*::/, '') }), el('td', { textContent: users.get(b.user_id) || String(b.user_id) }), el('td', { textContent: b.server == null ? '–' : String(b.server) }), el('td', { textContent: barLabel(b.bar_seconds) }), el('td', { className: b.ai_stopped ? 'muted' : '', textContent: b.ai_stopped ? 'stopped' : 'on' }), ...perfCells(running.get(b.id)), act);
    bots.push(tr);
  }
  if (!(d.bots || []).length) { const tr = el('tr'); tr.append(el('td', { colSpan: 10, className: 'muted', textContent: 'No bots are running.' })); bots.push(tr); }
  patch(document.querySelector('#cluster-bots tbody'), bots);
  const plugins = [];
  for (const p of d.plugins || []) {
    const tr = el('tr');
    tr.append(el('td', { textContent: String(p.id) }), el('td', { textContent: p.name }), el('td', { textContent: p.owner }), el('td', { textContent: p.machines.map((m) => m.name).join(', ') }), el('td', { textContent: p.version }));
    plugins.push(tr);
  }
  if (!(d.plugins || []).length) { const tr = el('tr'); tr.append(el('td', { colSpan: 5, className: 'muted', textContent: 'No plugins yet.' })); plugins.push(tr); }
  patch(document.querySelector('#cluster-plugins tbody'), plugins);
  const tasks = await api('GET', '/api/cluster/tasks');
  const tl = [];
  for (const t of tasks.tasks) {
    const li = el('li');
    li.append(el('div', { className: 'bn', textContent: t.name + (t.done ? (t.error ? ' — failed' : ' — done') : ' — running…') }));
    for (const s of t.steps) li.append(el('div', { className: 'bd step-' + s.status, textContent: `${s.status === 'ok' ? '✓' : s.status === 'failed' ? '✖' : '…'} ${s.label}${s.detail ? ': ' + s.detail : ''}` }));
    tl.push(li);
  }
  if (!tasks.tasks.length) tl.push(el('li', { className: 'muted', textContent: 'Nothing deployed from here yet.' }));
  patch($('cluster-tasks'), tl);
  if (cluster.logBot !== null) {
    if (d.connected !== false && !(d.bots || []).some((b) => b.id === cluster.logBot)) cluster.logBot = null;
    await refreshBotLog();
  }
  const n = (d.bots || []).length;
  $('cluster-pill').hidden = !n;
  $('cluster-pill').textContent = String(n);
  $('cluster-pill').className = 'pill run';
}

const money = (x) => (x == null || !isFinite(x) ? '–' : x.toLocaleString(undefined, { maximumFractionDigits: 2, minimumFractionDigits: 2 }));
const pct = (x) => (x == null || !isFinite(x) ? '–' : `${x >= 0 ? '+' : ''}${x.toFixed(2)}%`);
const when = (t) => (t ? new Date(t * 1000).toLocaleString() : '–');

/** The "Value" and "Return" cells of a bot (what its account is worth now, and against its start). */
function perfCells(r) {
  if (!r) return [el('td', { className: 'muted', textContent: '–' }), el('td', { className: 'muted', textContent: '–' })];
  const up = r.stats.return_pct >= 0;
  return [el('td', { textContent: money(r.stats.equity) }), el('td', { className: up ? 'gain' : 'loss', textContent: pct(r.stats.return_pct) })];
}

/** Every recorded run, running or finished: the history that is kept. */
function renderPerfHistory(runs, users, admin) {
  $('perf-user-h').hidden = !admin;
  const body = [];
  for (const r of runs) {
    const tr = el('tr');
    const up = r.stats.return_pct >= 0;
    const open = el('button', { className: 'btn', textContent: 'Details' });
    open.addEventListener('click', () => { cluster.perfOpen = { run: r.run, started: r.started }; refreshPerfDetail().catch((e) => say(e.message, 'err')); });
    const user = el('td', { textContent: users.get(r.user_id) || String(r.user_id) });
    user.hidden = !admin;
    const spark = el('td'); spark.append(sparkline(r.spark, up));
    const ended = r.ended ? `${when(r.ended)}${r.end_reason === 'restarted' ? ' (restart)' : ''}` : 'running';
    const act = el('td'); act.append(open);
    tr.append(el('td', { textContent: String(r.run) }), el('td', { textContent: `${r.plugin} / ${r.machine.replace(/^.*::/, '')}` }), user, el('td', { textContent: when(r.started) }), el('td', { className: r.ended ? '' : 'up', textContent: ended }), el('td', { textContent: money(r.stats.equity) }), el('td', { className: up ? 'gain' : 'loss', textContent: pct(r.stats.return_pct) }), el('td', { textContent: r.stats.max_drawdown_pct.toFixed(1) + '%' }), el('td', { textContent: String(r.stats.trades) }), el('td', { textContent: r.stats.win_rate == null ? '–' : r.stats.win_rate.toFixed(0) + '%' }), spark, act);
    body.push(tr);
  }
  if (!runs.length) { const tr = el('tr'); tr.append(el('td', { colSpan: 12, className: 'muted', textContent: 'Nothing recorded yet. A bot is recorded from the moment it starts (a bot built before this needs to be deployed again).' })); body.push(tr); }
  patch(document.querySelector('#cluster-perf tbody'), body);
  if (cluster.perfOpen) refreshPerfDetail().catch(() => {});
}

/** One run in full: the numbers, the account's value over time with the trades marked, holdings and trades. */
async function refreshPerfDetail() {
  const open = cluster.perfOpen;
  $('cluster-perf-wrap').hidden = !open;
  if (!open) return;
  const { run: p, stats: s } = await api('GET', `/api/cluster/performance/${open.run}?started=${open.started}`);
  if (!cluster.perfOpen || cluster.perfOpen.run !== open.run) return;
  $('cluster-perf-title').textContent = `Bot ${p.run}: ${p.plugin} / ${p.machine.replace(/^.*::/, '')}, started ${when(p.started)}${p.ended ? `, ended ${when(p.ended)}` : ', running'}`;
  const stats = [];
  const days = s.seconds / 86400;
  const dur = days >= 1 ? `${days.toFixed(1)} days` : s.seconds >= 3600 ? `${(s.seconds / 3600).toFixed(1)} hours` : `${Math.round(s.seconds / 60)} min`;
  for (const [k, v, cls] of [['Started with', money(p.capital)], ['Worth now', money(s.equity)], ['Profit / loss', money(s.pnl), s.pnl >= 0 ? 'gain' : 'loss'], ['Return', pct(s.return_pct), s.return_pct >= 0 ? 'gain' : 'loss'], ['Largest drop', s.max_drawdown_pct.toFixed(2) + '%'], ['Trades', String(s.trades)], ['Closed in profit', s.win_rate == null ? '–' : s.win_rate.toFixed(0) + '%'], ['Realized profit', money(s.realized), s.realized >= 0 ? 'gain' : 'loss'], ['Cash', money(p.cash)], ['Running for', dur]]) {
    const d = el('div', { className: 'stat' });
    d.append(el('div', { className: 'muted', textContent: k }), el('div', { className: 'v ' + (cls || ''), textContent: v }));
    stats.push(d);
  }
  patch($('cluster-perf-stats'), stats);
  drawEquity(p);
  const hb = [];
  for (const h of p.holdings) {
    const tr = el('tr');
    tr.append(el('td', { textContent: h.symbol }), el('td', { textContent: String(h.shares) }), el('td', { textContent: money(h.price) }), el('td', { textContent: money(h.price == null ? null : h.price * h.shares) }));
    hb.push(tr);
  }
  if (!p.holdings.length) { const tr = el('tr'); tr.append(el('td', { colSpan: 4, className: 'muted', textContent: p.ended ? 'Nothing held when it ended.' : 'Nothing held.' })); hb.push(tr); }
  patch(document.querySelector('#cluster-perf-holdings tbody'), hb);
  const tb = [];
  for (const t of [...p.trades].reverse()) {
    const tr = el('tr');
    tr.append(el('td', { textContent: when(t.t) }), el('td', { className: t.shares > 0 ? 'gain' : 'loss', textContent: t.shares > 0 ? 'buy' : 'sell' }), el('td', { textContent: t.symbol }), el('td', { textContent: String(Math.abs(t.shares)) }), el('td', { textContent: money(t.price) }));
    tb.push(tr);
  }
  if (!p.trades.length) { const tr = el('tr'); tr.append(el('td', { colSpan: 5, className: 'muted', textContent: 'No trades yet.' })); tb.push(tr); }
  patch(document.querySelector('#cluster-perf-trades tbody'), tb);
  cluster.perfCsv = p;
}

/** The account's value as a line, the starting capital dashed, buys and sells as triangles. */
function drawEquity(p) {
  const pts = p.equity.map((x) => ({ x: x.t, y: x.equity }));
  const identity = `${p.run}-${p.started}`;
  let perf = cluster.perfChart;
  if (perf && perf.identity !== identity) {
    perf.kit.destroy();
    perf.chart.destroy();
    perf = null;
  }
  $('cluster-perf-wait').hidden = pts.length >= 2;
  if (!window.Chart) return;
  const time = (t) => new Date(t * 1000).toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit' });
  if (!perf) {
    const options = baseChartOptions({ labels: [] }, 'Account value');
    options.scales.x.ticks.callback = time;
    const line = { data: [], pointRadius: 0 };
    const chart = new window.Chart($('cluster-perf-chart'), {
      type: 'line',
      data: { datasets: [
        { ...line, label: 'Value', borderColor: '#5aa2ff', borderWidth: 1.8 },
        { ...line, label: 'Started with', borderColor: '#8a8178', borderDash: [5, 4], borderWidth: 1.2 },
        { label: 'Buy', marks: 'buy', data: [], backgroundColor: '#2fcf7a', borderColor: '#2fcf7a' },
        { label: 'Sell', marks: 'sell', data: [], backgroundColor: '#ff5c5c', borderColor: '#ff5c5c' },
      ] },
      options,
    });
    const kit = ChartKit.create({ key: 'perf', identity, box: $('cluster-perf-charts'), labelOf: time, charts: [{ chart, name: 'value', log: true, compare: true }] });
    perf = cluster.perfChart = { identity, chart, kit };
  }
  // The axis covers the trades too: the first fill can come before the first recorded value.
  const times = [...p.equity.map((x) => x.t), ...p.trades.map((t) => t.t)];
  if (!times.length) times.push(Date.now() / 1000);
  const from = Math.min(...times);
  const to = Math.max(...times);
  const at = (t) => {
    let best = null;
    for (const x of pts) if (!best || Math.abs(x.x - t) < Math.abs(best.x - t)) best = x;
    return best ? best.y : p.capital;
  };
  perf.chart.data.datasets[0].data = pts;
  perf.chart.data.datasets[1].data = [{ x: from, y: p.capital }, { x: to, y: p.capital }];
  perf.kit.setMarkers(perf.chart, p.trades.map((t) => ({ x: t.t, y: at(t.t), side: t.shares > 0 ? 'buy' : 'sell', text: `${t.shares > 0 ? 'buy' : 'sell'} ${Math.abs(t.shares)} ${t.symbol} @ ${fmtNum(t.price, 4)}` })));
  perf.kit.setData(from, to > from ? to : from + 1);
}

function perfCsv(p) {
  const rows = [['time', 'side', 'symbol', 'shares', 'price']];
  for (const t of p.trades) rows.push([new Date(t.t * 1000).toISOString(), t.shares > 0 ? 'buy' : 'sell', t.symbol, Math.abs(t.shares), t.price]);
  return rows.map((r) => r.join(',')).join('\n') + '\n';
}

function clusterDown(d) {
  return d.addr ? `Cannot reach srvman at ${d.addr}: ${d.error}` : d.error || 'The cluster cannot be reached.';
}

/** Shows the chosen bot's recent output, following new lines while scrolled to the end. */
async function refreshBotLog() {
  const id = cluster.logBot;
  $('cluster-log-wrap').hidden = id === null;
  if (id === null) return;
  $('cluster-log-title').textContent = `Log of bot ${id}`;
  const box = $('cluster-log');
  const atEnd = box.scrollHeight - box.scrollTop - box.clientHeight < 30;
  let text;
  try {
    const { lines } = await api('GET', `/api/cluster/bots/${id}/log`);
    text = lines.length ? lines.join('\n') : 'Nothing yet. A bot logs what it prints with printf. (A bot built before logs existed needs to be deployed again.)';
  } catch (e) { text = e.message; }
  if (cluster.logBot !== id) return;
  if (box.textContent !== text) box.textContent = text;
  if (atEnd) box.scrollTop = box.scrollHeight;
}

/** A bar size in seconds, in words (`null`: the engine's default). */
function barLabel(secs) {
  if (secs == null) return 'default';
  const units = [[604800, 'week'], [86400, 'day'], [3600, 'hour'], [60, 'minute'], [1, 'second']];
  for (const [n, name] of units) if (secs >= n && secs % n === 0) { const k = secs / n; return `${k} ${name}${k === 1 ? '' : 's'}`; }
  return `${secs} s`;
}

async function openClusterDeploy() {
  if (!editor) return;
  const a = state.analysis;
  if (!a || !a.ok) { say('Fix the syntax error before deploying.', 'err'); return; }
  const errors = (a.diagnostics || []).filter((d) => d.severity === 'error');
  if (errors.length) { say(`Fix ${errors.length} error(s) before deploying: ${errors[0].message}`, 'err'); return; }
  let d;
  try { d = await api('GET', '/api/cluster'); } catch (e) { say(e.message, 'err'); return; }
  if (d.connected === false) { say(clusterDown(d), 'err'); return; }
  cluster.data = d;
  const base = (state.file ? baseName(state.file) : 'strategy').replace(/[^A-Za-z0-9_-]/g, '_');
  $('cl-name').value = base;
  $('cl-source').textContent = `${state.file || 'unsaved buffer'}${state.dirty ? ' (includes unsaved changes)' : ''}`;
  const ms = $('cl-machine');
  ms.textContent = '';
  for (const m of a.machines || []) ms.append(el('option', { value: m, textContent: m }));
  if (state.machine) ms.value = state.machine;
  const us = $('cl-user');
  us.textContent = '';
  for (const u of d.users || []) us.append(el('option', { value: u.id, textContent: `${u.name} ${u.lastname || ''} (#${u.id})` }));
  renderParams(a.params || [], 'cl-params');
  $('cl-barsecs').value = '';
  $('cl-capital').value = '';
  const admin = d.admin !== false;
  us.closest('label').hidden = !admin;
  $('cl-ai-stopped').checked = !admin;
  $('cl-ai-stopped').disabled = !admin;
  $('cl-steps').textContent = '';
  $('cl-error').hidden = true;
  $('cl-submit').disabled = false;
  $('cluster-modal').hidden = false;
  $('cl-name').focus();
}

async function submitClusterDeploy(ev) {
  ev.preventDefault();
  const params = {};
  for (const [k, v] of Object.entries(readParams('cl-params'))) params[k] = Array.isArray(v) ? v.join(',') : String(v);
  $('cl-submit').disabled = true;
  $('cl-error').hidden = true;
  const steps = $('cl-steps');
  steps.textContent = '';
  try {
    const barSecs = $('cl-barsecs').value;
    const { task } = await api('POST', '/api/cluster/deploy', { user: Number($('cl-user').value), name: $('cl-name').value.trim(), source: editor.getValue(), machine: $('cl-machine').value, params, bar_seconds: barSecs ? Number(barSecs) : null, capital: $('cl-capital').value ? Number($('cl-capital').value) : null, ai_stopped: $('cl-ai-stopped').checked, broker: $('cl-broker').value.trim() || null, fresh: $('cl-fresh').checked });
    for (;;) {
      const t = await api('GET', `/api/cluster/tasks/${task}`);
      steps.textContent = '';
      for (const s of t.steps) {
        const li = el('li');
        li.append(el('b', { className: s.status === 'ok' ? 'ok' : s.status === 'failed' ? 'no' : '', textContent: s.status === 'ok' ? '✓' : s.status === 'failed' ? '✖' : '…' }), el('span', { textContent: `${s.label}${s.detail ? ': ' + s.detail : ''}` }));
        steps.append(li);
      }
      if (t.done) {
        if (t.error) { $('cl-error').hidden = false; $('cl-error').textContent = t.error; }
        else say(`Bot ${t.bot ?? ''} is running on the cluster`, 'ok');
        break;
      }
      await new Promise((r) => setTimeout(r, 1000));
    }
  } catch (e) {
    $('cl-error').hidden = false;
    $('cl-error').textContent = e.message;
  } finally {
    $('cl-submit').disabled = false;
  }
}

function setOffline(flag) { $('live-offline').hidden = !flag; }

function liveLoop(immediate) {
  clearTimeout(live.timer);
  const run = async () => {
    if (live.view !== 'live') return;
    if (!document.hidden) {
      try { await liveRefresh(); setOffline(false); } catch (e) { setOffline(true); }
    }
    live.timer = setTimeout(run, 1000);
  };
  live.timer = setTimeout(run, immediate ? 0 : 1000);
}

async function liveRefresh() {
  await refreshList();
  if (live.selected) await refreshDetail();
}

function fmtMoney(x) { return fmtNum(x, Math.abs(x) >= 1000 ? 0 : 2); }

function fmtDuration(ms) {
  const s = Math.max(0, Math.round(ms / 1000));
  const d = Math.floor(s / 86400), h = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60);
  if (d) return `${d}d ${h}h`;
  if (h) return `${h}h ${String(m).padStart(2, '0')}m`;
  if (m) return `${m}m ${String(s % 60).padStart(2, '0')}s`;
  return `${s}s`;
}

function ago(ms) { return ms == null ? 'never' : (Date.now() - ms < 2000 ? 'just now' : fmtDuration(Date.now() - ms) + ' ago'); }

function badge(status) {
  const b = el('span', { className: 'badge ' + status });
  b.append(el('span', { className: 'dot' }), document.createTextNode(status));
  return b;
}

function sparkline(values, good) {
  const ns = 'http://www.w3.org/2000/svg';
  const svg = document.createElementNS(ns, 'svg');
  svg.setAttribute('viewBox', '0 0 96 28');
  if (values.length > 1) {
    const lo = Math.min(...values), hi = Math.max(...values), span = hi - lo || 1;
    const pts = values.map((v, i) => `${(i / (values.length - 1)) * 96},${26 - ((v - lo) / span) * 24}`).join(' ');
    const line = document.createElementNS(ns, 'polyline');
    line.setAttribute('points', pts);
    line.setAttribute('fill', 'none');
    line.setAttribute('stroke', good ? '#2fcf7a' : '#ff5c5c');
    line.setAttribute('stroke-width', '1.5');
    svg.append(line);
  }
  return svg;
}

async function refreshBrokers() {
  const r = await api('GET', '/api/brokers');
  live.brokers = { list: r.brokers, kill: r.kill_switch, allow_live: r.allow_live };
  renderBrokers();
}

function envPill(env) {
  return el('span', { className: 'env ' + (env || 'simulated'), textContent: env || 'invalid' });
}

function renderBrokers() {
  const b = live.brokers;
  const kt = $('kill-toggle');
  kt.textContent = 'Kill switch: ' + (b.kill ? 'ON' : 'off');
  kt.classList.toggle('armed', b.kill);
  $('emergency').hidden = !b.list.length;
  kt.hidden = !b.list.length;
  const ul = $('broker-list');
  ul.textContent = '';
  for (const c of b.list) {
    const li = el('li');
    const head = el('div', { className: 'bn' });
    head.append(el('span', { textContent: c.name }), envPill(c.environment));
    const test = el('button', { className: 'btn', textContent: 'Test' });
    test.addEventListener('click', () => openBrokerTest(c.name));
    head.append(test);
    li.append(head);
    if (c.description) li.append(el('div', { className: 'bd', textContent: c.description }));
    if (c.host) li.append(el('div', { className: 'bd', textContent: c.host + (c.limits && c.limits.max_order_value ? ` · max order ${fmtMoney(c.limits.max_order_value)}` : '') }));
    if (c.error) li.append(el('div', { className: 'bw', textContent: c.error }));
    if (c.missing_env && c.missing_env.length) li.append(el('div', { className: 'bw', textContent: 'Set in the server\'s environment: ' + c.missing_env.join(', ') }));
    ul.append(li);
  }
  if (!b.list.length) ul.append(el('li', { className: 'muted', textContent: 'None connected. Strategies can still run with practice money.' }));
}

async function toggleKill() {
  try {
    await api('POST', '/api/brokers/kill', { on: !live.brokers.kill });
    await refreshBrokers();
  } catch (e) { say(e.message, 'err'); }
}

async function emergencyStop() {
  const ok = await choose({
    title: 'Emergency stop?',
    text: 'Turns the kill switch on, pauses every deployment that trades through a brokerage and cancels their working orders. Open positions are left as they are (use Flatten per deployment to close them).',
    options: [{ id: 'yes', label: 'Stop everything', cls: 'danger' }],
  });
  if (!ok) return;
  try {
    const r = await api('POST', '/api/live/emergency-stop', {});
    say(`Emergency stop: ${r.paused.length} deployment(s) paused`, 'ok');
  } catch (e) { say(e.message, 'err'); }
  await liveRefresh().catch(() => {});
  await refreshBrokers().catch(() => {});
}

let testingBroker = null;
function openBrokerTest(name, kind) {
  testingBroker = { name, kind: kind || 'broker' };
  $('bt-title').textContent = 'Test ' + name;
  $('bt-steps').textContent = '';
  $('bt-modal').hidden = false;
}

async function runBrokerTest() {
  const ul = $('bt-steps');
  ul.textContent = '';
  ul.append(el('li', { className: 'muted', textContent: 'Contacting the brokerage…' }));
  $('bt-run').disabled = true;
  try {
    const symbol = $('bt-symbol').value.trim() || null;
    if (testingBroker.kind === 'data') {
      if (!symbol) {
        ul.textContent = '';
        ul.append(el('li', { className: 'no', textContent: 'Type a symbol this provider serves, then Run.' }));
        return;
      }
      const r = await dataOps.test(testingBroker.name, symbol);
      ul.textContent = '';
      const li = el('li');
      li.append(el('b', { className: r.ok ? 'ok' : 'no', textContent: r.ok ? '✓' : '✖' }), el('span', { textContent: r.message }));
      ul.append(li);
      return;
    }
    const r = await api('POST', `/api/brokers/${encodeURIComponent(testingBroker.name)}/test`, { symbol });
    ul.textContent = '';
    for (const st of r.steps) {
      const li = el('li');
      li.append(el('b', { className: st.ok ? 'ok' : 'no', textContent: st.ok ? '✓' : '✖' }), el('span', { textContent: `${st.name}: ${st.detail}` }), el('span', { className: 'ms', textContent: st.ms + ' ms' }));
      ul.append(li);
    }
  } catch (e) {
    ul.textContent = '';
    ul.append(el('li', { className: 'no', textContent: e.message }));
  } finally {
    $('bt-run').disabled = false;
  }
}

// ---- market-data providers --------------------------------------------------

// Providers are kept on this computer or, if the user picks it and the cluster answers, in the
// cluster's database. Backtests and deployments on this computer always use this computer's.
const DATA_WHERE_KEY = 'ezt-data-where';

function dataOnCluster() {
  return live.dataCluster === true;
}

function clusterData(op) {
  return api('POST', '/api/cluster/data-providers', op);
}

/** One call for each thing done to a provider, wherever it is kept. */
const dataOps = {
  get: (name) => dataOnCluster() ? clusterData({ op: 'get', name }) : api('GET', `/api/data-providers/${encodeURIComponent(name)}`),
  save: (mapping) => dataOnCluster() ? clusterData({ op: 'save', mapping }) : api('PUT', `/api/data-providers/${encodeURIComponent(mapping.name || '')}`, mapping),
  import: (document) => dataOnCluster() ? clusterData({ op: 'import', document }) : api('POST', '/api/data-providers/import', document),
  remove: (name) => dataOnCluster() ? clusterData({ op: 'remove', name }) : api('DELETE', `/api/data-providers/${encodeURIComponent(name)}`),
  setKey: (name, key, how, value) => dataOnCluster()
    ? clusterData({ op: 'set_key', name, key, source: { [how === 'value' ? 'store' : how]: value } })
    : api('PUT', `/api/data-providers/${encodeURIComponent(name)}/keys/${encodeURIComponent(key)}`, { [how]: value }),
  clearKey: (name, key) => dataOnCluster() ? clusterData({ op: 'clear_key', name, key }) : api('DELETE', `/api/data-providers/${encodeURIComponent(name)}/keys/${encodeURIComponent(key)}`),
  test: (name, symbol) => dataOnCluster() ? clusterData({ op: 'test', name, symbol }) : api('POST', `/api/data-providers/${encodeURIComponent(name)}/test`, { symbol }),
};

async function refreshData() {
  const local = (await api('GET', '/api/data-providers')).providers;
  if (live.meta) live.meta.data_providers = local;
  let configured = false;
  try { configured = (await api('GET', '/api/cluster')).configured; } catch { /* no cluster */ }
  const wanted = configured && localStorage.getItem(DATA_WHERE_KEY) === 'cluster';
  let shown = local;
  let problem = '';
  live.dataCluster = false;
  if (wanted) {
    try {
      const r = await clusterData({ op: 'list' });
      shown = r.providers;
      live.dataAdmin = r.admin;
      live.dataBots = r.bots;
      live.dataCluster = true;
    } catch (e) { problem = `The cluster's providers can't be used (${e.message}). Showing this computer's.`; }
  }
  live.data = shown;
  $('data-where-row').hidden = !configured;
  $('data-where').value = wanted ? 'cluster' : 'local';
  const note = $('data-where-note');
  note.textContent = problem || (live.dataCluster ? 'Kept in the cluster\'s database. Backtests and deployments on this computer still use this computer\'s providers.' : '');
  note.hidden = !note.textContent;
  if (live.dataCluster && live.dataAdmin) {
    const b = live.dataBots;
    note.textContent += b ? ` Cluster bots get prices from ${b.provider} (${b.symbols.join(', ')}), from the cluster's next restart. ` : ' Cluster bots get prices from what system.toml says. ';
    if (b) {
      const reset = el('button', { type: 'button', className: 'btn', textContent: 'Use system.toml' });
      reset.addEventListener('click', async () => {
        try { await clusterData({ op: 'reset_for_bots' }); await refreshData(); } catch (e) { say(e.message, 'err'); }
      });
      note.append(reset);
    }
  }
  renderData();
}

const KEY_ORIGIN = { settings: 'saved here', environment: 'from the server\'s environment', file: 'from a file on the server', explicit: 'given to the server' };

function renderData() {
  const ul = $('data-list');
  ul.textContent = '';
  for (const p of live.data || []) {
    const li = el('li');
    const head = el('div', { className: 'bn' });
    head.append(el('span', { textContent: p.name }), el('span', { className: 'env ' + (p.ready ? 'paper' : 'invalid'), textContent: p.ready ? 'ready' : 'not ready' }));
    // On the cluster, a provider the admin shared can be tested but not changed.
    const mine = !dataOnCluster() || p.mine;
    if (dataOnCluster() && p.shared) head.append(el('span', { className: 'env simulated', textContent: 'shared' }));
    const test = el('button', { type: 'button', className: 'btn', textContent: 'Test' });
    test.addEventListener('click', () => openBrokerTest(p.name, 'data'));
    const edit = el('button', { type: 'button', className: 'btn', textContent: 'Edit' });
    edit.addEventListener('click', () => openMapping(p.name));
    const rm = el('button', { type: 'button', className: 'btn', textContent: 'Remove' });
    rm.addEventListener('click', () => removeProvider(p.name));
    head.append(test);
    if (mine) head.append(edit, rm);
    if (dataOnCluster() && live.dataAdmin) {
      const share = el('button', { type: 'button', className: 'btn', textContent: p.shared ? 'Unshare' : 'Share' });
      share.title = 'Let every user use this provider and its key, without seeing the key';
      share.addEventListener('click', async () => {
        try { await clusterData({ op: 'share', name: p.name, shared: !p.shared }); await refreshData(); } catch (e) { say(e.message, 'err'); }
      });
      head.append(share);
      const bots = el('button', { type: 'button', className: 'btn', textContent: 'Use for bots' });
      bots.title = 'The cluster\'s data server uses this provider from its next restart';
      bots.addEventListener('click', async () => {
        const now = live.dataBots ? live.dataBots.symbols.join(', ') : '';
        const symbols = window.prompt(`Symbols the cluster's bots can use, from ${p.name} (comma-separated):`, now);
        if (!symbols || !symbols.trim()) return;
        try {
          const r = await clusterData({ op: 'use_for_bots', name: p.name, symbols: [symbols] });
          say(r.warning ? `Saved. ${r.warning}` : 'Saved. It takes effect when the cluster restarts.', r.warning ? 'err' : 'ok');
          await refreshData();
        } catch (e) { say(e.message, 'err'); }
      });
      head.append(bots);
    }
    li.append(head);
    if (p.description) li.append(el('div', { className: 'bd', textContent: p.description }));
    const caps = [p.bar_sizes.length ? 'bars: ' + p.bar_sizes.join(', ') : '', p.quotes ? 'quotes' : '', p.streaming ? 'streaming' : ''].filter(Boolean);
    li.append(el('div', { className: 'bd', textContent: [p.hosts.join(', '), caps.join(' · ')].filter(Boolean).join(' · ') }));
    if (p.error && !p.keys.length) li.append(el('div', { className: 'bw', textContent: p.error }));
    // Keys that are set fold away; one that is missing is asked for in plain sight.
    const saved = p.keys.length && p.keys.every((k) => k.origin);
    const keyBox = saved ? el('details', { className: 'more' }, el('summary', { textContent: p.keys.length > 1 ? 'Change the keys' : 'Change the key' })) : li;
    if (saved) li.append(keyBox);
    for (const k of p.keys) {
      const row = el('form', { className: 'key-row' });
      const how = el('select');
      // Only the admin of a cluster may have it read a key from the server.
      const ways = [['value', 'Paste the key'], ['env', 'Environment variable'], ['file', 'File on the server']];
      for (const [v, t] of dataOnCluster() && !live.dataAdmin ? ways.slice(0, 1) : ways) how.append(el('option', { value: v, textContent: t }));
      const input = el('input', { autocomplete: 'off', spellcheck: false });
      const sync = () => {
        input.type = how.value === 'value' ? 'password' : 'text';
        input.placeholder = how.value === 'value' ? (k.origin ? 'enter to replace' : 'the key') : how.value === 'env' ? k.name : '/etc/eztrading/' + p.name + '-key';
      };
      how.addEventListener('change', sync);
      sync();
      const status = k.origin ? `${KEY_ORIGIN[k.origin]}${k.source ? ' (' + k.source + ')' : ''}` : 'missing';
      row.append(el('span', { textContent: `${k.label || 'Key'} (${k.name}): ${status}` }), how, input, el('button', { className: 'btn', textContent: 'Save' }));
      row.addEventListener('submit', async (ev) => {
        ev.preventDefault();
        if (!input.value.trim()) return;
        try {
          await dataOps.setKey(p.name, k.name, how.value, input.value.trim());
          input.value = '';
          say(`Saved the key setting for ${p.name}`, 'ok');
          await refreshData();
        } catch (e) { say(e.message, 'err'); }
      });
      if (k.origin === 'settings' || k.source) {
        const clear = el('button', { type: 'button', className: 'btn', textContent: 'Clear' });
        clear.addEventListener('click', async () => {
          try { await dataOps.clearKey(p.name, k.name); await refreshData(); } catch (e) { say(e.message, 'err'); }
        });
        row.append(clear);
      }
      keyBox.append(row);
      if (k.note) li.append(el('div', { className: 'bw', textContent: k.note }));
    }
    ul.append(li);
  }
  if (!(live.data || []).length) ul.append(el('li', { className: 'muted', textContent: 'No market data yet.' }));
  renderDataServices();
}

const NEW_MAPPING = {
  name: 'myprovider',
  description: 'What this API offers',
  base_url: 'https://api.example.com',
  keys: [{ name: 'MYPROVIDER_KEY', label: 'API key', help: 'Where to find it' }],
  headers: { Authorization: 'Bearer ${MYPROVIDER_KEY}' },
  quote: { path: '/quote', query: { symbol: '{symbol}' }, map: { last: 'price' } },
};

let editingProvider = null;
let importingProviders = false;
async function openMapping(name) {
  editingProvider = name;
  importingProviders = false;
  $('dm-error').hidden = true;
  $('dm-file-row').hidden = true;
  $('dm-title').textContent = name ? `Edit ${name}` : 'Add a market-data provider';
  try {
    const m = name ? (await dataOps.get(name)).mapping : NEW_MAPPING;
    $('dm-text').value = JSON.stringify(m, null, 2);
  } catch (e) { say(e.message, 'err'); return; }
  $('dm-modal').hidden = false;
}

function openImport() {
  editingProvider = null;
  importingProviders = true;
  $('dm-error').hidden = true;
  $('dm-file-row').hidden = false;
  $('dm-file').value = '';
  $('dm-title').textContent = 'Import market-data providers';
  $('dm-text').value = '';
  $('dm-text').placeholder = 'Paste an import file ("format": "eztrading-config"), one mapping or a list of them, or choose a file above.';
  $('dm-modal').hidden = false;
}

async function loadImportFile() {
  const f = $('dm-file').files[0];
  if (!f) return;
  if (f.size > 1024 * 1024) { say('That file is larger than 1 MB', 'err'); return; }
  $('dm-text').value = await f.text();
}

async function saveMapping(ev) {
  ev.preventDefault();
  let m;
  try { m = JSON.parse($('dm-text').value); } catch (e) {
    $('dm-error').hidden = false;
    $('dm-error').textContent = 'Not valid JSON: ' + e.message;
    return;
  }
  try {
    if (importingProviders) {
      const r = await dataOps.import(m);
      $('dm-modal').hidden = true;
      say(`Imported ${r.imported.join(', ')}`, 'ok');
    } else {
      await dataOps.save(m);
      $('dm-modal').hidden = true;
      say(`Saved ${m.name}`, 'ok');
    }
    await refreshData();
  } catch (e) {
    $('dm-error').hidden = false;
    $('dm-error').textContent = e.message;
  }
}

async function removeProvider(name) {
  const ok = await choose({
    title: `Remove ${name}?`,
    text: 'Deletes its mapping and any key saved for it here. Running deployments keep their connection until they restart.',
    options: [{ id: 'yes', label: 'Remove', cls: 'danger' }],
  });
  if (!ok) return;
  try { await dataOps.remove(name); await refreshData(); } catch (e) { say(e.message, 'err'); }
}

async function refreshList() {
  const r = await api('GET', '/api/live');
  live.list = r.deployments;
  live.meta = r;
  showDefaultCosts(r.simulated_costs);
  if (live.brokerTick++ % 5 === 0 || live.brokers.kill !== r.kill_switch) refreshBrokers().catch(() => {});
  if (!live.data) refreshData().catch(() => {});
  if (live.selected && !live.list.some((d) => d.id === live.selected)) {
    live.selected = null;
    live.cur = null;
    showDetail(false);
  }
  renderList();
  updateLivePill();
}

function updateLivePill() {
  const running = live.list.filter((d) => d.status === 'running').length;
  const pill = $('live-pill');
  pill.hidden = !running;
  pill.textContent = String(running);
  pill.className = 'pill run';
}

function renderList() {
  const list = $('dep-list');
  list.textContent = '';
  const running = live.list.filter((d) => d.status === 'running').length;
  const pnl = live.list.reduce((sum, d) => sum + (d.equity - d.initial_cash), 0);
  const sum = $('live-summary');
  sum.textContent = '';
  const pnlSpan = el('b', { textContent: (pnl >= 0 ? '+' : '') + fmtMoney(pnl) });
  pnlSpan.style.color = pnl > 0 ? 'var(--good)' : pnl < 0 ? 'var(--bad)' : '';
  sum.append(el('b', { textContent: String(live.list.length) }), document.createTextNode(` deployment${live.list.length === 1 ? '' : 's'} · `),
    el('b', { textContent: String(running) }), document.createTextNode(' running · total P&L '), pnlSpan);
  for (const d of live.list) {
    const card = el('li', { className: 'dep-card' + (d.id === live.selected ? ' active' : '') });
    const top = el('div', { className: 'top' });
    top.append(el('span', { className: 'name', textContent: d.name }), badge(d.status));
    const row = el('div', { className: 'row2' });
    const left = el('div');
    left.append(
      el('div', { className: 'ret ' + (d.return_pct > 0 ? 'good' : d.return_pct < 0 ? 'bad' : ''), textContent: (d.return_pct >= 0 ? '+' : '') + fmtNum(d.return_pct) + '%' }),
      el('div', { className: 'eq', textContent: `${fmtMoney(d.equity)} · ${d.fills} fills` }),
    );
    row.append(left, sparkline(d.spark, d.return_pct >= 0));
    const feedLine = el('div', { className: 'feed' });
    feedLine.append(document.createTextNode(d.feed + ' · '), d.execution === 'simulated' ? el('span', { textContent: 'simulated account' }) : envPill(d.environment), document.createTextNode(d.execution === 'simulated' ? '' : ' ' + d.execution));
    card.append(top, feedLine, row,
      el('div', { className: 'states', textContent: d.processes.map((p) => `${p.name}: ${p.state}`).join(' · ') }));
    card.addEventListener('click', () => selectDeployment(d.id));
    list.append(card);
  }
  if (!live.list.length) list.append(el('li', { className: 'muted', textContent: 'No deployments yet.' }));
}

function showDetail(flag) {
  $('live-detail').hidden = !flag;
  $('live-empty').hidden = flag;
}

async function selectDeployment(id) {
  live.selected = id;
  live.cur = null;
  live.last = null;
  destroyCharts('lv');
  $('activity').textContent = '';
  renderList();
  showDetail(true);
  try { await refreshDetail(); } catch (e) { say(e.message, 'err'); }
}

function initCur(d) {
  return {
    id: d.summary.id,
    offset: d.series.from,
    labels: d.series.labels.slice(),
    close: d.series.close.slice(),
    equity: d.series.equity.slice(),
    drawdown: d.series.drawdown_pct.slice(),
    position: d.series.position.slice(),
    timelines: d.series.timelines.map((t) => ({ ...t, series: t.series.slice() })),
    trades: d.trades.slice(),
    events: d.events.slice(),
    lastSeq: d.last_seq,
    firstClose: d.first_close,
  };
}

async function refreshDetail() {
  const id = live.selected;
  const cur = live.cur;
  let url = '/api/live/' + encodeURIComponent(id);
  if (cur && cur.id === id) url += `?bars_from=${cur.offset + cur.labels.length}&trades_from=${cur.trades.length}&after_seq=${cur.lastSeq}`;
  let d;
  try { d = await api('GET', url); } catch (e) {
    if (/no such deployment/.test(e.message)) { live.selected = null; live.cur = null; showDetail(false); return; }
    throw e;
  }
  if (live.selected !== id) return; // the user picked another one meanwhile
  let first = false, newBars = 0, newEvents = 0, newTrades = 0;
  if (!cur || cur.id !== id) {
    live.cur = initCur(d);
    first = true;
  } else {
    const expected = cur.offset + cur.labels.length;
    if (d.series.from !== expected || cur.labels.length > LIVE_MAX_POINTS) { live.cur = null; return refreshDetail(); }
    newBars = d.series.labels.length;
    cur.labels.push(...d.series.labels);
    cur.close.push(...d.series.close);
    cur.equity.push(...d.series.equity);
    cur.drawdown.push(...d.series.drawdown_pct);
    cur.position.push(...d.series.position);
    d.series.timelines.forEach((t, i) => cur.timelines[i].series.push(...t.series));
    newTrades = d.trades.length;
    cur.trades.push(...d.trades);
    newEvents = d.events.length;
    cur.events.push(...d.events);
    if (cur.events.length > MAX_ACTIVITY) cur.events.splice(0, cur.events.length - MAX_ACTIVITY);
    cur.lastSeq = d.last_seq;
  }
  live.last = d;
  renderDetail(d, { first, newBars, newEvents, newTrades });
}

function kpi(label, value, cls, sub) {
  const card = statCard(label, value, cls, sub);
  return card;
}

function renderDetail(d, change) {
  const cur = live.cur;
  const s = d.summary;
  const st = d.stats;
  $('dep-name').textContent = s.name;
  const bd = $('dep-badge');
  bd.replaceWith(Object.assign(badge(s.status), { id: 'dep-badge' }));
  $('dep-reason').textContent = s.reason || '';
  const uptime = s.started_ms ? fmtDuration((s.ended_ms || Date.now()) - s.started_ms) : '–';
  const lat = d.feed_health.latency;
  const reacts = lat ? ` · reacts in ${lat.p50_wake_ms.toFixed(2)} ms (p99 ${lat.p99_wake_ms.toFixed(2)} ms)` : '';
  $('dep-meta').textContent = `${s.feed} · ${s.strategy_file || 'editor buffer'} · ${s.machine} · up ${uptime} · last bar ${s.last_label || '–'} (${ago(s.last_bar_ms)})${reacts}`;

  const status = s.status;
  const isFinal = status === 'stopped' || status === 'finished' || status === 'error';
  $('dep-pause').hidden = status !== 'running';
  $('dep-resume').hidden = status !== 'paused';
  $('dep-flatten').hidden = isFinal;
  $('dep-stop').hidden = isFinal;
  $('dep-limits').hidden = isFinal;
  $('dep-delete').hidden = !isFinal;

  const banner = $('dep-banner');
  const notes = [];
  if (d.feed_health.consecutive_failures) notes.push(`Feed problems (${d.feed_health.consecutive_failures} in a row): ${d.feed_health.last_error}`);
  for (const w of d.warnings.slice(-3)) notes.push(w);
  banner.hidden = !notes.length;
  banner.textContent = notes.join('\n');

  const unreal = d.positions.reduce((a, p) => a + p.unrealized_pnl, 0);
  const sign = (x) => (x > 0 ? 'good' : x < 0 ? 'bad' : '');
  const kp = $('dep-kpis');
  kp.textContent = '';
  kp.append(
    kpi('Equity', fmtMoney(s.equity), '', 'from ' + fmtMoney(s.initial_cash)),
    kpi('Return', (s.return_pct >= 0 ? '+' : '') + fmtNum(s.return_pct) + '%', sign(s.return_pct), 'buy & hold ' + fmtNum(s.buy_hold_pct) + '%'),
    kpi('Trading costs', fmtMoney(st.costs.total_paid), '', st.costs.total_paid === 0 ? costsText(st.costs) : 'return before them ' + fmtNum(st.costs.return_before_costs_pct) + '%'),
    kpi('Drawdown', fmtNum(s.drawdown_pct) + '%', s.drawdown_pct > 0 ? 'bad' : '', 'max ' + fmtNum(s.max_drawdown_pct) + '%' + (d.limits.max_drawdown_pct ? ` · limit ${d.limits.max_drawdown_pct}%` : '')),
    kpi('Realised P&L', fmtNum(st.realized_pnl), sign(st.realized_pnl)),
    kpi('Unrealised P&L', fmtNum(unreal), sign(unreal), d.positions.length + ' open'),
    kpi('Cash', fmtMoney(d.cash)),
    kpi('Fills', String(st.fills), '', `${st.closed_trades} closed · win ${st.win_rate_pct === null ? '–' : fmtNum(st.win_rate_pct, 0) + '%'}`),
    kpi('Time invested', fmtNum(st.exposure_pct, 0) + '%'),
    kpi('Bars', String(s.bars), '', s.last_price ? 'last ' + fmtNum(s.last_price, 4) : ''),
  );

  const bp = $('dep-broker');
  const viaBroker = !!d.broker;
  bp.hidden = !viaBroker;
  $('dep-orders-wrap').hidden = !viaBroker;
  $('dep-cancel-orders').hidden = !viaBroker || isFinal;
  if (viaBroker) {
    const br = d.broker;
    bp.className = 'broker-panel' + (br.environment === 'live' ? ' live' : '');
    bp.textContent = '';
    const item = (label, value) => { const sp = el('span'); sp.append(document.createTextNode(label + ' '), el('b', { textContent: value })); return sp; };
    bp.append(el('b', { textContent: br.name }), envPill(br.environment));
    if (br.account) bp.append(item('cash', fmtMoney(br.account.cash)), item('equity', fmtMoney(br.account.equity)), item('buying power', fmtMoney(br.account.buying_power)));
    bp.append(item('working orders', String(br.working_orders)));
    if (br.kill_switch) bp.append(el('b', { className: 'bad', textContent: 'KILL SWITCH ON: buying is stopped' }));
    if (br.error) bp.append(el('b', { className: 'bad', textContent: br.error }));
    const body = document.querySelector('#dep-orders tbody');
    body.textContent = '';
    for (const o of d.orders) {
      const tr = el('tr');
      const kind = o.kind.type === 'market' ? 'market' : `${o.kind.type} ${o.kind.limit ?? o.kind.stop}`;
      for (const [t, c] of [[o.id], [o.side, o.side], [o.symbol], [kind], [fmtNum(o.qty, 4)], [fmtNum(o.filled_qty, 4)], [o.filled_qty ? fmtNum(o.avg_price, 4) : ''], [o.state.replace('_', ' '), 'st-' + o.state], [o.message || '']]) tr.append(el('td', { textContent: t, className: c || '' }));
      body.append(tr);
    }
    if (!d.orders.length) { const tr = el('tr'); tr.append(el('td', { colSpan: 9, className: 'muted', textContent: 'No orders yet.' })); body.append(tr); }
  }

  const pos = document.querySelector('#dep-positions tbody');
  pos.textContent = '';
  for (const p of d.positions) {
    const tr = el('tr');
    // An option shows its contract, how long it has left, and contracts instead of shares.
    const name = p.contract ? `${symbolLabel(p.symbol)} · ${fmtNum(p.contract.days_left, 0)}d left` : p.symbol;
    const held = p.contract ? `${fmtNum(p.shares, 0)} ct` : fmtNum(p.shares, 4);
    for (const [t, c] of [[name], [held], [fmtNum(p.avg_cost, 4)], [fmtNum(p.last_price, 4)], [fmtNum(p.value)], [fmtNum(p.unrealized_pnl), p.unrealized_pnl > 0 ? 'buy' : p.unrealized_pnl < 0 ? 'sell' : '']]) tr.append(el('td', { textContent: t, className: c || '' }));
    pos.append(tr);
  }
  if (!d.positions.length) { const tr = el('tr'); tr.append(el('td', { colSpan: 6, className: 'muted', textContent: 'flat' })); pos.append(tr); }

  const procs = document.querySelector('#dep-procs tbody');
  procs.textContent = '';
  for (const p of d.processes) {
    const tr = el('tr');
    const stateCell = el('td');
    stateCell.append(el('i', { style: `display:inline-block;width:9px;height:9px;border-radius:2px;margin-right:6px;background:${colorFor(p.state)}` }), document.createTextNode(p.state));
    tr.append(el('td', { textContent: p.name }), stateCell, el('td', { textContent: p.wakes_every_bar ? 'every bar' : `every ${p.wake_every_bars} bar${p.wake_every_bars === 1 ? '' : 's'}` }));
    procs.append(tr);
  }

  if (change.first || change.newBars) {
    const data = {
      symbol: s.symbols[0], identity: `${cur.id}:${s.symbols[0]}`, offset: cur.offset, labels: cur.labels, close: cur.close, equity: cur.equity, drawdown: cur.drawdown,
      buyHold: cur.firstClose ? cur.close.map((c) => (s.initial_cash / cur.firstClose) * c) : cur.close.map(() => s.initial_cash), trades: cur.trades,
    };
    showCharts('lv', { price: 'lv-price', equity: 'lv-equity', dd: 'lv-dd' }, data);
    drawStrips($('lv-strip'), cur.timelines, cur.labels);
  } else if (change.newTrades) {
    // a manual flatten can add trades without a new bar
    const price = state.charts.lvprice;
    if (price) showCharts('lv', { price: 'lv-price', equity: 'lv-equity', dd: 'lv-dd' }, {
      symbol: s.symbols[0], identity: `${cur.id}:${s.symbols[0]}`, offset: cur.offset, labels: cur.labels, close: cur.close, equity: cur.equity, drawdown: cur.drawdown,
      buyHold: cur.firstClose ? cur.close.map((c) => (s.initial_cash / cur.firstClose) * c) : cur.close.map(() => s.initial_cash), trades: cur.trades,
    });
  }
  if (change.first || change.newEvents || change.filterChanged) renderActivity();
  if (change.first || change.newTrades) renderTrades();
}

const EVENT_GROUPS = {
  fill: 'fill', order: 'fill', cancel: 'control', state: 'state', risk: 'alert', error: 'alert', warning: 'alert', feed: 'alert',
  deployed: 'control', started: 'control', paused: 'control', resumed: 'control', stopped: 'control', finished: 'control', flatten: 'control', limits: 'control', restored: 'control',
};
const EVENT_ICONS = { order: '◆', state: '→', risk: '⚠', warning: '⚠', error: '✖', feed: '⚡', log: '…', fill: '●' };

function renderActivity() {
  const ul = $('activity');
  ul.textContent = '';
  const f = live.filter;
  let shown = 0;
  for (let i = live.cur.events.length - 1; i >= 0 && shown < 300; i--) {
    const e = live.cur.events[i];
    const group = EVENT_GROUPS[e.kind] || 'other';
    if (f !== 'all' && group !== f) continue;
    const side = e.kind === 'fill' && e.data ? e.data.side : '';
    const li = el('li', { className: `k-${e.kind} ${side}` });
    const icon = e.kind === 'fill' ? (side === 'buy' ? '▲' : '▼') : EVENT_ICONS[e.kind] || '●';
    li.append(el('span', { className: 'ts', textContent: new Date(e.ts_ms).toLocaleTimeString([], { hour12: false }) }), el('span', { className: 'ic', textContent: icon }), el('span', { className: 'msg', textContent: e.message }));
    ul.append(li);
    shown++;
  }
  if (!shown) ul.append(el('li', { className: 'empty', textContent: 'Nothing here yet.' }));
}

function renderTrades() {
  const body = document.querySelector('#dep-trades tbody');
  body.textContent = '';
  const trades = live.cur.trades;
  for (let i = trades.length - 1; i >= 0 && body.children.length < 2000; i--) {
    const t = trades[i];
    const tr = el('tr');
    for (const [text, cls] of [[String(t.bar)], [t.label], [parseOption(t.symbol) ? `${t.side} ${symbolLabel(t.symbol)}` : t.side, t.side], [fmtNum(t.shares, 4)], [fmtNum(t.price, 4)], [t.process], [t.state], [t.pnl === null ? '' : fmtNum(t.pnl), gain(t.pnl)], [t.reason || '']]) tr.append(el('td', { textContent: text, className: cls || '' }));
    body.append(tr);
  }
  if (!trades.length) { const tr = el('tr'); tr.append(el('td', { colSpan: 9, className: 'muted', textContent: 'No trades yet.' })); body.append(tr); }
}

// ---- live: controls -----------------------------------------------------------

function choose({ title, text, options }) {
  return new Promise((resolve) => {
    $('choice-title').textContent = title;
    $('choice-text').textContent = text;
    const box = $('choice-buttons');
    box.textContent = '';
    const done = (v) => { $('choice-modal').hidden = true; resolve(v); };
    for (const o of options) {
      const b = el('button', { className: 'btn ' + (o.cls || ''), textContent: o.label });
      b.addEventListener('click', () => done(o.id));
      box.append(b);
    }
    const cancel = el('button', { className: 'btn', textContent: 'Cancel' });
    cancel.addEventListener('click', () => done(null));
    box.append(cancel);
    $('choice-modal').hidden = false;
    $('choice-modal').dataset.cancel = '1';
    $('choice-modal').onclick = (ev) => { if (ev.target === $('choice-modal')) done(null); };
    live.cancelChoice = () => done(null);
  });
}

async function depAction(action, body = {}) {
  try {
    await api('POST', `/api/live/${encodeURIComponent(live.selected)}/${action}`, body);
  } catch (e) {
    say(e.message, 'err');
  }
  await liveRefresh().catch(() => {});
}

async function onStop() {
  const choice = await choose({
    title: 'Stop this deployment?',
    text: 'A stopped deployment is final: it cannot be resumed (deploy again instead). Open positions can be closed first.',
    options: [{ id: 'flatten', label: 'Stop and close positions', cls: 'danger' }, { id: 'keep', label: 'Stop, keep positions open' }],
  });
  if (choice) await depAction('stop', { flatten: choice === 'flatten' });
}

async function onFlatten() {
  const ok = await choose({ title: 'Close all positions?', text: 'Sells every open position at the latest price. The strategy keeps running and may open new positions.', options: [{ id: 'yes', label: 'Flatten now', cls: 'danger' }] });
  if (ok) await depAction('flatten');
}

async function onDelete() {
  const ok = await choose({ title: 'Delete this deployment?', text: 'Its history, trades and activity log are removed from the server. This cannot be undone.', options: [{ id: 'yes', label: 'Delete', cls: 'danger' }] });
  if (!ok) return;
  try {
    await api('DELETE', '/api/live/' + encodeURIComponent(live.selected));
    live.selected = null;
    live.cur = null;
    showDetail(false);
    await refreshList();
  } catch (e) {
    say(e.message, 'err');
  }
}

function openLimits() {
  const l = live.last && live.last.limits;
  $('lm-dd').value = l && l.max_drawdown_pct ? l.max_drawdown_pct : '';
  $('lm-pos').value = l && l.max_position_value ? l.max_position_value : '';
  $('lm-error').hidden = true;
  $('limits-modal').hidden = false;
}

async function saveLimits(ev) {
  ev.preventDefault();
  const num = (id) => ($(id).value.trim() === '' ? null : Number($(id).value));
  try {
    await api('PUT', `/api/live/${encodeURIComponent(live.selected)}/limits`, { max_drawdown_pct: num('lm-dd'), max_position_value: num('lm-pos') });
    $('limits-modal').hidden = true;
    await liveRefresh();
  } catch (e) {
    $('lm-error').hidden = false;
    $('lm-error').textContent = e.message;
  }
}

async function openDeployedSource() {
  if (!confirmDiscard()) return;
  try {
    const r = await api('GET', `/api/live/${encodeURIComponent(live.selected)}/source`);
    state.loading = true;
    editor.setValue(r.source);
    state.loading = false;
    state.file = null;
    state.machine = r.machine || null;
    $('machine-select').dataset.key = '';
    $('file-name').textContent = `snapshot of “${live.last ? live.last.summary.name : 'deployment'}” (unsaved)`;
    state.testsFile = null;
    $('tests-text').value = '';
    setDirty(true);
    setView('editor');
    analyze();
  } catch (e) {
    say(e.message, 'err');
  }
}

// ---- live: deploy dialog --------------------------------------------------------

function selectedConnection() {
  const name = $('dp-exec').value;
  return live.brokers.list.find((c) => c.name === name) || null;
}

function fillExecOptions() {
  const sel = $('dp-exec');
  const prev = sel.value;
  sel.textContent = '';
  sel.append(el('option', { value: '', textContent: 'Practice account (no real money)' }));
  for (const c of live.brokers.list) {
    const o = el('option', { value: c.name, textContent: `${c.name} (${c.environment || 'invalid'})${c.ready ? '' : ' - not ready'}` });
    o.disabled = !c.ready;
    sel.append(o);
  }
  sel.value = [...sel.options].some((o) => o.value === prev && !o.disabled) ? prev : '';
}

function updateExecFields() {
  const c = selectedConnection();
  $('dp-exec-broker').hidden = !c;
  $('dp-cash-wrap').hidden = !!c;
  $('dp-fee-wrap').hidden = $('dp-slippage-wrap').hidden = !!c;
  const conf = $('dp-confirm-wrap');
  conf.hidden = !(c && c.environment === 'live');
  if (c) {
    $('dp-confirm-label').textContent = `This trades REAL MONEY. Type “${c.name}” to confirm:`;
    const lim = c.limits || {};
    $('dp-exec-note').textContent = `Connection limits: ${lim.max_order_value ? 'order ≤ ' + fmtMoney(lim.max_order_value) : 'no order limit'}, ${lim.max_position_value ? 'position ≤ ' + fmtMoney(lim.max_position_value) : 'no position limit'}${lim.max_orders ? ', ≤ ' + lim.max_orders + ' orders' : ''}. Your values can only tighten them. The deployment starts from the account's current equity; it manages only what it buys itself.`;
  }
  $('dp-disclaimer').textContent = !c
    ? 'Paper trading: orders are simulated against the feed and never reach a broker. The strategy runs in the preview simulator, which may differ from the C++ runtime.'
    : (c.environment === 'live'
      ? 'Orders will be sent to a real brokerage account. Limits are enforced by the server, but the strategy itself is software you wrote: test it on a paper connection first, start with tiny limits, and watch it.'
      : 'Orders will be sent to the brokerage\'s paper/sandbox environment. Prices, fills and behaviour can still differ from live trading.');
}

function updateDeployFields() {
  fillExecOptions();
  updateExecFields();
  const kind = $('dp-feed').value;
  const synthetic = kind !== 'data' && kind !== 'broker';
  $('dp-symbol-wrap').hidden = !synthetic;
  $('dp-symbols-wrap').hidden = synthetic;
  $('dp-tick-wrap').hidden = !synthetic;
  $('dp-interval-wrap').hidden = synthetic;
  $('dp-gen').hidden = !synthetic;
  $('dp-bars-wrap').hidden = kind !== 'replay';
  $('dp-csv-wrap').hidden = kind !== 'replay';
  $('dp-barsize-wrap').hidden = !synthetic;
  const note = $('dp-feed-note');
  $('dp-provider-wrap').hidden = kind !== 'data';
  $('dp-datasize-wrap').hidden = kind !== 'data';
  $('dp-minstep-wrap').hidden = true;
  $('dp-reconnect-wrap').hidden = true;
  $('dp-interval').min = kind === 'broker' ? '0.25' : '5';
  $('dp-interval').step = kind === 'broker' ? 'any' : '1';
  if (kind === 'broker') {
    $('dp-symbols-wrap').hidden = false;
    $('dp-interval-wrap').hidden = false;
    note.textContent = 'Reads the latest price from the brokerage account above (or the first ready one) every few seconds. Each reading is one bar.';
  } else if (kind === 'simulated') note.textContent = 'An endless stream of made-up prices, one bar every second. Good for watching how a strategy behaves.';
  else if (kind === 'replay') note.textContent = 'Plays a past or made-up market at speed and stops at the end. To replay your own history, paste it under More options.';
  else updateDataFields();
}

/** The value of the bar-size picker that chooses the provider's stream. */
const STREAM = 'stream';

/** The provider and bar-size pickers of the market-data feed. */
function updateDataFields() {
  const providers = (live.meta && live.meta.data_providers) || [];
  const sel = $('dp-provider');
  const keep = sel.value;
  sel.textContent = '';
  for (const p of providers) sel.append(el('option', { value: p.name, textContent: p.name + (p.ready ? '' : ' (not ready)') }));
  if (providers.some((p) => p.name === keep)) sel.value = keep;
  const p = providers.find((x) => x.name === sel.value);
  const size = $('dp-datasize');
  const keepSize = size.value;
  size.textContent = '';
  if (!p || p.quotes) size.append(el('option', { value: '', textContent: 'Latest quote at each poll' }));
  for (const b of (p && p.history ? p.bar_sizes : [])) size.append(el('option', { value: b, textContent: `Finished ${b} bars` }));
  if (p && p.streaming) size.append(el('option', { value: STREAM, textContent: 'Each price as it arrives (stream)' }));
  if ([...size.options].some((o) => o.value === keepSize)) size.value = keepSize;
  const streaming = size.value === STREAM;
  $('dp-interval-wrap').hidden = streaming;
  $('dp-minstep-wrap').hidden = !streaming;
  $('dp-reconnect-wrap').hidden = !streaming;
  const note = $('dp-feed-note');
  if (!p) note.textContent = 'Real prices need a market-data connection. Add one in Settings, Market data.';
  else if (!p.ready) note.textContent = `${p.name} is not ready: ${p.error || 'enter its key in Settings, Market data'}. The deployment will be refused.`;
  else if (streaming) note.textContent = `Keeps a connection open to ${p.name} and runs the strategy on each price as it arrives. Processes that listen wake on every price; \`every 50 ms\` means 50 ms of real time.`;
  else if (size.value) note.textContent = `Asks ${p.name} once per interval and applies each ${size.value} bar once it has finished. Other sizes can be typed into the mapping or built from smaller ones.`;
  else note.textContent = `Polls the latest price from ${p.name} once per interval. Bars are the polled prices.`;
}

async function openDeploy() {
  if (!editor) return;
  const a = state.analysis;
  if (!a || !a.ok) { say('Fix the syntax error before deploying.', 'err'); return; }
  const errors = (a.diagnostics || []).filter((d) => d.severity === 'error');
  if (errors.length) { say(`Fix ${errors.length} error(s) before deploying: ${errors[0].message}`, 'err'); return; }
  try { await refreshList(); await refreshBrokers(); await refreshData(); } catch { /* the dialog still works */ }
  const base = state.file ? baseName(state.file) : 'strategy';
  $('dp-name').value = base + (state.machine ? ` · ${state.machine}` : '');
  $('dp-source').textContent = `${state.file || 'unsaved buffer'}${state.machine ? ' · machine ' + state.machine : ''}${state.dirty ? ' (includes unsaved changes)' : ''}`;
  renderParams(a.params || [], 'dp-params');
  $('dp-error').hidden = true;
  updateDeployFields();
  $('deploy-modal').hidden = false;
  $('dp-name').focus();
}

function deployFeed() {
  const kind = $('dp-feed').value;
  const generator = {
    kind: $('dp-gen-kind').value,
    seed: Number($('dp-seed').value),
    start: Number($('dp-start-price').value),
    vol: Number($('dp-vol').value) / 100,
    period: Number($('dp-period').value),
  };
  const tick_ms = Math.round(Number($('dp-tick').value) * 1000);
  const symbol = $('dp-symbol').value.trim() || 'TEST';
  if (kind === 'simulated') return { kind, symbol, generator, tick_ms };
  if (kind === 'replay') {
    const csv = $('dp-csv').value.trim();
    const data = csv ? { source: 'csv', csv } : { source: 'generate', generator: { ...generator, bars: Number($('dp-bars').value) } };
    return { kind, symbol, data, tick_ms };
  }
  const symbols = $('dp-symbols').value.split(',').map((x) => x.trim()).filter(Boolean);
  if (kind === 'broker') {
    const c = selectedConnection() || live.brokers.list.find((x) => x.ready);
    return { kind, broker: c ? c.name : '', symbols, tick_ms: Math.round(Number($('dp-interval').value) * 1000) };
  }
  if ($('dp-datasize').value === STREAM) {
    return { kind: 'stream', provider: $('dp-provider').value, symbols, min_step_ms: Number($('dp-minstep').value), reconnect_ms: Number($('dp-reconnect').value) };
  }
  const feed = { kind, provider: $('dp-provider').value, symbols, interval_secs: Number($('dp-interval').value) };
  if ($('dp-datasize').value) feed.bar_size = $('dp-datasize').value;
  return feed;
}

async function submitDeploy(ev) {
  ev.preventDefault();
  const num = (id) => ($(id).value.trim() === '' ? null : Number($(id).value));
  const feed = deployFeed();
  const body = {
    name: $('dp-name').value,
    source: editor.getValue(),
    strategy_file: state.file,
    machine: state.machine,
    params: readParams('dp-params'),
    feed,
    initial_cash: Number($('dp-cash').value),
    fee_bps: optionalNumber('dp-fee'),
    slippage_bps: optionalNumber('dp-slippage'),
    max_position_value: num('dp-maxpos'),
    max_drawdown_pct: num('dp-maxdd'),
    start: $('dp-start').value === '1',
  };
  if (feed.kind === 'simulated' || feed.kind === 'replay') body.bar_seconds = Number($('dp-barsecs').value);
  const conn = selectedConnection();
  if (conn) {
    body.execution = { kind: 'broker', broker: conn.name, limits: { max_order_value: num('dp-lim-order'), max_position_value: num('dp-lim-pos'), max_orders: num('dp-lim-n') } };
    if (conn.environment === 'live') body.execution.confirm = $('dp-confirm').value.trim();
  }
  $('dp-submit').disabled = true;
  try {
    const s = await api('POST', '/api/live', body);
    $('deploy-modal').hidden = true;
    live.selected = s.id;
    live.cur = null;
    setView('live');
    await selectDeployment(s.id);
    say(`Deployed “${s.name}”`, 'ok');
  } catch (e) {
    $('dp-error').hidden = false;
    $('dp-error').textContent = e.message;
  } finally {
    $('dp-submit').disabled = false;
  }
}

// ---- wiring ------------------------------------------------------------------

function wire() {
  document.querySelectorAll('.tab').forEach((t) => t.addEventListener('click', () => switchTab(t.dataset.tab)));
  $('btn-save').addEventListener('click', () => saveFile());
  $('btn-new').addEventListener('click', () => createFile(NEW_TEMPLATE));
  $('btn-compile').addEventListener('click', compile);
  $('pane-code').addEventListener('click', () => showPane('code'));
  $('pane-results').addEventListener('click', () => showPane('results'));
  $('btn-run').addEventListener('click', runBacktest);
  $('btn-run2').addEventListener('click', runBacktest);
  $('btn-tests').addEventListener('click', () => runTests(true));
  $('btn-run-tests').addEventListener('click', () => runTests(true));
  $('btn-golden').addEventListener('click', addGoldenTest);
  $('bt-news').addEventListener('focus', loadNewsProviders);
  loadNewsProviders();
  $('btn-test-template').addEventListener('click', () => {
    $('tests-text').value = fmtJson(TEST_TEMPLATE);
    state.testsDirty = true;
  });
  $('tests-text').addEventListener('input', () => { state.testsDirty = true; });
  $('machine-select').addEventListener('change', (ev) => {
    state.machine = ev.target.value;
    state.lastMermaid = '';
    analyze();
  });
  $('data-kind').addEventListener('change', (ev) => showDataFields(ev.target.value));
  $('hist-provider').addEventListener('change', loadHistoryProviders);
  $('hist-mode').addEventListener('change', () => showDataFields($('data-kind').value));
  showDataFields($('data-kind').value);
  $('csv-file').addEventListener('change', async (ev) => {
    const file = ev.target.files[0];
    if (file) $('csv-text').value = await file.text();
  });
  $('view-editor').addEventListener('click', () => setView('editor'));
  $('view-live').addEventListener('click', () => setView('live'));
  $('view-options').addEventListener('click', () => setView('options'));
  $('btn-deploy').addEventListener('click', openDeploy);
  $('view-cluster').addEventListener('click', () => setView('cluster'));
  $('btn-cluster-deploy').addEventListener('click', openClusterDeploy);
  $('view-settings').addEventListener('click', () => setView('settings'));
  $('set-export').addEventListener('click', exportSettings);
  $('set-import').addEventListener('click', () => $('set-import-file').click());
  $('set-import-file').addEventListener('change', (e) => { importSettings(e.target.files[0]); e.target.value = ''; });
  $('conn-form').addEventListener('submit', saveConnection);
  $('cn-type').addEventListener('change', renderConnectionFields);
  $('conn-form').addEventListener('input', databaseNote);
  $('cn-test').addEventListener('click', testConnection);
  $('cn-cancel').addEventListener('click', () => { $('conn-modal').hidden = true; });
  $('ds-form').addEventListener('submit', (ev) => connectDataService(ev));
  $('ds-close').addEventListener('click', () => closeDataService());
  $('ai-conn-form').addEventListener('submit', saveAiConnection);
  $('aic-provider').addEventListener('change', () => { renderAiConnectionFields(); aiKeyHelp(); });
  $('aic-key').addEventListener('input', aiKeyHelp);
  $('aic-clear').addEventListener('change', () => { $('aic-key').disabled = $('aic-clear').checked; if ($('aic-clear').checked) $('aic-key').value = ''; aiKeyHelp(); });
  $('aic-test').addEventListener('click', testAiConnection);
  $('aic-cancel').addEventListener('click', () => { $('aic-key').value = ''; $('ai-conn-modal').hidden = true; });
  $('ai-prov-form').addEventListener('submit', saveAiProvider);
  $('aip-from').addEventListener('change', aiProviderFrom);
  $('aip-cancel').addEventListener('click', () => { $('ai-prov-modal').hidden = true; });
  $('cluster-form').addEventListener('submit', submitClusterDeploy);
  $('cluster-perf-close').addEventListener('click', () => { cluster.perfOpen = null; $('cluster-perf-wrap').hidden = true; });
  $('cluster-perf-csv').addEventListener('click', () => {
    const p = cluster.perfCsv;
    if (!p) return;
    const a = el('a', { href: URL.createObjectURL(new Blob([perfCsv(p)], { type: 'text/csv' })), download: `bot-${p.run}-trades.csv` });
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 1000);
  });
  $('cluster-log-close').addEventListener('click', () => { cluster.logBot = null; refreshBotLog().catch(() => {}); });
  $('cl-cancel').addEventListener('click', () => { $('cluster-modal').hidden = true; if (live.view === 'cluster') refreshCluster().catch(() => {}); });
  $('live-new').addEventListener('click', () => { setView('editor'); openDeploy(); });
  $('dp-feed').addEventListener('change', updateDeployFields);
  $('dp-provider').addEventListener('change', updateDataFields);
  $('dp-datasize').addEventListener('change', updateDataFields);
  document.querySelectorAll('details.menu').forEach((m) => {
    m.addEventListener('toggle', () => { if (m.open) closeMenus(m); });
    m.querySelector('.menu-items').addEventListener('click', () => { m.open = false; });
  });
  document.addEventListener('click', (ev) => { if (!ev.target.closest('details.menu')) closeMenus(); });
  // A wrong value inside a folded part must be visible, or the form seems to do nothing.
  document.addEventListener('invalid', (ev) => { for (let n = ev.target.closest('details'); n; n = n.parentElement.closest('details')) n.open = true; }, true);
  $('ai-connect').addEventListener('click', () => goSettings(AI_SECTION));
  $('hist-connect').addEventListener('click', () => goSettings(DATA_SECTION));
  $('pp-connect').addEventListener('click', () => goSettings(DATA_SECTION));
  $('live-connections').addEventListener('click', () => goSettings(settingsUi.data && settingsSection('brokers') ? 'brokers' : DATA_SECTION));
  $('show-start').addEventListener('click', () => { startUi.hidden = false; saveStart(); setView('editor'); refreshStart(); switchTab('start'); });
  $('start-hide').addEventListener('click', () => { startUi.hidden = true; saveStart(); renderStart(); switchTab('backtest'); });
  $('data-add').addEventListener('click', () => openMapping(null));
  $('data-import').addEventListener('click', openImport);
  $('data-where').addEventListener('change', () => {
    localStorage.setItem(DATA_WHERE_KEY, $('data-where').value);
    refreshData().catch((e) => say(e.message, 'err'));
  });
  $('dm-file').addEventListener('change', () => loadImportFile().catch((e) => say(e.message, 'err')));
  $('dm-form').addEventListener('submit', saveMapping);
  $('dm-close').addEventListener('click', () => { $('dm-modal').hidden = true; });
  $('dp-exec').addEventListener('change', () => { updateExecFields(); if ($('dp-feed').value === 'broker') updateDeployFields(); });
  $('kill-toggle').addEventListener('click', toggleKill);
  $('emergency').addEventListener('click', emergencyStop);
  $('bt-run').addEventListener('click', runBrokerTest);
  $('bt-close').addEventListener('click', () => { $('bt-modal').hidden = true; });
  $('dep-cancel-orders').addEventListener('click', () => depAction('cancel-orders'));
  $('deploy-form').addEventListener('submit', submitDeploy);
  $('dp-cancel').addEventListener('click', () => { $('deploy-modal').hidden = true; });
  $('limits-form').addEventListener('submit', saveLimits);
  $('lm-cancel').addEventListener('click', () => { $('limits-modal').hidden = true; });
  $('dep-pause').addEventListener('click', () => depAction('pause'));
  $('dep-resume').addEventListener('click', () => depAction('resume'));
  $('dep-flatten').addEventListener('click', onFlatten);
  $('dep-stop').addEventListener('click', onStop);
  $('dep-delete').addEventListener('click', onDelete);
  $('dep-limits').addEventListener('click', openLimits);
  $('dep-source').addEventListener('click', openDeployedSource);
  document.querySelectorAll('#act-filter .chip').forEach((c) => c.addEventListener('click', () => {
    live.filter = c.dataset.f;
    document.querySelectorAll('#act-filter .chip').forEach((x) => x.classList.toggle('active', x === c));
    if (live.cur) renderActivity();
  }));
  $('chat-send').addEventListener('click', () => chatSend($('chat-input').value));
  $('chat-input').addEventListener('keydown', (ev) => {
    if (ev.key === 'Enter' && !ev.shiftKey && !ev.isComposing) { ev.preventDefault(); chatSend($('chat-input').value); }
  });
  document.querySelectorAll('#chat-chips .chip').forEach((c) => c.addEventListener('click', () => chatSend(c.dataset.say)));
  $('chat-new').addEventListener('click', () => {
    if (state.chat.busy) return;
    state.chat.messages = [];
    saveChat();
    $('chat-log').textContent = '';
    chatEmptyNote();
  });
  chatRestore();
  window.addEventListener('beforeunload', (ev) => {
    if (state.dirty || state.testsDirty) { ev.preventDefault(); ev.returnValue = ''; }
  });
  document.addEventListener('keydown', (ev) => {
    if ((ev.ctrlKey || ev.metaKey) && ev.key === 's') { ev.preventDefault(); saveFile(); }
    if (ev.key === 'Escape') {
      closeMenus();
      if (!$('modal').hidden) $('modal-cancel').click();
      if (!$('deploy-modal').hidden) $('dp-cancel').click();
      if (!$('limits-modal').hidden) $('lm-cancel').click();
      if (!$('bt-modal').hidden) $('bt-close').click();
      if (!$('cluster-modal').hidden) $('cl-cancel').click();
      if (!$('conn-modal').hidden) $('cn-cancel').click();
      if (!$('ds-modal').hidden) $('ds-close').click();
      if (!$('ai-conn-modal').hidden) $('aic-cancel').click();
      if (!$('ai-prov-modal').hidden) $('aip-cancel').click();
      if (!$('choice-modal').hidden && live.cancelChoice) live.cancelChoice();
    }
  });
}

async function main() {
  window.mermaid.initialize({
    startOnLoad: false,
    securityLevel: 'strict',
    theme: 'base',
    themeVariables: {
      darkMode: true,
      background: '#0f0d0c',
      fontFamily: 'system-ui, -apple-system, "Segoe UI", Roboto, sans-serif',
      fontSize: '13px',
      primaryColor: '#241b15',
      primaryTextColor: '#ece6e0',
      primaryBorderColor: '#a9531a',
      lineColor: '#bba99b',
      secondaryColor: '#1d1916',
      tertiaryColor: '#171311',
      clusterBkg: '#171311',
      clusterBorder: '#3a312b',
      edgeLabelBackground: '#171311',
      titleColor: '#9c9087',
    },
    flowchart: { htmlLabels: true, curve: 'basis', useMaxWidth: true, nodeSpacing: 36, rankSpacing: 42 },
  });
  wire();
  await bootEditor();
  await loadFiles();
  loadAiStatus();
  refreshStart();
  if (!startUi.hidden && !startUi.done.backtest) switchTab('start', false);
  loadSettings().catch(() => {});
  refreshList().catch(() => {});
  initCluster().then(() => { if (cluster.configured) refreshCluster().catch(() => {}); });
  setInterval(() => { if (live.view !== 'live' && !document.hidden) refreshList().catch(() => {}); }, 5000);
  // An example that trades on the default prices, so a first backtest shows something.
  const first = state.files.find((f) => f.name === 'momentum.sm') || state.files.find((f) => f.kind === 'strategy');
  if (first) await openFile(first.name);
  else say('Create a strategy with “New”.');
}

main().catch((e) => say('Startup failed: ' + e.message, 'err'));
