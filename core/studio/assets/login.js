'use strict';

const $ = (id) => document.getElementById(id);
let creating = false;

function fail(message) {
  $('login-error').textContent = message;
  $('login-error').hidden = false;
}

async function start() {
  const status = await (await fetch('/api/auth/status')).json();
  if (status.user) return window.location.reload();
  creating = status.setup;
  if (creating) {
    $('login-title').textContent = 'Create your account';
    $('login-button').textContent = 'Create account';
    $('login-intro').hidden = false;
    $('login-again-wrap').hidden = false;
    $('login-password').autocomplete = 'new-password';
  }
  $('login-name').focus();
  if (creating || !window.PublicKeyCredential) return;
  const { hostname, port, protocol } = window.location;
  if (/^[\d.]+$/.test(hostname) || hostname.startsWith('[')) {
    const url = `${protocol}//localhost${port ? ':' + port : ''}/`;
    $('login-localhost-link').href = url;
    $('login-localhost-link').textContent = url;
    $('login-localhost').hidden = false;
  } else {
    $('login-passkey').hidden = false;
  }
}

const toBytes = (text) => Uint8Array.from(atob(text.replace(/-/g, '+').replace(/_/g, '/')), (c) => c.charCodeAt(0));
const toText = (buffer) => btoa(String.fromCharCode(...new Uint8Array(buffer))).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');

async function post(path, body) {
  const r = await fetch(path, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body || {}) });
  const reply = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(reply.error || 'Could not sign in.');
  return reply;
}

// What this browser remembers belongs to whoever used it last.
function enter(username) {
  const last = localStorage.getItem('ezt.user');
  if (last && last !== username) {
    localStorage.removeItem('ezt.chat.v1');
    sessionStorage.clear();
  }
  localStorage.setItem('ezt.user', username);
  window.location.reload();
}

async function signInWithPasskey() {
  $('login-error').hidden = true;
  try {
    const { challenge, rpId } = await post('/api/auth/passkey/start');
    const c = await navigator.credentials.get({ publicKey: { challenge: toBytes(challenge), rpId, userVerification: 'required' } });
    const reply = await post('/api/auth/passkey/finish', {
      id: toText(c.rawId),
      clientData: toText(c.response.clientDataJSON),
      authenticatorData: toText(c.response.authenticatorData),
      signature: toText(c.response.signature),
    });
    enter(reply.user);
  } catch (e) {
    // The browser's own message for a closed window or no passkey is long and unclear.
    fail(e.name === 'NotAllowedError' ? 'No passkey was used. Sign in with your password, or try again.' : e.message);
  }
}

$('login-form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  const username = $('login-name').value.trim().toLowerCase();
  const password = $('login-password').value;
  if (creating && password !== $('login-again').value) return fail('The two passwords are not the same.');
  $('login-button').disabled = true;
  $('login-error').hidden = true;
  try {
    const r = await fetch(creating ? '/api/auth/setup' : '/api/auth/login', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ username, password }) });
    const body = await r.json().catch(() => ({}));
    if (!r.ok) return fail(body.error || 'Could not sign in.');
    enter(username);
  } catch (e) {
    fail('Cannot reach Studio.');
  } finally {
    $('login-button').disabled = false;
  }
});

$('login-passkey').addEventListener('click', signInWithPasskey);
start().catch(() => fail('Cannot reach Studio.'));
