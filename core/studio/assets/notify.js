// Notification channels, shown in the Live view. Uses the helpers of app.js ($, el, api, say,
// choose).
'use strict';

const notify = { data: null };

async function refreshNotify() {
  try {
    notify.data = await api('GET', '/api/notifications');
  } catch (e) {
    $('notify-list').textContent = e.message;
    return;
  }
  const sel = $('notify-preset');
  if (!sel.options.length) for (const p of notify.data.presets) sel.append(el('option', { value: p.id, textContent: p.title }));
  const ul = $('notify-list');
  ul.textContent = '';
  for (const c of notify.data.channels) ul.append(notifyItem(c));
  if (!notify.data.channels.length) ul.append(el('li', { className: 'muted', textContent: 'No notifications yet.' }));
}

/** The inputs of a channel; returns what was entered. */
function notifyForm(form, fields, events, chosen) {
  const inputs = fields.map((f) => {
    const input = el('input', {
      type: f.secret ? 'password' : 'text', autocomplete: 'off', spellcheck: false,
      value: f.secret ? '' : f.value || '', placeholder: f.secret && f.set ? 'saved; enter to replace' : '',
    });
    form.append(el('label', { title: f.help || '' }, document.createTextNode(f.label || f.name), input));
    if (f.help) form.append(el('small', { className: 'muted', textContent: f.help }));
    return [f, input];
  });
  const boxes = events.map(([id, label]) => {
    const box = el('input', { type: 'checkbox', checked: chosen.includes(id) });
    form.append(el('label', { className: 'check' }, box, document.createTextNode(label)));
    return [id, box];
  });
  return () => {
    const values = {};
    const secrets = {};
    for (const [f, input] of inputs) (f.secret ? secrets : values)[f.name] = input.value.trim();
    return { values, secrets, events: boxes.filter(([, b]) => b.checked).map(([id]) => id) };
  };
}

async function notifyDo(work, done) {
  try {
    await work();
    if (done) say(done, 'ok');
  } catch (e) {
    say(e.message, 'err');
  }
  await refreshNotify();
}

function notifyItem(c) {
  const url = '/api/notifications/' + encodeURIComponent(c.name);
  const button = (text, run) => el('button', { type: 'button', className: 'btn', textContent: text, onclick: run });
  const li = el('li');
  const head = el('div', { className: 'bn' });
  head.append(el('span', { textContent: c.title }), el('span', { className: 'env ' + (c.enabled ? 'paper' : 'invalid'), textContent: c.enabled ? 'on' : 'off' }));
  head.append(
    button('Test', () => notifyDo(() => api('POST', url + '/test', {}), 'Test message sent.')),
    button(c.enabled ? 'Turn off' : 'Turn on', () => notifyDo(() => api('PUT', url, { enabled: !c.enabled }))),
    button('Remove', async () => {
      const ok = await choose({ title: `Remove ${c.title}?`, text: 'Its settings and saved secrets are deleted.', options: [{ id: 'yes', label: 'Remove', cls: 'danger' }] });
      if (ok) await notifyDo(() => api('DELETE', url));
    }),
  );
  li.append(head);
  if (c.last) li.append(el('div', { className: c.last.ok ? 'muted' : 'bw', textContent: `${new Date(c.last.at_ms).toLocaleString()}: ${c.last.message}` }));
  const details = el('details', {}, el('summary', { textContent: 'Settings' }));
  const form = el('form', { className: 'notify-form' });
  const read = notifyForm(form, c.fields, notify.data.events, c.events);
  const limit = el('input', { type: 'number', min: 1, max: 1000, value: c.max_per_hour });
  form.append(el('label', {}, document.createTextNode('At most this many messages an hour'), limit), el('button', { className: 'btn', textContent: 'Save' }));
  form.onsubmit = (ev) => {
    ev.preventDefault();
    notifyDo(() => api('PUT', url, { ...read(), max_per_hour: Number(limit.value) }), 'Saved.');
  };
  details.append(form);
  li.append(details);
  return li;
}

/** A form for a new channel of the chosen kind, at the top of the list. */
function notifyAdd() {
  const preset = notify.data && notify.data.presets.find((p) => p.id === $('notify-preset').value);
  if (!preset) return;
  const taken = new Set(notify.data.channels.map((c) => c.name));
  let name = preset.id;
  for (let i = 2; taken.has(name); i++) name = `${preset.id}-${i}`;
  const form = el('form', { className: 'notify-form' });
  const li = el('li', {}, el('div', { className: 'bn' }, el('span', { textContent: preset.title })), form);
  const read = notifyForm(form, preset.fields, notify.data.events, ['trades', 'risk', 'problems', 'status']);
  form.append(el('button', { className: 'btn primary', textContent: 'Save' }), el('button', { type: 'button', className: 'btn', textContent: 'Cancel', onclick: () => li.remove() }));
  form.onsubmit = (ev) => {
    ev.preventDefault();
    notifyDo(() => api('PUT', '/api/notifications/' + encodeURIComponent(name), { preset: preset.id, ...read() }), 'Saved. Press Test to check it.');
  };
  $('notify-list').prepend(li);
}

$('notify-add').addEventListener('click', notifyAdd);
$('view-live').addEventListener('click', refreshNotify);
