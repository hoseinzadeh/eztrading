// The account button and window: password, sessions and (for the owner) other accounts.
// Uses the helpers of app.js ($, el, api, say). Does nothing when sign-in is turned off.
'use strict';

const account = { name: null, owner: false, email: null };

async function initAccount() {
  let status;
  try {
    const r = await fetch('/api/auth/status');
    if (!r.ok) return;
    status = await r.json();
  } catch (e) { return; }
  if (!status.user) return;
  account.name = status.user;
  account.owner = status.owner;
  account.email = status.email || null;
  $('btn-account').textContent = '👤 ' + account.name;
  $('btn-account').hidden = false;
}

function accountError(message) {
  $('ac-error').textContent = message || '';
  $('ac-error').hidden = !message;
}

async function openAccount() {
  accountError('');
  $('ac-title').textContent = `Signed in as ${account.name}`;
  $('ac-users-wrap').hidden = !account.owner;
  showEmail();
  $('account-modal').hidden = false;
  try {
    await refreshPasskeys();
    await refreshSessions();
    if (account.owner) await refreshUsers();
  } catch (e) { accountError(e.message); }
}

function accountRow(list, title, detail, button) {
  const li = el('li');
  const text = el('span');
  text.append(el('b', { textContent: title }), el('small', { textContent: detail }));
  li.append(text);
  if (button) li.append(button);
  list.append(li);
}

function accountButton(label, action) {
  const b = el('button', { type: 'button', className: 'btn', textContent: label });
  b.addEventListener('click', () => action().catch((e) => accountError(e.message)));
  return b;
}

// "Chrome on Mac" rather than the browser's long description of itself.
function browserName(agent) {
  const browser = /Edg\//.test(agent) ? 'Edge' : /Firefox\//.test(agent) ? 'Firefox' : /Chrome\//.test(agent) ? 'Chrome' : /Safari\//.test(agent) ? 'Safari' : 'Another program';
  const system = /iPhone|iPad/.test(agent) ? 'iPhone or iPad' : /Android/.test(agent) ? 'Android' : /Mac OS/.test(agent) ? 'Mac' : /Windows/.test(agent) ? 'Windows' : /Linux/.test(agent) ? 'Linux' : '';
  return system ? `${browser} on ${system}` : browser;
}

async function refreshSessions() {
  const { sessions } = await api('GET', '/api/auth/sessions');
  const list = $('ac-sessions');
  list.textContent = '';
  const when = (t) => new Date(t * 1000).toLocaleString();
  for (const s of sessions) {
    accountRow(list, browserName(s.agent) + (s.current ? ' (this one)' : ''), `signed in ${when(s.created)}, last used ${when(s.last_seen)}`,
      s.current ? null : accountButton('Sign out', async () => { await api('DELETE', '/api/auth/sessions/' + encodeURIComponent(s.id)); await refreshSessions(); }));
  }
  $('ac-others').hidden = sessions.length < 2;
}

const toBytes = (text) => Uint8Array.from(atob(text.replace(/-/g, '+').replace(/_/g, '/')), (c) => c.charCodeAt(0));
const toText = (buffer) => btoa(String.fromCharCode(...new Uint8Array(buffer))).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');

async function refreshPasskeys() {
  // A passkey is tied to a host name; a numeric address cannot have one.
  const { hostname, port, protocol } = window.location;
  const numeric = /^[\d.]+$/.test(hostname) || hostname.startsWith('[');
  const url = `${protocol}//localhost${port ? ':' + port : ''}/`;
  $('ac-passkey-link').href = url;
  $('ac-passkey-link').textContent = url;
  $('ac-passkey-localhost').hidden = !numeric;
  $('ac-passkey-form').hidden = numeric || !window.PublicKeyCredential;
  const { passkeys } = await api('GET', '/api/auth/passkeys');
  const list = $('ac-passkeys');
  list.textContent = '';
  const day = (t) => new Date(t * 1000).toLocaleDateString();
  for (const p of passkeys) {
    accountRow(list, p.name, `for ${p.site}, added ${day(p.created)}${p.last_used ? ', last used ' + day(p.last_used) : ''}`,
      accountButton('Remove', async () => { await api('DELETE', '/api/auth/passkeys/' + encodeURIComponent(p.id)); await refreshPasskeys(); }));
  }
}

async function addPasskey(password) {
  const o = await api('POST', '/api/auth/passkeys/start', {});
  const c = await navigator.credentials.create({
    publicKey: {
      challenge: toBytes(o.challenge),
      rp: { id: o.rpId, name: 'eztrading Studio' },
      user: { id: toBytes(o.userId), name: o.userName, displayName: o.userName },
      pubKeyCredParams: [{ type: 'public-key', alg: -7 }, { type: 'public-key', alg: -257 }],
      excludeCredentials: o.existing.map((id) => ({ type: 'public-key', id: toBytes(id) })),
      authenticatorSelection: { residentKey: 'required', userVerification: 'required' },
      attestation: 'none',
    },
  });
  await api('POST', '/api/auth/passkeys', {
    password,
    name: browserName(navigator.userAgent),
    id: toText(c.rawId),
    clientData: toText(c.response.clientDataJSON),
    authenticatorData: toText(c.response.getAuthenticatorData()),
    publicKey: toText(c.response.getPublicKey()),
    alg: c.response.getPublicKeyAlgorithm(),
  });
}

function showEmail() {
  $('ac-email').value = account.email || '';
  $('ac-email-now').textContent = account.email ? `Now: ${account.email}.` : 'You have none yet.';
}

async function refreshUsers() {
  const { users } = await api('GET', '/api/auth/users');
  const list = $('ac-users');
  list.textContent = '';
  // Accounts waiting for approval first.
  users.sort((a, b) => (b.pending ? 1 : 0) - (a.pending ? 1 : 0));
  for (const u of users) {
    const detail = [u.owner ? 'owner' : u.pending ? 'asked for an account, waiting for your approval' : 'own strategies and settings', u.email].filter(Boolean).join(' · ');
    const remove = accountButton(u.pending ? 'Decline' : 'Remove', async () => {
      const question = u.pending ? `Decline ${u.name}'s request for an account?` : `Remove ${u.name}? Their deployments stop. Their files are kept on the server.`;
      if (!window.confirm(question)) return;
      await api('DELETE', '/api/auth/users/' + encodeURIComponent(u.name));
      await refreshUsers();
    });
    let buttons = null;
    if (!u.owner) {
      buttons = el('span', { className: 'row' });
      if (u.pending) {
        buttons.append(accountButton('Approve', async () => {
          await api('POST', `/api/auth/users/${encodeURIComponent(u.name)}/approve`);
          await refreshUsers();
          say(`${u.name} can sign in now.`, 'ok');
        }));
      }
      buttons.append(remove);
    }
    accountRow(list, u.name, detail, buttons);
  }
}

async function signOut() {
  await api('POST', '/api/auth/logout');
  window.location.reload();
}

$('btn-account').addEventListener('click', openAccount);
$('ac-close').addEventListener('click', () => { $('account-modal').hidden = true; });
$('ac-signout').addEventListener('click', () => signOut().catch((e) => accountError(e.message)));
$('ac-others').addEventListener('click', () => api('DELETE', '/api/auth/sessions').then(refreshSessions).catch((e) => accountError(e.message)));
$('ac-password-form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  accountError('');
  try {
    await api('POST', '/api/auth/password', { current: $('ac-current').value, new: $('ac-new').value });
    ev.target.reset();
    await refreshSessions();
    say('Password changed. Other sessions were signed out.', 'ok');
  } catch (e) { accountError(e.message); }
});
$('ac-email-form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  accountError('');
  try {
    const email = $('ac-email').value.trim();
    await api('POST', '/api/auth/email', { email, password: $('ac-email-password').value });
    account.email = email || null;
    $('ac-email-password').value = '';
    showEmail();
    say(email ? 'Email saved.' : 'Email removed.', 'ok');
  } catch (e) { accountError(e.message); }
});
$('ac-passkey-form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  accountError('');
  try {
    await addPasskey($('ac-passkey-password').value);
    ev.target.reset();
    await refreshPasskeys();
    say('Passkey added.', 'ok');
  } catch (e) {
    const why = { NotAllowedError: 'No passkey was created.', InvalidStateError: 'This device already has a passkey for you.' };
    accountError(why[e.name] || e.message);
  }
});
$('ac-add-form').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  accountError('');
  try {
    await api('POST', '/api/auth/users', { username: $('ac-add-name').value.trim().toLowerCase(), password: $('ac-add-password').value, email: $('ac-add-email').value.trim() });
    ev.target.reset();
    await refreshUsers();
  } catch (e) { accountError(e.message); }
});
document.addEventListener('keydown', (ev) => { if (ev.key === 'Escape') $('account-modal').hidden = true; });
initAccount();
