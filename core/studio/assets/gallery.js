// One-click services: the buttons for well-known AI services, brokers, data providers and
// databases in Settings, and the guide their forms show. The list and the setup files come from the server
// (/api/gallery). A button only fills in a form: nothing is a connection until it is saved.
'use strict';

const gallery = { entries: [], all: false };

/** How many buttons a group shows before "Show all". */
const GALLERY_FIRST = 8;

async function loadGallery() {
  if (!gallery.entries.length) gallery.entries = (await api('GET', '/api/gallery')).entries;
}

/** The connection a setup file describes: its name, type and values. */
function galleryStart(entry) {
  const setup = entry.setup;
  if (entry.group === 'database') {
    const c = setup.sections.database.connections[0];
    return { entry, name: c.name, type: c.type, values: c.values };
  }
  const { name, body } = setup.configs.find((c) => c.kind === (entry.group === 'ai' ? 'inference_connection' : 'brokers'));
  if (entry.group === 'ai') return { entry, name, type: body.provider, values: body };
  // An account's keys come from the person, not from this server's environment.
  const values = Object.fromEntries(Object.entries(body.values).filter(([, v]) => v === null || typeof v !== 'object'));
  return { entry, name, type: body.type, values };
}

/** The connection already saved under the name a button would use. */
function galleryExisting(entry) {
  if (entry.group === 'data') return (live.data || []).find((p) => p.name === entry.setup.configs[0].name);
  const { name } = galleryStart(entry);
  if (entry.group === 'ai') return aiUi.connections.find((v) => v.config.name === name);
  const s = settingsUi.data.sections[entry.group === 'broker' ? 'brokers' : 'database'];
  return s && s.connections.find((c) => c.name === name);
}

/** A service's logo in a square tile, or its first letter if there is no logo. */
function serviceMark(name, logo) {
  const mark = logo
    ? el('span', { className: 'svc-logo' }, el('img', { src: '/gallery/' + logo, alt: '' }))
    : el('span', { className: 'svc-letter', textContent: name[0] });
  mark.setAttribute('aria-hidden', 'true');
  return mark;
}

/** The line that goes with every list of logos. */
const ownersNote = () => el('p', { className: 'hint svc-owners', textContent: 'Names and logos belong to their owners. EZTrading is not affiliated with them or endorsed by them.' });

/** A button for each service of a group, or of a list of entries. A long list starts with its first few. */
function galleryButtons(which) {
  const grid = el('div', { className: 'svc-grid' });
  const entries = Array.isArray(which) ? which : gallery.entries.filter((e) => e.group === which);
  // One more button than fits is no longer than the "Show all" that would stand for it.
  const long = entries.length > GALLERY_FIRST + 2;
  entries.forEach((entry, n) => {
    const b = el('button', { type: 'button', className: 'svc' }, serviceMark(entry.name, entry.logo),
      el('span', { className: 'svc-name' }, el('b', { textContent: entry.name }), el('small', { textContent: entry.about })));
    const existing = galleryExisting(entry);
    if (existing) b.append(existing.ready === false ? el('span', { className: 'badge', textContent: 'needs a key' }) : el('span', { className: 'badge set', textContent: 'added' }));
    b.addEventListener('click', async () => {
      b.disabled = true;
      try { await openGalleryEntry(entry); } catch (e) { say(`Cannot set up ${entry.name}: ${e.message}`, 'err'); } finally { b.disabled = false; }
    });
    b.hidden = long && !gallery.all && n >= GALLERY_FIRST;
    grid.append(b);
  });
  if (!long || gallery.all) return el('div', {}, grid, ownersNote());
  const more = el('button', { type: 'button', className: 'btn svc-all', textContent: `Show all ${entries.length}` });
  more.addEventListener('click', () => {
    gallery.all = true;
    const hidden = [...grid.children].filter((b) => b.hidden);
    hidden.forEach((b) => { b.hidden = false; });
    more.remove();
    hidden[0].focus();
  });
  return el('div', {}, grid, more, ownersNote());
}

function sameJson(a, b) {
  if (a === b) return true;
  if (!a || !b || typeof a !== 'object' || typeof b !== 'object' || Array.isArray(a) !== Array.isArray(b)) return false;
  const keys = Object.keys(a);
  return keys.length === Object.keys(b).length && keys.every((k) => k in b && sameJson(a[k], b[k]));
}

/**
 * Loads the part of a setup file that says how to talk to the service, and returns the name it
 * is kept under. One the person already has is used if it is the same, and never replaced: if
 * theirs differs, this one is kept next to it under another name.
 */
async function loadGalleryMapping(entry) {
  const ai = entry.group === 'ai';
  const record = entry.setup.configs.find((c) => c.kind === (ai ? 'inference_provider' : 'broker_mapping'));
  const at = ai ? '/api/inference/providers/' : '/api/brokers/mappings/';
  const field = ai ? 'name' : 'api';
  for (let n = 1; n < 20; n++) {
    const name = n === 1 ? record.name : `${record.name}-${n}`;
    const body = { ...record.body, [field]: name };
    let got = null;
    try { got = await api('GET', at + encodeURIComponent(name)); } catch (e) { if (e.status !== 404) throw e; }
    if (got && sameJson(ai ? got.mapping : got, body)) return name;
    if (got) continue;
    const r = await api('POST', ai ? '/api/inference/import' : '/api/brokers/import', { ...entry.setup, configs: [{ ...record, name, body }] });
    if (r.errors && r.errors.length) throw new Error(r.errors.join(' '));
    return name;
  }
  throw new Error('there are too many providers with this name already');
}

async function openGalleryEntry(entry) {
  if (entry.group === 'data') { openDataService(entry); return; }
  const start = galleryStart(entry);
  const existing = galleryExisting(entry);
  if (!existing && entry.group !== 'database') {
    start.type = await loadGalleryMapping(entry);
    if (entry.group === 'ai') await loadAi(); else await loadSettings();
  }
  if (entry.group === 'ai') openAiConnection(existing || null, start.type, start);
  else openConnection(settingsSection(entry.group === 'broker' ? 'brokers' : 'database'), existing || null, start);
}

/** Shows a service's steps at the top of its form (or clears them for any other connection). */
function renderGuide(box, start) {
  box.textContent = '';
  box.hidden = !start;
  if (!start) return;
  const { entry } = start;
  const steps = el('ol');
  for (const s of entry.steps) steps.append(el('li', { textContent: s }));
  box.append(steps);
  if (entry.page) box.append(el('a', { className: 'btn', href: entry.page.url, target: '_blank', rel: 'noopener noreferrer', textContent: entry.page.label + ' ↗' }));
  if (entry.note) box.append(el('p', { className: 'hint', textContent: entry.note }));
  // The file that was loaded, for anyone who wants to see it. It never holds a key.
  const file = el('details', { className: 'more' }, el('summary', { textContent: 'See the setup file' }),
    el('pre', { textContent: JSON.stringify(entry.setup, null, 2) }));
  box.append(file);
}

// ---- market-data services ---------------------------------------------------

let dataService = null;

/** The form of a market-data service: its steps, a box for each key, and a symbol to check with. */
function openDataService(entry) {
  const existing = galleryExisting(entry);
  // One the cluster's admin shared works with the admin's key, which nobody else can change.
  const theirs = !!existing && dataOnCluster() && !existing.mine;
  const keys = theirs ? [] : entry.setup.configs[0].body.keys || [];
  dataService = { entry, keys: [] };
  $('ds-title').textContent = `Connect ${entry.name}`;
  renderGuide($('ds-guide'), { entry });
  const box = $('ds-fields');
  box.textContent = '';
  for (const k of keys) {
    const saved = existing && (existing.keys.find((x) => x.name === k.name) || {}).origin;
    const input = el('input', { id: 'ds-key-' + k.name, type: 'password', autocomplete: 'new-password', spellcheck: false, required: !saved, placeholder: saved ? 'saved; type to replace' : '' });
    dataService.keys.push({ name: k.name, input });
    box.append(el('div', { className: 'set-field' }, el('label', { className: 'fl', htmlFor: input.id, textContent: k.label || k.name }),
      el('div', { className: 'fi' }, input), el('div', { className: 'fh', textContent: k.help || '' })));
  }
  $('ds-shared').hidden = !theirs;
  $('ds-symbol').value = entry.test_symbol;
  $('ds-steps').textContent = '';
  $('ds-error').hidden = true;
  $('ds-save').textContent = existing ? 'Save and test' : 'Connect';
  $('ds-close').textContent = 'Cancel';
  $('ds-modal').hidden = false;
  $('ds-modal').scrollTop = $('ds-form').scrollTop = 0;
  (box.querySelector('input') || $('ds-save')).focus({ preventScroll: true });
}

/** Adds the provider if it isn't there yet (one that is there is never changed), saves the typed keys, then asks for a price. */
async function connectDataService(ev) {
  ev.preventDefault();
  const { entry, keys } = dataService;
  const name = entry.setup.configs[0].name;
  const steps = $('ds-steps');
  steps.textContent = '';
  $('ds-error').hidden = true;
  $('ds-save').disabled = true;
  try {
    if (!galleryExisting(entry)) await dataOps.import(entry.setup);
    for (const k of keys) {
      if (!k.input.value.trim()) continue;
      await dataOps.setKey(name, k.name, 'value', k.input.value.trim());
      k.input.value = '';
      k.input.required = false;
      k.input.placeholder = 'saved; type to replace';
    }
    await refreshData();
    renderSettings();
    $('ds-save').textContent = 'Save and test';
    $('ds-close').textContent = 'Close';
    steps.append(el('li', { className: 'muted', textContent: `Asking ${entry.name} for a price…` }));
    const r = await dataOps.test(name, $('ds-symbol').value.trim());
    steps.textContent = '';
    steps.append(el('li', {}, el('b', { className: r.ok ? 'ok' : 'no', textContent: r.ok ? '✓' : '✖' }),
      el('span', { textContent: r.ok ? `${entry.name} is connected. ${r.message}` : `Saved, but the test failed: ${r.message}` })));
  } catch (e) {
    steps.textContent = '';
    $('ds-error').textContent = e.message;
    $('ds-error').hidden = false;
  } finally { $('ds-save').disabled = false; }
}

function closeDataService() {
  for (const k of dataService ? dataService.keys : []) k.input.value = '';
  $('ds-modal').hidden = true;
}

/** The buttons on the Market data page. */
function renderDataServices() {
  const box = $('data-services');
  box.textContent = '';
  const known = gallery.entries.some((e) => e.group === 'data');
  if (known) box.append(el('h3', { textContent: (live.data || []).length ? 'Add another' : 'Pick a provider' }), galleryButtons('data'));
  $('data-else').hidden = !known;
}

/** The command that starts Studio on the database in the form. Studio picks its database at start. */
function databaseCommand(type, v) {
  if (type === 'sqlite') return `EZTRADING_DB_URL='sqlite://${/^\//.test(v.path || '') ? '' : '/full/path/to/'}${v.path || 'eztrading.db'}' ezt-studio`;
  const user = encodeURIComponent(v.user || 'USER');
  const at = `${v.host || 'HOST'}:${v.port || (type === 'mysql' ? 3306 : 5432)}/${encodeURIComponent(v.database || 'eztrading')}`;
  const q = [v.tls && v.tls !== 'prefer' ? 'tls=' + v.tls : '', v.init_schema ? 'init_schema=true' : ''].filter(Boolean).join('&');
  return `EZTRADING_DB_PASSWORD='…' EZTRADING_DB_URL='${type === 'mysql' ? 'mysql' : 'postgres'}://${user}@${at}${q ? '?' + q : ''}' ezt-studio`;
}
