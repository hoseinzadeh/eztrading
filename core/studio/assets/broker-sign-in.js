// The page a brokerage sends the browser back to. It hands what came with the address to
// Studio, which finishes the sign-in, and tells the tab that Settings is open in.
'use strict';

(async () => {
  const show = (title, text) => {
    document.getElementById('bs-title').textContent = title;
    document.getElementById('bs-text').textContent = text;
  };
  const q = new URLSearchParams(window.location.search);
  const answer = {};
  for (const k of ['state', 'code', 'iss', 'error', 'error_description']) if (q.has(k)) answer[k] = q.get(k);
  // Take the code out of the address before anything else can read it.
  window.history.replaceState(null, '', window.location.pathname);
  if (!answer.state) return show('Nothing to finish here', 'Start a brokerage sign-in in Studio: Settings, Brokerage accounts, Sign in.');
  let told;
  try {
    const res = await fetch('/api/brokers/sign-in', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(answer) });
    const data = await res.json().catch(() => null);
    if (res.status === 401) return show('Sign in to Studio first', 'This browser is not signed in to Studio. Sign in, then press Sign in next to the brokerage again.');
    if (!res.ok) throw new Error((data && data.error) || `Studio answered ${res.status}`);
    show(`Signed in to ${data.connection}`, 'You can close this tab and go back to Studio.');
    told = { connection: data.connection };
  } catch (e) {
    show('The sign-in did not work', e.message);
    told = { error: e.message };
  }
  if (typeof BroadcastChannel === 'function') {
    const c = new BroadcastChannel('eztrading-broker-sign-in');
    c.postMessage(told);
    c.close();
  }
})();
