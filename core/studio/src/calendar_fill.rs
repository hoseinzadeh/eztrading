//! Trading calendars that are filled from a connected market-data provider or brokerage, and
//! kept up to date.
//!
//! How an API is asked for its trading hours is in its mapping (`trading_hours`, see
//! [`ezt_data::hours`]). A calendar remembers the connection it was filled from and the dates it
//! got; Studio asks again once a day. An answer replaces only what it speaks for, and a request
//! that fails changes nothing: the calendar keeps the days it has. Calendars that were typed in
//! or imported have no such connection and are never touched.

use crate::gallery;
use crate::server::AppState;
use crate::session::{self, COVERS_FROM, COVERS_TO, FILLED_AT, KIND, SECTION, SOURCE};
use crate::settings::{Resolved, SettingsError};
use com::chrono::NaiveDate;
use ezt_data::Filled;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

const HOUR: i64 = 3_600;
/// A calendar is asked for again when it is this old.
const FRESH: i64 = 20 * HOUR;
/// After a request that failed.
const RETRY: i64 = 6 * HOUR;
/// How many days back a refresh asks for; the days before those are saved already.
const RECENT: u32 = 30;

type Res<T> = Result<T, SettingsError>;

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// What Studio remembers between refreshes.
#[derive(Default)]
pub struct Fills {
    /// The last refresh of a calendar that failed, by the calendar's name.
    problems: Mutex<HashMap<String, Problem>>,
    /// One request at a time, so a refresh by hand and one of Studio's own don't cross.
    busy: Mutex<()>,
}

#[derive(Debug, Clone, Serialize)]
struct Problem {
    at: i64,
    message: String,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Where a calendar comes from.
#[derive(Clone, Copy)]
enum From<'a> {
    Data(&'a str),
    Broker(&'a str),
}

impl<'a> From<'a> {
    fn parse(id: &'a str) -> Res<From<'a>> {
        match id.split_once(':') {
            Some(("data", name)) if !name.is_empty() => Ok(From::Data(name)),
            Some(("broker", name)) if !name.is_empty() => Ok(From::Broker(name)),
            _ => Err(SettingsError::Invalid(format!("`{id}` is not `data:` and a market-data provider, or `broker:` and a brokerage connection"))),
        }
    }

    fn id(self) -> String {
        match self {
            From::Data(n) => format!("data:{n}"),
            From::Broker(n) => format!("broker:{n}"),
        }
    }

    /// The saved mapping and the kind of record it is.
    fn mapping(self, state: &AppState) -> Result<(&'static str, Value), String> {
        match self {
            From::Data(n) => Ok(("data_provider", state.live.data().export(n)?)),
            From::Broker(n) => {
                let brokers = state.live.brokers();
                Ok(("broker_mapping", brokers.mapping_json(&brokers.spec(n)?.mapping.api)?))
            }
        }
    }

    /// The mapping's own part, or the one Studio can add.
    fn part(self, state: &AppState) -> Option<Value> {
        let own = self.mapping(state).ok()?.1["trading_hours"].take();
        if own.is_null() { self.missing_part(state) } else { Some(own) }
    }

    /// The part a mapping saved before calendars could be filled is missing, if Studio has it.
    fn missing_part(self, state: &AppState) -> Option<Value> {
        let (kind, saved) = self.mapping(state).ok()?;
        saved["trading_hours"].is_null().then(|| gallery::trading_hours_for(kind, &saved))?
    }

    /// Adds only that part to the saved mapping. Keys and other changes stay as they are.
    fn add_part(self, state: &AppState) -> Result<(), String> {
        let Some(part) = self.missing_part(state) else { return Ok(()) };
        let (_, mut mapping) = self.mapping(state)?;
        mapping["trading_hours"] = part;
        match self {
            From::Data(_) => state.live.data().save(&mapping).map(|_| ()),
            From::Broker(_) => state.live.brokers().save_mapping(&mapping).map(|_| ()),
        }
    }

    fn read(self, state: &AppState, now: i64, days_back: Option<u32>) -> Result<Filled, String> {
        match self {
            From::Data(n) => state.live.data().open(n).and_then(|s| s.trading_hours(now, days_back)).map_err(|e| e.to_string()),
            From::Broker(n) => state.live.brokers().connect(n)?.trading_hours(now, days_back).map_err(|e| e.to_string()),
        }
    }
}

#[derive(Serialize)]
struct Choice {
    id: String,
    name: String,
    /// `data` or `broker`.
    group: &'static str,
    /// It has its keys.
    ready: bool,
    /// Its mapping says how to ask for the trading hours...
    can: bool,
    /// ...or does not, but Studio has that part and can add it.
    upgrade: bool,
    /// What its mapping calls the calendar.
    calendar: Option<String>,
}

/// Every connection with what it can do, and the refreshes that failed.
pub fn overview(state: &AppState) -> Value {
    let choice = |from: From, name: &str, group, ready, can: bool| {
        let part = from.part(state);
        Choice { id: from.id(), name: name.to_owned(), group, ready, can, upgrade: !can && part.is_some(), calendar: part.and_then(|p| p["name"].as_str().map(str::to_owned)) }
    };
    let mut sources: Vec<Choice> = state.live.data().list().iter().map(|p| choice(From::Data(&p.name), &p.name, "data", p.ready, p.trading_hours)).collect();
    let brokers = state.live.brokers();
    sources.extend(brokers.list().iter().map(|b| {
        let can = brokers.spec(&b.name).is_ok_and(|s| s.mapping.trading_hours.is_some());
        choice(From::Broker(&b.name), &b.name, "broker", b.error.is_none() && b.missing.is_empty(), can)
    }));
    let followed: Vec<String> = state.settings.connections(SECTION).iter().filter(|c| !c.str(SOURCE).is_empty()).map(|c| c.name.clone()).collect();
    let problems: HashMap<String, Problem> = lock(&state.calendars.problems).iter().filter(|(n, _)| followed.contains(n)).map(|(n, p)| (n.clone(), p.clone())).collect();
    json!({ "sources": sources, "problems": problems })
}

/// Fill a calendar and keep it up to date from then on.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Fill {
    /// `data:<provider>` or `broker:<connection>`.
    pub source: String,
    /// The calendar to make or to fill (left out: the name the mapping gives it).
    pub name: Option<String>,
    /// It is fine that there is a calendar of this name with days of its own.
    pub replace: bool,
}

pub fn fill(state: &AppState, how: &Fill, now: i64) -> Res<Value> {
    let from = From::parse(&how.source)?;
    let _one = lock(&state.calendars.busy);
    from.add_part(state).map_err(SettingsError::Invalid)?;
    let (_, mapping) = from.mapping(state).map_err(SettingsError::Invalid)?;
    if mapping["trading_hours"].is_null() {
        return Err(SettingsError::Invalid("its setup does not say how to ask for trading hours (`trading_hours`)".into()));
    }
    let given = how.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
    let name = given.or_else(|| mapping["trading_hours"]["name"].as_str()).unwrap_or("market").to_owned();
    // Asked before the request: some plans count every one.
    let own = |saved: &Resolved| saved.str(SOURCE) != how.source;
    if !how.replace && state.settings.connection(SECTION, &name).is_some_and(|c| own(&c)) {
        return Err(SettingsError::Conflict(format!("there is already a calendar named {name}")));
    }
    let filled = from.read(state, now, None).map_err(SettingsError::Invalid)?;
    save(state, &name, &how.source, &filled, now)
}

/// Asks the calendar's own provider again.
pub fn refresh(state: &AppState, name: &str, now: i64) -> Res<Value> {
    let _one = lock(&state.calendars.busy);
    let done = again(state, name, now);
    let mut problems = lock(&state.calendars.problems);
    match &done {
        Ok(_) => problems.remove(name),
        Err(e) => problems.insert(name.to_owned(), Problem { at: now, message: e.to_string() }),
    };
    done
}

fn again(state: &AppState, name: &str, now: i64) -> Res<Value> {
    let saved = find(state, name)?;
    let source = saved.str(SOURCE);
    if source.is_empty() {
        return Err(SettingsError::Invalid(format!("the calendar {name} is not filled from a provider")));
    }
    let from = From::parse(&source)?;
    let mut filled = from.read(state, now, Some(RECENT)).map_err(SettingsError::Invalid)?;
    // The regular hours changed, or there is a gap to the days that are saved: only a full
    // answer says which of the earlier days had which hours.
    let calendar = session::calendar(&saved);
    let gap = date(&saved, COVERS_TO).is_none_or(|to| to < filled.from);
    if gap || (&filled.calendar.time_zone, &filled.calendar.hours) != (&calendar.time_zone, &calendar.hours) {
        filled = from.read(state, now, None).map_err(SettingsError::Invalid)?;
    }
    if find(state, name)?.str(SOURCE) != source {
        return Err(SettingsError::Conflict(format!("the calendar {name} was changed in the meantime")));
    }
    save(state, name, &source, &filled, now)
}

fn find(state: &AppState, name: &str) -> Res<Resolved> {
    state.settings.connection(SECTION, name).ok_or_else(|| SettingsError::NotFound(format!("there is no trading calendar named `{name}`")))
}

fn date(c: &Resolved, key: &str) -> Option<NaiveDate> {
    c.str(key).parse().ok()
}

fn save(state: &AppState, name: &str, source: &str, filled: &Filled, now: i64) -> Res<Value> {
    let saved = state.settings.connection(SECTION, name);
    let before = saved.as_ref().map(session::calendar).unwrap_or_default();
    let c = filled.into_calendar(&before);
    // The days it had from the same provider still count as covered.
    let old = saved.as_ref().filter(|s| s.str(SOURCE) == source && before.time_zone == c.time_zone);
    let (had_from, had_to) = (old.and_then(|s| date(s, COVERS_FROM)), old.and_then(|s| date(s, COVERS_TO)));
    let joined = had_to.is_some_and(|to| to >= filled.from);
    let from = had_from.filter(|_| joined).map_or(filled.from, |d| d.min(filled.from));
    let to = had_to.filter(|_| joined).map_or(filled.to, |d| d.max(filled.to));
    let mut values = Map::new();
    let mut set = |k: &str, v: Value| values.insert(k.to_owned(), v);
    set("time_zone", c.time_zone.clone().into());
    set("hours", json!(c.hours));
    set("closed", json!(c.closed));
    set("special", json!(c.special));
    set(SOURCE, source.into());
    set(FILLED_AT, now.into());
    set(COVERS_FROM, from.to_string().into());
    set(COVERS_TO, to.to_string().into());
    match saved {
        Some(_) => state.settings.update_connection(SECTION, name, None, None, &values)?,
        None => {
            // The first calendar is for every symbol, so that a strategy can use it right away.
            let taken = state.settings.connections(SECTION).iter().any(|c| c.bool("default"));
            values.insert("default".into(), (!taken).into());
            state.settings.add_connection(SECTION, name, KIND, &values)?
        }
    };
    lock(&state.calendars.problems).remove(name);
    let default = state.settings.connection(SECTION, name).is_some_and(|c| c.bool("default"));
    Ok(json!({ "name": name, "from": from.to_string(), "to": to.to_string(), "default": default }))
}

/// Refreshes the calendars whose turn it is.
pub fn refresh_due(state: &AppState, now: i64) {
    for c in state.settings.connections(SECTION).iter().filter(|c| !c.str(SOURCE).is_empty()) {
        let failed = lock(&state.calendars.problems).get(&c.name).map(|p| p.at);
        if now - c.int(FILLED_AT) < FRESH || failed.is_some_and(|at| now - at < RETRY) {
            continue;
        }
        if let Err(e) = refresh(state, &c.name, now) {
            eprintln!("warning: the trading calendar {} was not refreshed and stays as it is: {e}", c.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tests::state;
    use ezt_broker::fake::{FakeServer, Flavor};

    /// 2026-12-26 16:00 UTC
    const NOW: i64 = 1_798_300_800;
    const DAY: i64 = 24 * HOUR;

    fn example(file: &str) -> Value {
        let path = format!("{}/../../examples/{file}.json", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// The example's mapping. `old` is how it was saved before calendars could be filled.
    fn mapping(file: &str, old: bool) -> Value {
        let mut m = example(file)["configs"][0]["body"].clone();
        if old {
            assert!(m.as_object_mut().unwrap().remove("trading_hours").is_some(), "{file}");
        }
        m
    }

    /// A brokerage connection `paper` at a stand-in.
    fn broker(state: &AppState, api: &str, old: bool, server: &FakeServer) {
        let b = state.live.brokers();
        b.save_mapping(&mapping(&format!("brokers/{api}"), old)).unwrap();
        let credentials = match api {
            "alpaca" => json!({ "key_id": "key-123", "secret_key": "secret-456" }),
            _ => json!({ "token": "key-123", "account": "ACC1" }),
        };
        let mut values = json!({ "environment": "paper", "base_url": server.url() });
        for (k, v) in credentials.as_object().unwrap() {
            values[format!("credentials.{k}")] = v.clone();
        }
        b.save_connection(&json!({ "name": "paper", "type": api, "values": values })).unwrap();
    }

    fn saved(state: &AppState, name: &str) -> Resolved {
        state.settings.connection(SECTION, name).unwrap()
    }

    fn choice(state: &AppState, id: &str) -> Value {
        overview(state)["sources"].as_array().unwrap().iter().find(|s| s["id"] == id).cloned().unwrap_or_default()
    }

    fn from(source: &str) -> Fill {
        Fill { source: source.into(), ..Default::default() }
    }

    #[test]
    fn a_brokerage_that_was_connected_before_fills_a_calendar() {
        for (api, flavor, calls) in [("alpaca", Flavor::Alpaca, 1), ("tradier", Flavor::Tradier, 25)] {
            let dir = tempfile::tempdir().unwrap();
            let st = state(dir.path());
            let server = FakeServer::start(flavor, "key-123", "ACC1", 1_000.0);
            broker(&st, api, true, &server);
            // the person changed something in the mapping, which has to stay
            let mut mine = st.live.brokers().mapping_json(api).unwrap();
            mine["description"] = "mine".into();
            st.live.brokers().save_mapping(&mine).unwrap();
            let c = choice(&st, "broker:paper");
            assert_eq!((&c["ready"], &c["can"], &c["upgrade"], &c["calendar"]), (&json!(true), &json!(false), &json!(true), &json!("us-stocks")), "{api}: {c}");

            let r = fill(&st, &from("broker:paper"), NOW).unwrap();
            assert_eq!((&r["name"], &r["default"]), (&json!("us-stocks"), &json!(true)), "{api}: {r}");
            let c = choice(&st, "broker:paper");
            assert_eq!((&c["can"], &c["upgrade"]), (&json!(true), &json!(false)), "{api}: {c}");
            let after = st.live.brokers().mapping_json(api).unwrap();
            mine["trading_hours"] = mapping(&format!("brokers/{api}"), false)["trading_hours"].clone();
            assert_eq!(after, mine, "{api}: only that part is added");
            assert!(server.requests().len() <= calls, "{api}: {:?}", server.requests());

            let us = saved(&st, "us-stocks");
            assert_eq!((us.str("time_zone").as_str(), us.list("hours")), ("America/New_York", vec!["Mon-Fri 09:30-16:00".to_owned()]), "{api}");
            assert!(us.list("closed").contains(&"2026-12-25".to_owned()) && us.list("special").contains(&"2026-12-24 09:30-13:00".to_owned()), "{api}: {us:?}");
            assert!(us.list("closed").contains(&"2027-05-31".to_owned()), "{api}: the coming year too");
            // a strategy that reads `session` gets it for any symbol
            let chosen = session::Calendars::read(&st.settings).choose(None, "ACME").unwrap().unwrap();
            assert_eq!(chosen.name, "us-stocks");
        }
    }

    #[test]
    fn a_market_data_provider_fills_a_calendar() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let server = FakeServer::start(Flavor::Tradier, "tok-9", "ACC1", 1_000.0);
        let data = st.live.data();
        let mut m = mapping("data-providers/tradier", true);
        data.save(&m).unwrap();
        assert_eq!(choice(&st, "data:tradier")["upgrade"], true);
        // its real address in place of its sandbox: it is known by its name
        m["base_url"] = server.url().into();
        m["min_request_interval_ms"] = 0.into();
        data.save(&m).unwrap();
        let c = choice(&st, "data:tradier");
        assert_eq!((&c["upgrade"], &c["ready"]), (&json!(true), &json!(false)), "{c}");
        let e = fill(&st, &from("data:tradier"), NOW).unwrap_err().to_string();
        assert!(e.contains("TRADIER_TOKEN"), "{e}");
        data.set_key("tradier", "TRADIER_TOKEN", "tok-9").unwrap();
        fill(&st, &Fill { name: Some("floor".into()), ..from("data:tradier") }, NOW).unwrap();
        assert!(saved(&st, "floor").list("closed").contains(&"2026-12-25".to_owned()));

        // One that has no such part, and that Studio knows none for.
        data.save(&example("data-providers/twelvedata")["configs"][0]["body"]).unwrap();
        let c = choice(&st, "data:twelvedata");
        assert_eq!((&c["can"], &c["upgrade"]), (&json!(false), &json!(false)), "{c}");
        assert!(fill(&st, &from("data:twelvedata"), NOW).unwrap_err().to_string().contains("`trading_hours`"));
        for wrong in ["", "tradier", "data:", "file:x"] {
            assert!(matches!(fill(&st, &from(wrong), NOW), Err(SettingsError::Invalid(_))), "{wrong}");
        }
    }

    #[test]
    fn a_refresh_that_fails_leaves_the_calendar_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let server = FakeServer::start(Flavor::Alpaca, "key-123", "", 1_000.0);
        broker(&st, "alpaca", false, &server);
        fill(&st, &from("broker:paper"), NOW).unwrap();
        let before = saved(&st, "us-stocks");
        let asked = || server.requests().len();

        // not yet
        let n = asked();
        refresh_due(&st, NOW + 19 * HOUR);
        assert_eq!(asked(), n);
        // the key no longer works
        st.live.brokers().save_connection(&json!({ "name": "paper", "type": "alpaca", "values": { "credentials.key_id": "revoked-key" } })).unwrap();
        refresh_due(&st, NOW + DAY);
        assert_eq!(saved(&st, "us-stocks").values, before.values);
        let p = overview(&st)["problems"]["us-stocks"].clone();
        assert_eq!(p["at"], NOW + DAY, "{p}");
        assert!(!p.to_string().contains("revoked-key") && !p.to_string().contains("secret-456"), "{p}");
        // it waits before it tries again, and then it works
        st.live.brokers().save_connection(&json!({ "name": "paper", "type": "alpaca", "values": { "credentials.key_id": "key-123" } })).unwrap();
        let n = asked();
        refresh_due(&st, NOW + DAY + 5 * HOUR);
        assert_eq!(asked(), n);
        refresh_due(&st, NOW + DAY + 6 * HOUR);
        assert_eq!(asked(), n + 1, "the last month and the days ahead, in one request");
        assert_eq!(overview(&st)["problems"], json!({}));
        let after = saved(&st, "us-stocks");
        assert_eq!(after.int(FILLED_AT), NOW + DAY + 6 * HOUR);
        assert!(after.list("closed").starts_with(&before.list("closed")), "the earlier days stay: {:?}", after.list("closed"));
        assert_eq!((after.list("special"), after.str(COVERS_FROM)), (before.list("special"), before.str(COVERS_FROM)));

        // The connection is gone: the same.
        st.live.brokers().delete_connection("paper").unwrap();
        assert!(refresh(&st, "us-stocks", NOW + 3 * DAY).is_err());
        assert_eq!(saved(&st, "us-stocks").values, after.values);
    }

    #[test]
    fn hours_that_changed_are_asked_for_in_full() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let server = FakeServer::start(Flavor::Alpaca, "key-123", "", 1_000.0);
        broker(&st, "alpaca", false, &server);
        fill(&st, &from("broker:paper"), NOW).unwrap();
        let change = |v: Value| st.settings.update_connection(SECTION, "us-stocks", None, None, v.as_object().unwrap()).unwrap();
        change(json!({ "hours": ["Mon-Fri 09:30-15:00"], "closed": ["2020-01-01"] }));
        let n = server.requests().len();
        refresh(&st, "us-stocks", NOW + DAY).unwrap();
        assert_eq!(server.requests().len(), n + 2);
        let us = saved(&st, "us-stocks");
        assert_eq!(us.list("hours"), ["Mon-Fri 09:30-16:00"]);
        assert!(us.list("closed").contains(&"2026-01-19".to_owned()) && us.list("closed").contains(&"2020-01-01".to_owned()), "{:?}", us.list("closed"));
        // Studio was off for years: the days between are asked for too.
        change(json!({ COVERS_TO: "2026-02-01" }));
        let n = server.requests().len();
        refresh(&st, "us-stocks", NOW + DAY).unwrap();
        assert_eq!(server.requests().len(), n + 2);
    }

    #[test]
    fn a_calendar_of_ones_own_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let server = FakeServer::start(Flavor::Alpaca, "key-123", "", 1_000.0);
        broker(&st, "alpaca", false, &server);
        st.settings.import(&example("calendars/us-stocks")).unwrap();
        let own = saved(&st, "us-stocks");
        refresh_due(&st, NOW + 1_000 * DAY);
        assert!(matches!(refresh(&st, "us-stocks", NOW), Err(SettingsError::Invalid(_))));
        assert!(matches!(fill(&st, &from("broker:paper"), NOW), Err(SettingsError::Conflict(_))));
        assert!(server.requests().is_empty(), "{:?}", server.requests());
        assert_eq!(saved(&st, "us-stocks").values, own.values);

        // With a yes, it is filled: the days the provider does not speak for stay.
        let all = Fill { replace: true, ..from("broker:paper") };
        let r = fill(&st, &all, NOW).unwrap();
        let filled = saved(&st, "us-stocks");
        assert!(r["to"].as_str().unwrap() < "2028-01-17" && filled.list("closed").contains(&"2028-01-17".to_owned()), "{r}");
        assert!(filled.bool("default"));
        // The file and the form can still change it, and it can stop following.
        let stop = json!({ SOURCE: null, FILLED_AT: null, COVERS_FROM: null, COVERS_TO: null, "closed": ["2026-12-28"] });
        st.settings.update_connection(SECTION, "us-stocks", None, None, stop.as_object().unwrap()).unwrap();
        let n = server.requests().len();
        refresh_due(&st, NOW + 1_000 * DAY);
        assert_eq!((server.requests().len(), saved(&st, "us-stocks").list("closed")), (n, vec!["2026-12-28".to_owned()]));
        // A second calendar does not take over the symbols of the first.
        let r = fill(&st, &Fill { name: Some("other".into()), ..from("broker:paper") }, NOW).unwrap();
        assert_eq!(r["default"], false);
    }
}
