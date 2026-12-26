// The page where a person lets an AI app use their Studio. The app opened it with its request
// in the address; Studio checks that request, and only the person's press of a button answers it.
'use strict';

(async () => {
  const $ = (id) => document.getElementById(id);
  const stop = (title, text) => {
    $('cn-ask').hidden = true;
    $('cn-title').textContent = title;
    $('cn-text').textContent = text;
    $('cn-home').hidden = false;
  };
  const post = async (path, body) => {
    const res = await fetch(path, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });
    const data = await res.json().catch(() => null);
    if (res.status === 401) {
      // The sign-in page comes back here (see login.js).
      sessionStorage.setItem('ezt.return', JSON.stringify({ to: window.location.pathname + window.location.search, at: Date.now() }));
      window.location.replace('/');
      return null;
    }
    if (!res.ok) throw new Error((data && data.error) || `Studio answered ${res.status}`);
    return data;
  };

  const ask = {};
  for (const [k, v] of new URLSearchParams(window.location.search)) ask[k] = v;
  if (!ask.client_id) return stop('Nothing to connect here', 'Start in the app: add a connector with the address from Studio, Settings, AI.');
  let about;
  try {
    about = await post('/api/connect/ask', ask);
  } catch (e) {
    return stop('This app cannot connect', e.message);
  }
  if (!about) return;
  $('cn-title').textContent = 'Connect an app';
  $('cn-app').textContent = about.app;
  $('cn-site').textContent = about.site;
  $('cn-account').textContent = about.account;
  $('cn-warning').hidden = !about.this_computer;
  $('cn-bots-wrap').hidden = !about.bots;
  $('cn-ask').hidden = false;

  const answer = async (allow) => {
    $('cn-allow').disabled = $('cn-deny').disabled = true;
    try {
      const reply = await post('/api/connect/answer', { ...ask, allow, bots: about.bots && $('cn-bots').checked });
      if (!reply) return;
      stop(allow ? 'Connected' : 'Not connected', allow ? `Going back to ${about.site}…` : 'The app was not allowed in.');
      window.location.replace(reply.go);
    } catch (e) {
      stop('This app cannot connect', e.message);
    }
  };
  $('cn-allow').addEventListener('click', () => answer(true));
  $('cn-deny').addEventListener('click', () => answer(false));
})();
