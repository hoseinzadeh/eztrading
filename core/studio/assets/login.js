'use strict';

// The sign-in page, in one of five modes: setup (the very first account), signin, signup,
// forgot (ask for a reset link) and reset (choose a new password from an emailed link,
// /reset#<token>; the token stays in the browser's address and is never in a server log).

const $ = (id) => document.getElementById(id);
let mode = 'signin';
let status = {};
const resetToken = window.location.pathname === '/reset' ? window.location.hash.slice(1) : null;

function fail(message) {
  $('login-done').hidden = true;
  $('login-error').textContent = message;
  $('login-error').hidden = false;
}

function tell(message) {
  $('login-error').hidden = true;
  $('login-done').textContent = message;
  $('login-done').hidden = !message;
}

const MODES = {
  setup: { title: 'Create your account', button: 'Create account', intro: 'Create your account. It gets your existing strategies and settings, and can add other people.', name: 'Username', email: false, password: 'Password', again: true },
  signin: { title: 'Sign in', button: 'Sign in', intro: '', name: 'Username', email: false, password: 'Password', again: false },
  signup: { title: 'Create an account', button: 'Create account', intro: '', name: 'Username', email: true, password: 'Password', again: true },
  forgot: { title: 'Forgot your password?', button: 'Email me a link', intro: 'Enter your username or email address. If the account has an email address, we send it a link to choose a new password.', name: 'Username or email', email: false, password: null, again: false },
  reset: { title: 'Choose a new password', button: 'Save and sign in', intro: 'This signs you out everywhere else.', name: null, email: false, password: 'New password', again: true },
};

function show(next, message) {
  mode = next;
  const m = MODES[mode];
  $('login-title').textContent = m.title;
  $('login-button').textContent = m.button;
  let intro = m.intro;
  if (mode === 'signup') {
    intro = status.sign_up === 'open' ? 'You can use the account at once.' : "The owner of this Studio approves new accounts. You can sign in once yours is approved.";
  }
  $('login-intro').textContent = intro;
  $('login-intro').hidden = !intro;
  const field = (wrap, input, on) => {
    $(wrap).hidden = !on;
    $(input).required = !!on;
  };
  field('login-name-wrap', 'login-name', m.name);
  if (m.name) $('login-name-label').textContent = m.name;
  $('login-name').maxLength = mode === 'forgot' ? 254 : 32;
  $('login-name').autocomplete = mode === 'forgot' ? 'email' : 'username';
  field('login-email-wrap', 'login-email', m.email);
  field('login-password-wrap', 'login-password', m.password);
  if (m.password) $('login-password-label').textContent = m.password;
  $('login-password').autocomplete = mode === 'signin' ? 'current-password' : 'new-password';
  $('login-password').minLength = mode === 'signin' ? 0 : 8;
  field('login-again-wrap', 'login-again', m.again);
  $('login-passkey').hidden = !(mode === 'signin' && status.passkeys);
  $('login-localhost').hidden = !(mode === 'signin' && status.passkeyHint);
  $('link-forgot').hidden = mode !== 'signin';
  $('link-signup').hidden = mode !== 'signin' || !status.sign_up || status.sign_up === 'off';
  $('link-signin').hidden = mode === 'signin' || mode === 'setup';
  $('login-error').hidden = true;
  tell(message || '');
  (m.name ? $('login-name') : $('login-password')).focus();
}

async function start() {
  status = await (await fetch('/api/auth/status')).json();
  if (resetToken !== null) {
    show('reset');
    if (!resetToken) fail('This link is incomplete. Copy the whole link from the email, or ask for a new one.');
    return;
  }
  if (status.user) return window.location.reload();
  if (window.PublicKeyCredential && !status.setup) {
    const { hostname, port, protocol } = window.location;
    if (/^[\d.]+$/.test(hostname) || hostname.startsWith('[')) {
      const url = `${protocol}//localhost${port ? ':' + port : ''}/`;
      $('login-localhost-link').href = url;
      $('login-localhost-link').textContent = url;
      status.passkeyHint = true;
    } else {
      status.passkeys = true;
    }
  }
  show(status.setup ? 'setup' : 'signin');
}

const toBytes = (text) => Uint8Array.from(atob(text.replace(/-/g, '+').replace(/_/g, '/')), (c) => c.charCodeAt(0));
const toText = (buffer) => btoa(String.fromCharCode(...new Uint8Array(buffer))).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');

async function post(path, body) {
  let r;
  try {
    r = await fetch(path, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body || {}) });
  } catch (e) {
    throw new Error('Cannot reach Studio.');
  }
  const reply = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(reply.error || 'That did not work. Try again.');
  return reply;
}

// Where to go after signing in: back to the page that lets an app connect, if that sent us here.
function whereTo() {
  try {
    const { to, at } = JSON.parse(sessionStorage.getItem('ezt.return'));
    if (to.startsWith('/connect?') && Date.now() - at < 10 * 60 * 1000) return to;
  } catch (e) { /* nothing to go back to */ }
  return '/';
}

// What this browser remembers belongs to whoever used it last.
function enter(username) {
  const to = whereTo();
  sessionStorage.removeItem('ezt.return');
  const last = localStorage.getItem('ezt.user');
  if (last && last !== username) {
    localStorage.removeItem('ezt.chat.v1');
    sessionStorage.clear();
  }
  localStorage.setItem('ezt.user', username);
  window.location.replace(to);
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

async function submit() {
  const name = $('login-name').value.trim();
  const username = name.toLowerCase();
  const password = $('login-password').value;
  if (MODES[mode].again && password !== $('login-again').value) return fail('The two passwords are not the same.');
  if (mode === 'setup') {
    await post('/api/auth/setup', { username, password });
    return enter(username);
  }
  if (mode === 'signin') {
    await post('/api/auth/login', { username, password });
    return enter(username);
  }
  if (mode === 'signup') {
    const reply = await post('/api/auth/signup', { username, email: $('login-email').value.trim(), password });
    if (!reply.pending) return enter(username);
    $('login-form').reset();
    return show('signin', `Thanks. The account ${username} is waiting for the owner's approval. Sign in here once it is approved.`);
  }
  if (mode === 'forgot') {
    const reply = await post('/api/auth/forgot', { account: name });
    return tell(reply.message);
  }
  if (mode === 'reset') {
    const reply = await post('/api/auth/reset', { token: resetToken, password });
    // Take the token out of the address before anything else can read it.
    window.history.replaceState(null, '', '/');
    return enter(reply.user);
  }
}

$('login-form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  $('login-button').disabled = true;
  $('login-error').hidden = true;
  try {
    await submit();
  } catch (e) {
    fail(e.message);
  } finally {
    $('login-button').disabled = false;
  }
});

const link = (id, next) => $(id).addEventListener('click', (ev) => {
  ev.preventDefault();
  if (resetToken !== null && next === 'signin') return window.location.replace('/');
  show(next);
});
link('link-forgot', 'forgot');
link('link-signup', 'signup');
link('link-signin', 'signin');
$('login-passkey').addEventListener('click', signInWithPasskey);
start().catch(() => fail('Cannot reach Studio.'));
