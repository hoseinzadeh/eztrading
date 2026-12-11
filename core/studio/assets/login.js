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
    // What this browser remembers belongs to whoever used it last.
    const last = localStorage.getItem('ezt.user');
    if (last && last !== username) {
      localStorage.removeItem('ezt.chat.v1');
      sessionStorage.clear();
    }
    localStorage.setItem('ezt.user', username);
    window.location.reload();
  } catch (e) {
    fail('Cannot reach Studio.');
  } finally {
    $('login-button').disabled = false;
  }
});

start().catch(() => fail('Cannot reach Studio.'));
