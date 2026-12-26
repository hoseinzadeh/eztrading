//! Trading calendars: when a market is open, as data.
//!
//! A [`Calendar`] is what people write (in Settings, a test file or a bot's options): a time
//! zone, weekly hours, days it is closed and days with other hours. [`Calendar::schedule`] checks
//! it. A [`Schedule`] answers what a strategy's `session` reads for a bar, and writes the same
//! answers as a table for the C++ engine ([`Schedule::table`]).

use crate::time::Tz;
use chrono::{DateTime, Datelike, Days, Duration, LocalResult, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const DAY: i64 = 86_400;
const DAY_MINUTES: i64 = 1_440;
const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
/// More entries than any market needs; keeps a pasted file from filling memory.
const MAX_DATES: usize = 5_000;

/// A market's trading hours, as written by a person.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Calendar {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// IANA name, such as `Europe/London`.
    pub time_zone: String,
    /// `Mon-Fri 08:00-16:30`, `Sat 10:00-14:00`, or `24 hours`. A close at or before the open
    /// means the session opened the evening before.
    pub hours: Vec<String>,
    /// Days without a session: `2026-12-25`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed: Vec<String>,
    /// Days with other hours, such as half days: `2026-12-24 08:00-12:30`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub special: Vec<String>,
}

/// Minutes from the trading date's midnight; the open is negative when it was the evening before.
type Span = (i64, i64);

/// A checked [`Calendar`].
#[derive(Debug, Clone, PartialEq)]
pub struct Schedule {
    pub name: String,
    tz: Tz,
    week: [Option<Span>; 7],
    closed: BTreeSet<NaiveDate>,
    special: BTreeMap<NaiveDate, Span>,
}

/// What `session` reads for one bar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Moment {
    /// The trading date, `YYYY-MM-DD`.
    pub date: String,
    pub minute: i64,
    pub minutes_left: i64,
    pub is_open: bool,
    pub is_last_bar: bool,
}

fn clock(text: &str) -> Option<i64> {
    let (h, m) = text.trim().split_once(':')?;
    let digits = |s: &str| (1..=2).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(h) || m.len() != 2 || !digits(m) {
        return None;
    }
    let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
    (m < 60 && h * 60 + m <= DAY_MINUTES).then_some(h * 60 + m)
}

fn span(text: &str) -> Option<Span> {
    let (open, close) = text.split_once('-')?;
    let (open, close) = (clock(open)?, clock(close)?);
    if open == DAY_MINUTES {
        return None;
    }
    Some(if close <= open { (open - DAY_MINUTES, close) } else { (open, close) })
}

fn weekday(text: &str) -> Option<usize> {
    let t = text.trim().to_ascii_lowercase();
    let i = DAYS.iter().position(|d| t.starts_with(d))?;
    let full = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"][i];
    full.starts_with(&t).then_some(i)
}

fn date(text: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d").map_err(|_| format!("`{}` is not a date like 2026-12-25", text.trim()))
}

impl Calendar {
    /// Checks the calendar and makes it ready to use.
    pub fn schedule(&self) -> Result<Schedule, String> {
        let zone = self.time_zone.trim();
        let tz: Tz = zone.parse().map_err(|_| format!("`{zone}` is not a time zone name like Europe/London or UTC"))?;
        if self.closed.len() > MAX_DATES || self.special.len() > MAX_DATES {
            return Err(format!("a calendar takes at most {MAX_DATES} dates"));
        }
        let mut week = [None; 7];
        for line in &self.hours {
            let text = line.trim();
            let bad = || format!("`{text}` is not trading hours like `Mon-Fri 08:00-16:30` or `24 hours`");
            let (days, hours) = if text.eq_ignore_ascii_case("24 hours") {
                ((0..7).collect::<Vec<_>>(), (0, DAY_MINUTES))
            } else {
                let (days, hours) = text.split_once(char::is_whitespace).ok_or_else(bad)?;
                let days = match days.split_once('-') {
                    None => vec![weekday(days).ok_or_else(bad)?],
                    Some((a, b)) => {
                        let (a, b) = (weekday(a).ok_or_else(bad)?, weekday(b).ok_or_else(bad)?);
                        (0..7).map(|i| (a + i) % 7).take((b + 7 - a) % 7 + 1).collect()
                    }
                };
                (days, span(hours).ok_or_else(bad)?)
            };
            for d in days {
                if week[d].replace(hours).is_some() {
                    return Err(format!("{} has hours twice", DAYS[d]));
                }
            }
        }
        if week.iter().all(Option::is_none) && self.special.is_empty() {
            return Err("give the hours, like `Mon-Fri 08:00-16:30`, or `24 hours`".into());
        }
        let closed = self.closed.iter().map(|d| date(d)).collect::<Result<_, _>>()?;
        let mut special = BTreeMap::new();
        for line in &self.special {
            let text = line.trim();
            let bad = || format!("`{text}` is not a day with other hours like `2026-12-24 08:00-12:30`");
            let (d, hours) = text.split_once(char::is_whitespace).ok_or_else(bad)?;
            special.insert(date(d)?, span(hours).ok_or_else(bad)?);
        }
        if let Some(d) = special.keys().find(|d| BTreeSet::contains(&closed, d)) {
            return Err(format!("{d} is both closed and a day with other hours"));
        }
        Ok(Schedule { name: self.name.clone(), tz, week, closed, special })
    }
}

impl Schedule {
    /// The regular hours of each weekday, Monday first.
    pub(crate) fn week(&self) -> [Option<Span>; 7] {
        self.week
    }

    /// Unix seconds of a minute of the local day. When the clock jumps over that minute, the
    /// first moment after the jump counts.
    fn instant(&self, d: NaiveDate, minute: i64) -> Option<i64> {
        let local = d.and_hms_opt(0, 0, 0)? + Duration::minutes(minute);
        Some(match self.tz.from_local_datetime(&local) {
            LocalResult::Single(t) => t.timestamp(),
            LocalResult::Ambiguous(first, _) => first.timestamp(),
            LocalResult::None => {
                let later = (1..=4).find_map(|n| self.tz.from_local_datetime(&(local + Duration::minutes(30 * n))).earliest());
                later?.timestamp()
            }
        })
    }

    /// Open and close of a trading date in Unix seconds; `None` when there is no session.
    pub fn session(&self, d: NaiveDate) -> Option<(i64, i64)> {
        if self.closed.contains(&d) {
            return None;
        }
        let (open, close) = self.special.get(&d).copied().or(self.week[d.weekday().num_days_from_monday() as usize])?;
        Some((self.instant(d, open)?, self.instant(d, close)?))
    }

    fn local_date(&self, t: i64) -> Option<NaiveDate> {
        Some(DateTime::from_timestamp(t, 0)?.with_timezone(&self.tz).date_naive())
    }

    /// The session values for the bar that starts at `start` (Unix seconds) and is `secs` long.
    /// They are read when the bar ends, or at `now` while it is still forming. A bar of a day or
    /// longer stands for the whole session of its date.
    pub fn at(&self, start: i64, secs: f64, now: Option<i64>) -> Option<Moment> {
        let end = start.checked_add(secs.round() as i64)?;
        let seen = |t: i64| now.map_or(t, |n| t.min(n));
        if secs >= DAY as f64 {
            // a date names a day, not an instant
            let d = if start.rem_euclid(DAY) == 0 { DateTime::from_timestamp(start, 0)?.date_naive() } else { self.local_date(start)? };
            return Some(self.moment(d, self.session(d), |_, close| seen(close), true, true));
        }
        let today = self.local_date(start)?;
        for d in [today, today.checked_add_days(Days::new(1))?] {
            if let Some((open, close)) = self.session(d) {
                // a price before the open does not belong to the session, though its bar will
                if start < close && (start >= open || seen(end) > open) {
                    return Some(self.moment(d, Some((open, close)), |_, _| seen(end), true, end >= close));
                }
            }
        }
        Some(self.moment(today, self.session(today), |_, _| end, false, false))
    }

    fn moment(&self, d: NaiveDate, session: Option<(i64, i64)>, read_at: impl Fn(i64, i64) -> i64, is_open: bool, is_last_bar: bool) -> Moment {
        let date = d.format("%Y-%m-%d").to_string();
        let Some((open, close)) = session else {
            return Moment { date, minute: 0, minutes_left: 0, is_open: false, is_last_bar: false };
        };
        let length = (close - open) / 60;
        let minute = ((read_at(open, close).min(close) - open).max(0)) / 60;
        Moment { date, minute, minutes_left: length - minute, is_open, is_last_bar }
    }

    /// The next `n` days from `from` (Unix seconds): the date, and the open and close on the local clock.
    pub fn days(&self, from: i64, n: usize) -> Vec<(String, Option<(String, String)>)> {
        let clock = |t: i64| DateTime::from_timestamp(t, 0).map(|t| t.with_timezone(&self.tz).format("%a %H:%M").to_string()).unwrap_or_default();
        let days = self.local_date(from).into_iter().flat_map(|d| d.iter_days().take(n));
        days.map(|d| (d.format("%Y-%m-%d").to_string(), self.session(d).map(|(open, close)| (clock(open), clock(close))))).collect()
    }

    /// The days from `from` to `to` (Unix seconds) for the C++ engine, one per line: the date, its
    /// midnight, its open and its close in Unix seconds (`0 0` without a session).
    pub fn table(&self, from: i64, to: i64) -> String {
        let mut out = String::new();
        let (Some(first), Some(last)) = (self.local_date(from), self.local_date(to)) else { return out };
        for d in first.iter_days().take_while(|d| *d <= last) {
            let Some(midnight) = self.instant(d, 0) else { continue };
            let (open, close) = self.session(d).unwrap_or((0, 0));
            out.push_str(&format!("{} {midnight} {open} {close}\n", d.format("%Y-%m-%d")));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unix(text: &str) -> i64 {
        DateTime::parse_from_rfc3339(text).unwrap().timestamp()
    }

    /// An exchange in New York with a holiday and a half day.
    fn exchange() -> Schedule {
        let lines = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        Calendar { name: "X".into(), time_zone: "America/New_York".into(), hours: lines(&["Mon-Fri 09:30-16:00"]), closed: lines(&["2026-11-26"]), special: lines(&["2026-11-27 09:30-13:00"]) }.schedule().unwrap()
    }

    fn at(s: &Schedule, start: &str, minutes: f64) -> (String, i64, i64, bool, bool) {
        let m = s.at(unix(start), minutes * 60.0, None).unwrap();
        (m.date, m.minute, m.minutes_left, m.is_open, m.is_last_bar)
    }

    #[test]
    fn minutes_count_from_the_open_and_the_last_bar_follows_the_schedule() {
        let s = exchange();
        let day = |m, l, o, b| ("2026-11-25".to_owned(), m, l, o, b);
        assert_eq!(at(&s, "2026-11-25T14:30:00Z", 5.0), day(5, 385, true, false));
        assert_eq!(at(&s, "2026-11-25T18:00:00Z", 5.0), day(215, 175, true, false));
        assert_eq!(at(&s, "2026-11-25T20:50:00Z", 5.0), day(385, 5, true, false));
        assert_eq!(at(&s, "2026-11-25T20:55:00Z", 5.0), day(390, 0, true, true));
        // before the open, after the close
        assert_eq!(at(&s, "2026-11-25T14:00:00Z", 5.0), day(0, 390, false, false));
        assert_eq!(at(&s, "2026-11-25T21:00:00Z", 5.0), day(390, 0, false, false));
        // hourly bars run past the close
        assert_eq!(at(&s, "2026-11-25T20:30:00Z", 60.0), day(390, 0, true, true));
        // a bar that is still forming is read at the time it is now
        let m = s.at(unix("2026-11-25T14:30:00Z"), 3600.0, Some(unix("2026-11-25T14:42:30Z"))).unwrap();
        assert_eq!((m.minute, m.minutes_left), (12, 378));
        // and not open until the open
        let m = s.at(unix("2026-11-25T14:29:30Z"), 60.0, Some(unix("2026-11-25T14:29:50Z"))).unwrap();
        assert_eq!((m.minute, m.is_open), (0, false));
        let m = s.at(unix("2026-11-25T14:30:00Z"), 60.0, Some(unix("2026-11-25T14:30:00Z"))).unwrap();
        assert_eq!((m.minute, m.is_open), (0, true));
    }

    #[test]
    fn half_days_and_holidays() {
        let s = exchange();
        assert_eq!(at(&s, "2026-11-27T17:55:00Z", 5.0), ("2026-11-27".into(), 210, 0, true, true));
        assert_eq!(at(&s, "2026-11-27T18:00:00Z", 5.0), ("2026-11-27".into(), 210, 0, false, false));
        assert_eq!(at(&s, "2026-11-26T15:00:00Z", 5.0), ("2026-11-26".into(), 0, 0, false, false));
        assert_eq!(at(&s, "2026-11-28T15:00:00Z", 5.0), ("2026-11-28".into(), 0, 0, false, false));
    }

    #[test]
    fn daylight_saving_moves_the_session_in_utc_not_on_the_clock() {
        let s = exchange();
        // New York changed its clocks on 8 March and 1 November 2026.
        for open in ["2026-03-06T14:30:00Z", "2026-03-09T13:30:00Z", "2026-10-30T13:30:00Z", "2026-11-02T14:30:00Z"] {
            assert_eq!(at(&s, open, 1.0).1, 1, "{open}");
        }
    }

    #[test]
    fn a_daily_bar_is_the_whole_session_of_its_date() {
        let s = exchange();
        assert_eq!(at(&s, "2026-11-27T00:00:00Z", 1440.0), ("2026-11-27".into(), 210, 0, true, true));
        assert_eq!(at(&s, "2026-11-25T05:00:00Z", 1440.0), ("2026-11-25".into(), 390, 0, true, true), "midnight in New York");
        assert_eq!(at(&s, "2026-11-26T00:00:00Z", 1440.0), ("2026-11-26".into(), 0, 0, false, false));
    }

    #[test]
    fn around_the_clock_and_overnight_sessions() {
        let c = |zone: &str, hours: &[&str]| Calendar { time_zone: zone.into(), hours: hours.iter().map(|s| s.to_string()).collect(), ..Default::default() }.schedule().unwrap();
        let s = c("UTC", &["24 hours"]);
        assert_eq!(at(&s, "2026-11-28T00:00:00Z", 5.0), ("2026-11-28".into(), 5, 1435, true, false));
        assert_eq!(at(&s, "2026-11-28T23:55:00Z", 5.0), ("2026-11-28".into(), 1440, 0, true, true));
        // Sunday evening belongs to Monday
        let s = c("America/Chicago", &["Mon-Fri 17:00-16:00"]);
        assert_eq!(at(&s, "2026-11-22T23:00:00Z", 60.0), ("2026-11-23".into(), 60, 1320, true, false));
        assert_eq!(at(&s, "2026-11-23T21:00:00Z", 60.0), ("2026-11-23".into(), 1380, 0, true, true));
        assert_eq!(at(&s, "2026-11-23T22:00:00Z", 60.0), ("2026-11-23".into(), 1380, 0, false, false));
        let s = c("UTC", &["Sat-Mon 10:00-12:00", "wednesday 9:00-10:00"]);
        assert_eq!(["2026-11-21", "2026-11-22", "2026-11-23", "2026-11-24", "2026-11-25"].map(|d| s.session(date(d).unwrap()).is_some()), [true, true, true, false, true]);
    }

    #[test]
    fn mistakes_are_named() {
        let c = |zone: &str, hours: &str, closed: &str, special: &str| {
            let list = |s: &str| if s.is_empty() { vec![] } else { vec![s.to_owned()] };
            Calendar { name: String::new(), time_zone: zone.into(), hours: list(hours), closed: list(closed), special: list(special) }.schedule().unwrap_err()
        };
        assert!(c("New York", "24 hours", "", "").contains("`New York` is not a time zone"));
        assert!(c("UTC", "", "", "").contains("give the hours"));
        for bad in ["Mon-Fri", "Mon-Fri 9-16", "Moo 09:30-16:00", "Mon 24:00-25:00", "Mon 09:60-10:00"] {
            assert!(c("UTC", bad, "", "").contains(&format!("`{bad}` is not trading hours")), "{bad}");
        }
        assert!(c("UTC", "24 hours", "12/25/2026", "").contains("not a date"));
        assert!(c("UTC", "24 hours", "", "2026-12-24").contains("not a day with other hours"));
        assert!(c("UTC", "24 hours", "2026-12-24", "2026-12-24 09:00-10:00").contains("both closed"));
    }

    #[test]
    fn the_table_lists_every_day() {
        let t = exchange().table(unix("2026-11-25T12:00:00Z"), unix("2026-11-27T12:00:00Z"));
        let day = |d: &str, h: i64| unix(&format!("{d}T00:00:00Z")) + h * 60;
        assert_eq!(t, format!(
            "2026-11-25 {} {} {}\n2026-11-26 {} 0 0\n2026-11-27 {} {} {}\n",
            day("2026-11-25", 300), day("2026-11-25", 870), day("2026-11-25", 1260), day("2026-11-26", 300), day("2026-11-27", 300), day("2026-11-27", 870), day("2026-11-27", 1080)
        ));
    }
}
