//! Trading hours from an API: a mapping's `trading_hours` part, and the reader that turns the
//! replies into a [`Calendar`].
//!
//! APIs answer in one of two ways. Some list every trading day with its hours; the weekly hours
//! are then worked out from the list. Others list only the days that differ (holidays and half
//! days); the mapping then says what the weekly hours are, or where the reply has them.
//! Market-data and brokerage mappings share this part, so a request is made by the caller.

use crate::calendar::Calendar;
use crate::json::{self, matches, pick, text};
use crate::spec::Request;
use crate::time::Tz;
use chrono::{DateTime, Datelike, Days, Months, NaiveDate, Timelike};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// How far back a calendar is asked for, when the mapping does not say.
const DAYS_BACK: u32 = 730;
/// How far ahead. APIs that know less simply answer with less.
const DAYS_AHEAD: u32 = 365;
const MAX_DAYS: u32 = 3_700;
const DAY_NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const PLACEHOLDERS: [&str; 4] = ["start", "end", "year", "month"];

/// Where an API says when its market is open.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TradingHours {
    /// What to call the calendar in Settings, unless the person gives it another name, e.g.
    /// `us-stocks`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `at` is the list of days. Placeholders: `{start} {end}` (`YYYY-MM-DD`), or `{year}` with or
    /// without `{month}` for an API that answers one year or one month at a time.
    #[serde(flatten)]
    pub request: Request,
    /// The market's own time zone (IANA name). Times with an offset are converted to it.
    pub time_zone: String,
    /// Fields of one day (paths inside each element of the list at `at`).
    pub map: DayMap,
    /// Use only the days that meet this condition, e.g. `exchange=NYSE`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// Condition that marks a day without a session, e.g. `status=closed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_when: Option<String>,
    /// The API lists only the days that differ, and these are the regular hours:
    /// `Mon-Fri 09:30-16:00`. Without `hours` and `regular` it lists every trading day, and a
    /// day it leaves out is closed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hours: Vec<String>,
    /// Like `hours`, for an API whose reply has the regular hours too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regular: Option<Regular>,
    /// How many days back to ask for when a calendar is filled for the first time (default 730).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days_back: Option<u32>,
    /// How many days ahead to ask for (default 365).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days_ahead: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DayMap {
    /// `YYYY-MM-DD`, with or without a time after it. `$key` when the list is an object whose
    /// keys are the dates.
    pub date: String,
    /// `09:30`, `0930`, `09:30:00` or a full time with its offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<String>,
}

/// Paths in the whole reply.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Regular {
    /// Such as `Mon, Tue, Wed, Thu, Fri` or `Mon-Fri`.
    pub days: String,
    pub open: String,
    pub close: String,
}

/// A request that did not work.
#[derive(Debug, Clone, PartialEq)]
pub struct Failed {
    /// The API itself said no to this request (rather than being out of reach, or refusing the
    /// key). Far-off months can be refused like this; the calendar then ends before them.
    pub refused: bool,
    pub message: String,
}

/// What an API answered.
#[derive(Debug, Clone, PartialEq)]
pub struct Filled {
    pub calendar: Calendar,
    /// The first and last date the answer speaks for. Other dates are not known to differ.
    pub from: NaiveDate,
    pub to: NaiveDate,
}

/// Minutes from the date's midnight; the open is negative when it was the evening before.
type Span = (i64, i64);

/// What a reply says about one day.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Day {
    closed: bool,
    open: Option<i64>,
    close: Option<i64>,
}

fn clock_text(minute: i64) -> String {
    let m = if minute < 0 { minute + 1_440 } else { minute };
    format!("{:02}:{:02}", m / 60, m % 60)
}

fn span_text((open, close): Span) -> String {
    format!("{}-{}", clock_text(open), clock_text(close))
}

fn make_span(open: i64, close: i64) -> Span {
    if close <= open { (open - 1_440, close) } else { (open, close) }
}

/// Minutes after midnight on the market's clock.
fn minute_of(v: &Value, tz: Tz) -> Option<i64> {
    let t = text(v)?;
    let t = t.trim();
    if t.len() > 8 {
        let at = DateTime::parse_from_rfc3339(t).ok()?.with_timezone(&tz);
        return Some(i64::from(at.hour() * 60 + at.minute()));
    }
    let (h, m) = match t.split_once(':') {
        Some((h, rest)) => (h, rest.split(':').next()?),
        None if (3..=4).contains(&t.len()) && t.is_ascii() => t.split_at(t.len() - 2),
        None => return None,
    };
    let number = |s: &str| s.bytes().all(|b| b.is_ascii_digit()).then(|| s.parse::<i64>().ok()).flatten();
    let (h, m) = (number(h)?, number(m)?);
    (m < 60 && h * 60 + m <= 1_440).then_some(h * 60 + m)
}

fn date_of(v: &Value) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text(v)?.trim().get(..10)?, "%Y-%m-%d").ok()
}

/// The hours of each weekday, from lines like `Mon-Fri 09:30-16:00`.
fn week_of(lines: &[String]) -> Result<[Option<Span>; 7], String> {
    let c = Calendar { time_zone: "UTC".into(), hours: lines.to_vec(), ..Default::default() };
    Ok(c.schedule()?.week())
}

/// The other way round, with neighbouring days that have the same hours on one line.
fn week_lines(week: &[Option<Span>; 7]) -> Vec<String> {
    let mut out = vec![];
    let mut d = 0;
    while d < 7 {
        let Some(hours) = week[d] else {
            d += 1;
            continue;
        };
        let last = (d..7).take_while(|i| week[*i] == Some(hours)).last().unwrap_or(d);
        let days = if last == d { DAY_NAMES[d].to_owned() } else { format!("{}-{}", DAY_NAMES[d], DAY_NAMES[last]) };
        out.push(format!("{days} {}", span_text(hours)));
        d = last + 1;
    }
    out
}

fn index(d: NaiveDate) -> usize {
    d.weekday().num_days_from_monday() as usize
}

impl TradingHours {
    /// Whether the API lists only the days that differ from the regular hours.
    fn exceptions_only(&self) -> bool {
        !self.hours.is_empty() || self.regular.is_some()
    }

    fn uses(&self, name: &str) -> bool {
        let p = format!("{{{name}}}");
        self.request.path.contains(&p) || self.request.query.values().any(|v| v.contains(&p)) || self.request.body.as_ref().is_some_and(|b| b.to_string().contains(&p))
    }

    /// Checks everything but the request's address, which has the rules of the mapping it is in.
    pub fn check(&self) -> Result<(), String> {
        let vars: BTreeMap<&str, String> = PLACEHOLDERS.iter().map(|p| (*p, String::new())).collect();
        json::render(&self.request.path, &vars).map_err(|e| format!("`trading_hours.path`: {e}"))?;
        for v in self.request.query.values() {
            json::render(v, &vars).map_err(|e| format!("`trading_hours.query`: {e}"))?;
        }
        if let Some(b) = &self.request.body {
            json::render_value(b, &vars).map_err(|e| format!("`trading_hours.body`: {e}"))?;
        }
        if self.name.as_deref().is_some_and(|n| n.is_empty() || n.len() > 40 || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')) {
            return Err("`trading_hours.name` has 1 to 40 letters, digits, `-` or `_`".into());
        }
        if self.uses("month") && !self.uses("year") {
            return Err("`trading_hours`: `{month}` needs `{year}` too".into());
        }
        self.time_zone.parse::<Tz>().map_err(|_| format!("`trading_hours.time_zone`: `{}` is not a time zone name like Europe/London", self.time_zone))?;
        if !self.hours.is_empty() {
            if self.regular.is_some() {
                return Err("`trading_hours`: give `hours` or `regular`, not both".into());
            }
            week_of(&self.hours).map_err(|e| format!("`trading_hours.hours`: {e}"))?;
        }
        let named = |p: &Option<String>| p.as_deref().is_some_and(|p| !p.trim().is_empty());
        if self.map.date.trim().is_empty() {
            return Err("`trading_hours.map` needs `date`".into());
        }
        if self.exceptions_only() {
            if self.closed_when.is_none() && !named(&self.map.open) && !named(&self.map.close) {
                return Err("`trading_hours` needs `closed_when`, or `open` or `close` in its `map`".into());
            }
        } else if !named(&self.map.open) || !named(&self.map.close) {
            return Err("`trading_hours.map` needs `open` and `close`".into());
        }
        for (what, d) in [("days_back", self.days_back), ("days_ahead", self.days_ahead)] {
            if d.is_some_and(|d| d > MAX_DAYS) {
                return Err(format!("`trading_hours.{what}` is at most {MAX_DAYS}"));
            }
        }
        Ok(())
    }

    /// The days in a reply. A day that cannot be read is an error: leaving it out would say it
    /// is an ordinary day, or a closed one.
    fn days(&self, reply: &Value, tz: Tz) -> Result<BTreeMap<NaiveDate, Day>, String> {
        let at = self.request.at.as_deref();
        let rows: Vec<Value> = if self.map.date.contains("$key") {
            let found = pick(reply, at.unwrap_or_default());
            let entries = found.and_then(Value::as_object).into_iter().flatten();
            entries
                .map(|(k, v)| {
                    let mut row = if v.is_object() { v.clone() } else { serde_json::json!({ "value": v }) };
                    row["$key"] = k.as_str().into();
                    row
                })
                .collect()
        } else {
            json::list_at(reply, at)
        };
        let mut out = BTreeMap::new();
        for row in rows {
            if self.when.as_deref().is_some_and(|w| !matches(&row, w)) {
                continue;
            }
            let short = || row.to_string().chars().take(160).collect::<String>();
            let date = pick(&row, &self.map.date).and_then(date_of).ok_or_else(|| format!("a day in the reply has no date: {}", short()))?;
            let time = |path: &Option<String>| -> Result<Option<i64>, String> {
                let Some(v) = path.as_deref().and_then(|p| pick(&row, p)).filter(|v| v.as_str() != Some("")) else { return Ok(None) };
                minute_of(v, tz).map(Some).ok_or_else(|| format!("the hours of {date} are not understood: {}", short()))
            };
            let closed = self.closed_when.as_deref().is_some_and(|c| matches(&row, c));
            let day = if closed { Day { closed, open: None, close: None } } else { Day { closed, open: time(&self.map.open)?, close: time(&self.map.close)? } };
            if !closed && !self.exceptions_only() && (day.open.is_none() || day.close.is_none()) {
                return Err(format!("{date} has no hours and is not marked as closed: {}", short()));
            }
            out.insert(date, day);
        }
        Ok(out)
    }

    /// Every day the API lists around `today`, with the last reply (for `regular`).
    fn ask(&self, start: NaiveDate, today: NaiveDate, end: NaiveDate, tz: Tz, ask: &mut dyn FnMut(&BTreeMap<&str, String>) -> Result<Value, Failed>) -> Result<(BTreeMap<NaiveDate, Day>, Value), String> {
        let vars = |from: NaiveDate, to: NaiveDate| {
            BTreeMap::from([("start", from.to_string()), ("end", to.to_string()), ("year", from.year().to_string()), ("month", from.month().to_string())])
        };
        if !self.uses("year") {
            let reply = ask(&vars(start, end)).map_err(|e| e.message)?;
            return Ok((self.days(&reply, tz)?, reply));
        }
        // One year or one month at a time: first the one we are in, which has to work, then on
        // to the end and back to the start for as long as the API knows the days.
        let months = Months::new(if self.uses("month") { 1 } else { 12 });
        let first = if self.uses("month") { today.with_day(1) } else { today.with_ordinal(1) }.ok_or("the date is out of range")?;
        let piece = |from: NaiveDate| from.checked_add_months(months).and_then(|d| d.pred_opt()).map(|to| (from, to));
        let mut one = |from: NaiveDate| -> Result<Result<(BTreeMap<NaiveDate, Day>, Value), String>, String> {
            let (from, to) = piece(from).ok_or("the date is out of range")?;
            let reply = match ask(&vars(from, to)) {
                Ok(v) => v,
                Err(e) if e.refused => return Ok(Err(e.message)),
                Err(e) => return Err(e.message),
            };
            let mut days = self.days(&reply, tz)?;
            // An API can answer with this month whatever it was asked.
            days.retain(|d, _| (from..=to).contains(d));
            Ok(Ok((days, reply)))
        };
        let (mut all, reply) = one(first)??;
        if all.is_empty() {
            return Ok((all, reply));
        }
        let ahead = std::iter::successors(first.checked_add_months(months), |d| d.checked_add_months(months)).take_while(|d| *d <= end);
        let back = std::iter::successors(first.checked_sub_months(months), |d| d.checked_sub_months(months)).take_while(|d| piece(*d).is_some_and(|(_, to)| to >= start));
        for direction in [ahead.collect::<Vec<_>>(), back.collect()] {
            for from in direction {
                match one(from)? {
                    Ok((days, _)) if !days.is_empty() => all.extend(days),
                    _ => break,
                }
            }
        }
        Ok((all, reply))
    }

    /// Asks for the days around `now` (Unix seconds) and makes a calendar of them. `days_back`
    /// replaces the mapping's own, for a calendar that has the earlier days already.
    pub fn read(&self, now: i64, days_back: Option<u32>, ask: &mut dyn FnMut(&BTreeMap<&str, String>) -> Result<Value, Failed>) -> Result<Filled, String> {
        let tz: Tz = self.time_zone.parse().map_err(|_| format!("`{}` is not a time zone", self.time_zone))?;
        let today = DateTime::from_timestamp(now, 0).ok_or("the date is out of range")?.with_timezone(&tz).date_naive();
        let away = |n: u32| Days::new(u64::from(n.min(MAX_DAYS)));
        let start = today.checked_sub_days(away(days_back.or(self.days_back).unwrap_or(DAYS_BACK))).ok_or("the date is out of range")?;
        let end = today.checked_add_days(away(self.days_ahead.unwrap_or(DAYS_AHEAD))).ok_or("the date is out of range")?;
        let (days, reply) = self.ask(start, today, end, tz, ask)?;
        let (Some((&from, _)), Some((&to, _))) = (days.first_key_value(), days.last_key_value()) else {
            return Err("the reply lists no trading days".into());
        };
        let (week, closed, special) = if self.exceptions_only() { self.differing(&days, &reply)? } else { listed(&days, from, to)? };
        let calendar = Calendar {
            name: self.name.clone().unwrap_or_default(),
            time_zone: self.time_zone.clone(),
            hours: week_lines(&week),
            closed: closed.iter().map(NaiveDate::to_string).collect(),
            special: special.iter().map(|(d, s)| format!("{d} {}", span_text(*s))).collect(),
        };
        calendar.schedule()?;
        Ok(Filled { calendar, from, to })
    }

    /// The calendar of an API that lists only the days that differ.
    fn differing(&self, days: &BTreeMap<NaiveDate, Day>, reply: &Value) -> Result<Parts, String> {
        let week = match &self.regular {
            None => week_of(&self.hours)?,
            Some(r) => {
                let get = |path: &str, what: &str| pick(reply, path).cloned().ok_or_else(|| format!("the reply has no regular {what} (`{path}`)"));
                let clock = |v: Value| minute_of(&v, chrono_tz::UTC).ok_or_else(|| format!("the regular hours are not understood: {v}"));
                let hours = span_text(make_span(clock(get(&r.open, "open")?)?, clock(get(&r.close, "close")?)?));
                let names = text(&get(&r.days, "days")?).unwrap_or_default();
                week_of(&names.split(',').map(str::trim).filter(|d| !d.is_empty()).map(|d| format!("{d} {hours}")).collect::<Vec<_>>())?
            }
        };
        let (mut closed, mut special) = (vec![], vec![]);
        for (d, day) in days {
            let usual = week[index(*d)];
            if day.closed {
                closed.extend(usual.map(|_| *d));
                continue;
            }
            let hours = match (day.open, day.close, usual) {
                (Some(o), Some(c), _) => make_span(o, c),
                (Some(o), None, Some(u)) => make_span(o, u.1),
                (None, Some(c), Some(u)) => make_span(u.0.rem_euclid(1_440), c),
                _ => continue,
            };
            if usual != Some(hours) {
                special.push((*d, hours));
            }
        }
        Ok((week, closed, special))
    }
}

/// The weekly hours, the closed dates, and the dates with other hours.
type Parts = ([Option<Span>; 7], Vec<NaiveDate>, Vec<(NaiveDate, Span)>);

/// The calendar of an API that lists every trading day: a day between the first and the last
/// that is not in the list is closed.
fn listed(days: &BTreeMap<NaiveDate, Day>, from: NaiveDate, to: NaiveDate) -> Result<Parts, String> {
    let hours = |d: NaiveDate| days.get(&d).filter(|x| !x.closed).and_then(|x| Some(make_span(x.open?, x.close?)));
    let all = || from.iter_days().take_while(|d| *d <= to);
    // The regular hours are what most days of the last year have, so hours that changed long
    // ago stay with the old dates and do not count for the coming ones.
    let recent = to.checked_sub_days(Days::new(364)).unwrap_or(from).max(from);
    let mut week = [None; 7];
    for (i, regular) in week.iter_mut().enumerate() {
        let mut counts: HashMap<Option<Span>, usize> = HashMap::new();
        for d in all().filter(|d| *d >= recent && index(*d) == i) {
            *counts.entry(hours(d)).or_default() += 1;
        }
        let closed = counts.remove(&None).unwrap_or(0);
        let open: usize = counts.values().sum();
        if open > closed {
            *regular = counts.into_iter().max_by_key(|(h, n)| (*n, *h)).and_then(|(h, _)| h);
        }
    }
    if week.iter().all(Option::is_none) {
        return Err("the reply lists no trading days".into());
    }
    let (mut closed, mut special) = (vec![], vec![]);
    for d in all() {
        match (hours(d), week[index(d)]) {
            (None, Some(_)) => closed.push(d),
            (Some(h), usual) if usual != Some(h) => special.push((d, h)),
            _ => {}
        }
    }
    Ok((week, closed, special))
}

impl Filled {
    /// `saved` with this answer in it: the regular hours and every date the answer speaks for are
    /// replaced, the other dates stay as they are.
    pub fn into_calendar(&self, saved: &Calendar) -> Calendar {
        let mut c = self.calendar.clone();
        c.name = saved.name.clone();
        if saved.time_zone.trim() != c.time_zone {
            return c;
        }
        let outside = |line: &&String| line.trim().get(..10).and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()).is_some_and(|d| d < self.from || d > self.to);
        c.closed.extend(saved.closed.iter().filter(outside).cloned());
        c.special.extend(saved.special.iter().filter(outside).cloned());
        for list in [&mut c.closed, &mut c.special] {
            list.sort();
            list.dedup();
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_798_300_800; // 2026-12-26 16:00 UTC, a Saturday

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    /// An exchange that opens at nine, Monday to Friday, but not on some days.
    fn row(day: NaiveDate) -> Option<Value> {
        let s = day.to_string();
        match (index(day), s.as_str()) {
            (5 | 6, _) if s != "2026-10-03" => None,
            (_, "2026-12-25" | "2027-01-01") => None,
            (_, "2026-12-24") => Some(json!({"date": s, "open": "09:00", "close": "13:00"})),
            _ if day < d("2026-01-01") => Some(json!({"date": s, "open": "10:00", "close": "16:00"})),
            _ => Some(json!({"date": s, "open": "09:00", "close": "17:30"})),
        }
    }

    fn spec(v: Value) -> TradingHours {
        let t: TradingHours = serde_json::from_value(v).unwrap();
        t.check().unwrap();
        t
    }

    fn ranged() -> TradingHours {
        spec(json!({"path": "/days", "query": {"from": "{start}", "to": "{end}"}, "time_zone": "Europe/London", "map": {"date": "date", "open": "open", "close": "close"}}))
    }

    fn between(v: &BTreeMap<&str, String>) -> Value {
        d(&v["start"]).iter_days().take_while(|x| *x <= d(&v["end"])).filter_map(row).collect::<Vec<_>>().into()
    }

    #[test]
    fn a_list_of_trading_days_becomes_weekly_hours_and_the_days_that_differ() {
        let t = ranged();
        let got = t.read(NOW, Some(200), &mut |v| Ok(between(v))).unwrap();
        assert_eq!(got.calendar.hours, ["Mon-Fri 09:00-17:30"]);
        assert_eq!(got.calendar.closed, ["2026-12-25", "2027-01-01"]);
        assert_eq!(got.calendar.special, ["2026-10-03 09:00-17:30", "2026-12-24 09:00-13:00"], "a Saturday it opened, and a half day");
        assert_eq!((got.from, got.to), (d("2026-06-09"), d("2027-12-24")), "the first and last day it lists");

        // Hours that changed a year ago stay with the days that had them.
        let got = t.read(NOW, Some(730), &mut |v| Ok(between(v))).unwrap();
        assert_eq!(got.calendar.hours, ["Mon-Fri 09:00-17:30"]);
        assert!(got.calendar.special.contains(&"2025-06-02 10:00-16:00".to_owned()));
        let s = got.calendar.schedule().unwrap();
        assert_eq!(s.session(d("2025-06-02")).map(|x| x.1 - x.0), Some(6 * 3600), "a day of the old hours");
    }

    #[test]
    fn a_failed_or_odd_reply_is_an_error_and_never_an_empty_calendar() {
        let t = ranged();
        let read = |v: Value| t.read(NOW, None, &mut |_| Ok(v.clone())).unwrap_err();
        assert!(read(json!([])).contains("no trading days"));
        assert!(read(Value::Null).contains("no trading days"));
        assert!(read(json!([{"date": "2026-12-28"}])).contains("has no hours"));
        assert!(read(json!([{"date": "soon", "open": "09:00", "close": "17:00"}])).contains("no date"));
        assert!(read(json!([{"date": "2026-12-28", "open": "nine", "close": "17:00"}])).contains("not understood"));
        for refused in [true, false] {
            let e = t.read(NOW, None, &mut |_| Err(Failed { refused, message: "your plan does not include this".into() })).unwrap_err();
            assert_eq!(e, "your plan does not include this");
        }
    }

    #[test]
    fn months_are_asked_one_by_one_until_the_api_knows_no_more() {
        let t = spec(json!({"path": "/{year}/{month}", "at": "days", "time_zone": "Europe/London", "closed_when": "status=closed", "days_back": 60,
            "map": {"date": "date", "open": "open", "close": "close"}}));
        let month = |v: &BTreeMap<&str, String>| {
            let days = d(&v["start"]).iter_days().take_while(|x| *x <= d(&v["end"]));
            json!({"days": days.map(|x| row(x).unwrap_or(json!({"date": x.to_string(), "status": "closed"}))).collect::<Vec<_>>()})
        };
        let mut asked = vec![];
        let got = t
            .read(NOW, None, &mut |v| {
                asked.push(format!("{}/{}", v["year"], v["month"]));
                match asked.last().unwrap().as_str() {
                    "2027/3" => Err(Failed { refused: true, message: "not published yet".into() }),
                    _ => Ok(month(v)),
                }
            })
            .unwrap();
        assert_eq!(asked, ["2026/12", "2027/1", "2027/2", "2027/3", "2026/11", "2026/10"]);
        assert_eq!((got.from, got.to), (d("2026-10-01"), d("2027-02-28")));
        assert_eq!(got.calendar.closed, ["2026-12-25", "2027-01-01"]);
        // An API that answers with this month whatever it is asked is not believed about others.
        let this = month(&BTreeMap::from([("start", "2026-12-01".to_owned()), ("end", "2026-12-31".to_owned())]));
        let got = t.read(NOW, None, &mut |_| Ok(this.clone())).unwrap();
        assert_eq!((got.from, got.to), (d("2026-12-01"), d("2026-12-31")));
        // Out of reach in the middle: no calendar, rather than one that ends early.
        let mut n = 0;
        let e = t.read(NOW, None, &mut |v| {
            n += 1;
            if n == 3 { Err(Failed { refused: false, message: "cannot reach it".into() }) } else { Ok(month(v)) }
        });
        assert_eq!(e.unwrap_err(), "cannot reach it");
    }

    #[test]
    fn a_list_of_exceptions_uses_the_regular_hours() {
        let t = spec(json!({"path": "/holidays", "time_zone": "America/New_York", "when": "market=A", "hours": ["Mon-Fri 09:30-16:00"], "closed_when": "status=closed",
            "map": {"date": "date", "open": "open", "close": "close"}}));
        let reply = json!([
            {"date": "2027-01-01", "market": "A", "status": "closed"},
            {"date": "2027-01-02", "market": "A", "status": "closed"},
            {"date": "2027-01-04", "market": "B", "status": "closed"},
            {"date": "2027-01-05", "market": "A", "status": "bank holiday"},
            {"date": "2027-07-02", "market": "A", "status": "early", "open": "2027-07-02T13:30:00.000Z", "close": "2027-07-02T17:00:00.000Z"},
            {"date": "2027-11-26", "market": "A", "status": "early", "close": "1300"}
        ]);
        let got = t.read(NOW, None, &mut |_| Ok(reply.clone())).unwrap();
        assert_eq!(got.calendar.hours, ["Mon-Fri 09:30-16:00"]);
        assert_eq!(got.calendar.closed, ["2027-01-01"], "a Saturday is closed anyway");
        assert_eq!(got.calendar.special, ["2027-07-02 09:30-13:00", "2027-11-26 09:30-13:00"]);
        assert_eq!((got.from, got.to), (d("2027-01-01"), d("2027-11-26")));
    }

    #[test]
    fn an_answer_replaces_only_the_dates_it_speaks_for() {
        let saved = Calendar {
            name: "mine".into(),
            time_zone: "Europe/London".into(),
            hours: vec!["Mon-Fri 08:00-16:30".into()],
            closed: ["2025-12-25", "2026-12-28", "2028-12-25"].map(String::from).into(),
            special: vec!["2025-12-24 09:00-13:00".into(), "2026-12-29 09:00-13:00".into()],
        };
        let got = ranged().read(NOW, Some(30), &mut |v| Ok(between(v))).unwrap();
        let c = got.into_calendar(&saved);
        assert_eq!((c.name.as_str(), &c.hours[..]), ("mine", &["Mon-Fri 09:00-17:30".to_owned()][..]));
        assert_eq!(c.closed, ["2025-12-25", "2026-12-25", "2027-01-01", "2028-12-25"]);
        assert_eq!(c.special, ["2025-12-24 09:00-13:00", "2026-12-24 09:00-13:00"]);
        // Another time zone is another market: nothing of the old one is kept.
        let c = got.into_calendar(&Calendar { time_zone: "America/New_York".into(), ..saved });
        assert_eq!(c.closed, ["2026-12-25", "2027-01-01"]);
    }

    #[test]
    fn sessions_over_midnight_and_the_ways_times_are_written() {
        let t = spec(json!({"path": "/x", "time_zone": "America/Chicago", "map": {"date": "d", "open": "o", "close": "c"}}));
        let days: Vec<Value> = (0..7).map(|i| json!({"d": format!("2026-12-{}T00:00:00", 14 + i), "o": "1700", "c": "16:00:00"})).filter(|v| !v["d"].as_str().unwrap().contains("-19T")).collect();
        let got = t.read(NOW, None, &mut |_| Ok(days.clone().into())).unwrap();
        assert_eq!(got.calendar.hours, ["Mon-Fri 17:00-16:00", "Sun 17:00-16:00"]);
        let tz = chrono_tz::America::New_York;
        for (v, m) in [(json!("09:30"), Some(570)), (json!("0930"), Some(570)), (json!("2026-11-27T18:00:00Z"), Some(780)), (json!("24:00"), Some(1_440)), (json!("25:00"), None), (json!("9.30"), None), (json!("+9:30"), None), (json!(null), None)] {
            assert_eq!(minute_of(&v, tz), m, "{v}");
        }
    }

    #[test]
    fn a_mapping_that_cannot_work_is_refused() {
        let ok = json!({"path": "/x", "time_zone": "UTC", "map": {"date": "d", "open": "o", "close": "c"}});
        let bad = |change: Value| {
            let mut v = ok.clone();
            v.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
            serde_json::from_value::<TradingHours>(v).map_err(|e| e.to_string()).and_then(|t| t.check()).unwrap_err()
        };
        assert!(bad(json!({"time_zone": "Mars/Base"})).contains("time zone"));
        assert!(bad(json!({"map": {"date": "d", "open": "o"}})).contains("`open` and `close`"));
        assert!(bad(json!({"map": {"date": "d"}, "hours": ["Mon-Fri 09:30-16:00"]})).contains("closed_when"));
        assert!(bad(json!({"hours": ["Mon-Fri nine to five"]})).contains("trading_hours.hours"));
        assert!(bad(json!({"path": "/{symbol}"})).contains("symbol"));
        assert!(bad(json!({"path": "/{month}"})).contains("{year}"));
        assert!(bad(json!({"days_back": 99999})).contains("days_back"));
        assert!(bad(json!({"clsoed_when": "x=y"})).contains("clsoed_when"), "a typing mistake is not ignored");
    }
}
