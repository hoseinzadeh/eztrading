// Trading calendars that are filled from a connected market-data provider or brokerage
// (Settings > Trading calendars). The server asks the provider and keeps the calendar up to
// date; a calendar that was typed in or imported is only changed by its own form.
'use strict';

/** A date like 2026-12-24, as people read it. */
const dayText = (iso) => new Date(iso + 'T12:00:00Z').toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric', timeZone: 'UTC' });

/** The setup files that say how to ask for trading hours. */
const givesHours = (entry) => (entry.setup.configs || []).some((c) => c.body.trading_hours);

/** `data:tradier` as people read it. */
function hoursFrom(id) {
  const at = id.indexOf(':');
  const name = id.slice(at + 1);
  if (id.slice(0, at) === 'broker') return `${name} (brokerage)`;
  const known = gallery.entries.find((e) => e.group === 'data' && e.setup.configs[0].name === name);
  return `${known ? known.name : name} (market data)`;
}

/** The value of a field of a saved calendar. */
const calendarValue = (c, key) => (c.values[key] || {}).value;

/** What a followed calendar was filled from, with its buttons. `info` is a promise of /api/calendars. */
function calendarFollows(c, info) {
  const source = calendarValue(c, 'source');
  if (!source) return [];
  const [from, to, at] = ['covers_from', 'covers_to', 'filled_at'].map((k) => calendarValue(c, k));
  const line = el('div', { className: 'cd', textContent: `Filled from ${hoursFrom(source)}` + (from && to ? `, ${dayText(from)} to ${dayText(to)}` : '') + (at ? `. Last checked ${ago(at * 1000)}. Checked once a day, which replaces your own changes to those dates.` : '.') });
  const list = (key) => calendarValue(c, key) || [];
  const days = (n, one, many) => `${n} ${n === 1 ? one : many}`;
  const holds = el('div', { className: 'cd', textContent: `Hours: ${list('hours').join(', ')}, with ${days(list('closed').length, 'closed day', 'closed days')} and ${days(list('special').length, 'day', 'days')} with other hours.` });
  const problem = el('div', { className: 'cd cal-problem', hidden: true });
  info.then((v) => {
    const p = v.problems[c.name];
    if (!p) return;
    problem.textContent = `The last check ${ago(p.at * 1000)} did not work, so the calendar stays as it was: ${p.message}`;
    problem.hidden = false;
  }).catch(() => {});
  if (!settingsUi.data.editable) return [holds, line, problem];
  const refresh = el('button', { type: 'button', className: 'btn', textContent: 'Refresh now' });
  refresh.addEventListener('click', async () => {
    refresh.disabled = true;
    say(`Asking ${hoursFrom(source)} for its trading hours. This can take half a minute…`);
    let told;
    try {
      const r = await api('POST', `/api/calendars/${encodeURIComponent(c.name)}/refresh`, {});
      told = [`${c.name} is up to date, from ${dayText(r.from)} to ${dayText(r.to)}.`, 'ok'];
    } catch (e) { told = [`${c.name} was not refreshed and stays as it was: ${e.message}`, 'err']; }
    await openSettings('calendars');
    say(...told);
  });
  const stop = el('button', { type: 'button', className: 'btn', textContent: 'Stop checking', title: 'The calendar keeps its days, and from then on only you change it' });
  stop.addEventListener('click', async () => {
    stop.disabled = true;
    try {
      const values = { source: null, filled_at: null, covers_from: null, covers_to: null };
      await api('PUT', `/api/settings/calendars/connections/${encodeURIComponent(c.name)}`, { values });
      await openSettings('calendars');
      say(`${c.name} keeps its days, and only you change it from now on.`, 'ok');
    } catch (e) { say(e.message, 'err'); stop.disabled = false; }
  });
  return [holds, line, problem, el('div', { className: 'row cal-follow' }, refresh, stop)];
}

/** Fills a calendar, after a yes when one with days of its own would change. */
async function fillCalendar(choice, name) {
  const how = { source: choice.id, name: name || undefined };
  const existing = (settingsUi.data.sections.calendars.connections || []).find((c) => c.name === name);
  if (existing && calendarValue(existing, 'source') !== choice.id) {
    const ok = await choose({
      title: `Fill ${name} from ${hoursFrom(choice.id)}?`,
      text: 'Its time zone and regular hours are replaced, and so are its closed days and days with other hours, for the dates the provider knows. Other dates, its symbols and its default stay.',
      options: [{ id: 'fill', label: 'Fill it', cls: 'primary' }],
    });
    if (!ok) return;
    how.replace = true;
  }
  say(`Asking ${hoursFrom(choice.id)} for its trading hours. This can take half a minute…`);
  try {
    const r = await api('POST', '/api/calendars/fill', how);
    await openSettings('calendars');
    say(`${r.name} is filled from ${dayText(r.from)} to ${dayText(r.to)}, and checked once a day.` + (r.default ? ' It is used for every symbol that no other calendar lists.' : ''), 'ok');
  } catch (e) { say(`The calendar was not filled: ${e.message}`, 'err'); }
}

/** The box that fills a calendar from one of the connections, or says what to connect. */
function calendarFiller(info) {
  const box = el('section', { className: 'cal-fill' }, el('h3', { textContent: 'Fill from a provider' }),
    el('p', { className: 'hint', textContent: 'Studio asks a market-data provider or brokerage you have connected for its trading hours, holidays and half days, and checks them once a day.' }));
  const body = el('div', {}, el('p', { className: 'muted', textContent: 'Looking at your connections…' }));
  box.append(body);
  info.then(({ sources }) => {
    body.textContent = '';
    const able = sources.filter((x) => x.can || x.upgrade);
    const usable = able.filter((x) => x.ready);
    if (usable.length) {
      const pick = el('select', { ariaLabel: 'Fill from' });
      for (const x of able) pick.append(el('option', { value: x.id, textContent: hoursFrom(x.id) + (x.ready ? '' : ', needs its keys'), disabled: !x.ready }));
      pick.value = usable[0].id;
      const name = el('input', { type: 'text', spellcheck: false, ariaLabel: 'Name of the calendar', maxLength: 40 });
      const go = el('button', { type: 'button', className: 'btn primary', textContent: 'Fill' });
      const old = el('p', { className: 'hint', textContent: 'This connection\'s setup was saved before Studio could read trading hours. Fill adds that part to it; your keys and your own changes stay.' });
      const chosen = () => able.find((x) => x.id === pick.value);
      const show = () => { name.value = chosen().calendar || 'market'; old.hidden = !chosen().upgrade; };
      pick.addEventListener('change', show);
      show();
      go.addEventListener('click', async () => {
        go.disabled = true;
        try { await fillCalendar(chosen(), name.value.trim()); } finally { go.disabled = false; }
      });
      body.append(el('div', { className: 'row' }, el('label', {}, 'From ', pick), el('label', {}, 'Calendar ', name), go), old);
    } else {
      body.append(el('p', { textContent: able.length ? `Add the keys of ${able.map((x) => hoursFrom(x.id)).join(', ')} first, or connect one of these:` : 'None of your connections can do this yet. Connect one of these, then come back here:' }),
        galleryButtons(gallery.entries.filter(givesHours).map((e) => ({ ...e, about: `${e.group === 'broker' ? 'Brokerage' : 'Market data'}: ${e.about}` }))));
    }
    const not = sources.filter((x) => !x.can && !x.upgrade);
    if (not.length) body.append(el('p', { className: 'hint', textContent: `No trading hours in the setup of ${not.map((x) => hoursFrom(x.id)).join(', ')}.` }));
    if (dataOnCluster()) body.append(el('p', { className: 'hint', textContent: 'Calendars are filled from the providers on this computer. Market data is set to show the ones on the cluster.' }));
  }).catch((e) => { body.textContent = ''; body.append(el('p', { className: 'cal-problem', textContent: e.message })); });
  return box;
}
