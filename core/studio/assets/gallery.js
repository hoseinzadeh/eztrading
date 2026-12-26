// One-click services: the buttons for well-known AI services, brokers and databases in Settings,
// and the guide their forms show. The list and the setup files come from the server
// (/api/gallery). A button only fills in a form: nothing is a connection until it is saved.
'use strict';

const gallery = { entries: [] };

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
  const { name } = galleryStart(entry);
  if (entry.group === 'ai') return aiUi.connections.find((v) => v.config.name === name);
  const s = settingsUi.data.sections[entry.group === 'broker' ? 'brokers' : 'database'];
  return s && s.connections.find((c) => c.name === name);
}

/** A button for each service of a group. */
function galleryButtons(group) {
  const grid = el('div', { className: 'svc-grid' });
  for (const entry of gallery.entries.filter((e) => e.group === group)) {
    const mark = entry.logo
      ? el('span', { className: 'svc-logo' }, el('img', { src: '/gallery/' + entry.logo, alt: '' }))
      : el('span', { className: 'svc-letter', textContent: entry.name[0] });
    mark.setAttribute('aria-hidden', 'true');
    const b = el('button', { type: 'button', className: 'svc' }, mark,
      el('span', { className: 'svc-name' }, el('b', { textContent: entry.name }), el('small', { textContent: entry.about })));
    if (galleryExisting(entry)) b.append(el('span', { className: 'badge set', textContent: 'added' }));
    b.addEventListener('click', async () => {
      b.disabled = true;
      try { await openGalleryEntry(entry); } catch (e) { say(`Cannot set up ${entry.name}: ${e.message}`, 'err'); } finally { b.disabled = false; }
    });
    grid.append(b);
  }
  return grid;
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

/** The command that starts Studio on the database in the form. Studio picks its database at start. */
function databaseCommand(type, v) {
  if (type === 'sqlite') return `EZTRADING_DB_URL='sqlite://${/^\//.test(v.path || '') ? '' : '/full/path/to/'}${v.path || 'eztrading.db'}' ezt-studio`;
  const user = encodeURIComponent(v.user || 'USER');
  const at = `${v.host || 'HOST'}:${v.port || (type === 'mysql' ? 3306 : 5432)}/${encodeURIComponent(v.database || 'eztrading')}`;
  const q = [v.tls && v.tls !== 'prefer' ? 'tls=' + v.tls : '', v.init_schema ? 'init_schema=true' : ''].filter(Boolean).join('&');
  return `EZTRADING_DB_PASSWORD='…' EZTRADING_DB_URL='${type === 'mysql' ? 'mysql' : 'postgres'}://${user}@${at}${q ? '?' + q : ''}' ezt-studio`;
}
