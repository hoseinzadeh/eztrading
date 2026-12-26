//! What a backtest's trades add up to: the profit and loss of each day, how long positions were
//! held, and what the sales made by the reason the strategy gave for them.

use crate::ast::show_duration;
use crate::sim::Backtest;
use ezt_data::calendar::Schedule;
use serde::Serialize;
use std::collections::BTreeMap;

/// Shares left over by rounding, which are no position.
const NOTHING: f64 = 1e-9;
const DAY: f64 = 86_400.0;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Results {
    /// Whose clock a day goes by: a trading calendar's name, or UTC.
    pub days_by: String,
    pub days: Vec<Day>,
    /// The position that was held longest; none if nothing was bought.
    pub longest_holding: Option<Holding>,
    /// Totals of the sales (and of the buys that closed a short), by reason; empty if none has one.
    pub by_reason: Vec<ByReason>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Day {
    /// `YYYY-MM-DD`, or `day 1` and so on for prices without dates.
    pub day: String,
    /// What the account gained or lost that day, positions still held included.
    pub pnl: f64,
    pub pnl_pct: f64,
    /// The part of the profit and loss made by closing positions.
    pub realized: f64,
    pub equity: f64,
    pub trades: usize,
    /// Shares held after the day's last bar, by symbol. Empty: nothing was held overnight.
    pub held_at_end: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Holding {
    pub symbol: String,
    pub from_bar: usize,
    pub to_bar: usize,
    pub from: String,
    pub to: String,
    pub bars: usize,
    /// How long that is on the clock, weekends and nights included, such as `3 days 2 hours`.
    pub time: String,
    /// It was still held after the last bar.
    pub still_held: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ByReason {
    /// None for the sales without a reason.
    pub reason: Option<String>,
    pub sales: usize,
    pub wins: usize,
    pub pnl: f64,
}

impl Results {
    /// `schedule` says which trading day a bar belongs to; without one a day is a date in UTC.
    pub fn of(b: &Backtest, bar_secs: f64, schedule: Option<&Schedule>) -> Results {
        Results {
            days_by: schedule.map_or_else(|| "UTC".to_owned(), |s| s.name.clone()),
            days: days(b, bar_secs, schedule),
            longest_holding: longest_holding(b, bar_secs),
            by_reason: by_reason(b),
        }
    }
}

/// Unix seconds of a bar's label; none for prices without dates.
fn time_of(label: &str) -> Option<i64> {
    ezt_broker::options::time_of(label).map(|days| (days * DAY).round() as i64)
}

fn day_of(label: &str, bar: usize, bar_secs: f64, schedule: Option<&Schedule>) -> String {
    match (time_of(label), schedule) {
        (Some(t), Some(s)) => s.at(t, bar_secs, None).map(|m| m.date),
        (Some(_), None) => label.get(..10).map(str::to_owned),
        (None, _) => None,
    }
    .unwrap_or_else(|| format!("day {}", (bar as f64 * bar_secs / DAY).floor() as u64 + 1))
}

fn days(b: &Backtest, bar_secs: f64, schedule: Option<&Schedule>) -> Vec<Day> {
    let mut out: Vec<Day> = vec![];
    let mut held: BTreeMap<String, f64> = BTreeMap::new();
    let mut trades = b.trades.iter().peekable();
    let mut before = b.stats.initial_cash;
    for (i, (bar, equity)) in b.bars.iter().zip(&b.equity).enumerate() {
        let name = day_of(&bar.label, i, bar_secs, schedule);
        if out.last().is_none_or(|d| d.day != name) {
            before = out.last().map_or(before, |d| d.equity);
            out.push(Day { day: name, ..Default::default() });
        }
        let Some(day) = out.last_mut() else { continue };
        while let Some(t) = trades.next_if(|t| t.bar <= i) {
            day.trades += 1;
            day.realized += t.pnl.unwrap_or(0.0);
            *held.entry(t.symbol.clone()).or_default() += if t.side == "buy" { t.shares } else { -t.shares };
        }
        held.retain(|_, n| n.abs() > NOTHING);
        day.equity = *equity;
        day.pnl = equity - before;
        day.pnl_pct = if before != 0.0 { (equity / before - 1.0) * 100.0 } else { 0.0 };
        day.held_at_end = held.clone();
    }
    out
}

fn longest_holding(b: &Backtest, bar_secs: f64) -> Option<Holding> {
    let label = |i: usize| b.bars.get(i).map(|x| x.label.clone()).unwrap_or_default();
    let mut held: BTreeMap<&str, (f64, usize)> = BTreeMap::new();
    let mut spans: Vec<(&str, usize, usize, bool)> = vec![];
    for t in &b.trades {
        let (shares, since) = held.entry(&t.symbol).or_insert((0.0, t.bar));
        if shares.abs() <= NOTHING {
            (*shares, *since) = (0.0, t.bar);
        }
        let was = *shares;
        *shares += if t.side == "buy" { t.shares } else { -t.shares };
        // A position ends when it is closed, and when it turns from long to short or back.
        if was != 0.0 && (shares.abs() <= NOTHING || was.signum() != shares.signum()) {
            spans.push((&t.symbol, *since, t.bar, false));
            *since = t.bar;
        }
    }
    let last = b.bars.len().saturating_sub(1);
    spans.extend(held.iter().filter(|(_, (n, _))| n.abs() > NOTHING).map(|(s, (_, since))| (*s, *since, last, true)));
    let secs = |from: usize, to: usize| match (time_of(&label(from)), time_of(&label(to))) {
        (Some(a), Some(b)) => (b - a) as f64,
        _ => (to - from) as f64 * bar_secs,
    };
    // The first of the longest ones.
    let (symbol, from, to, still_held) = spans.into_iter().rev().max_by(|a, b| secs(a.1, a.2).total_cmp(&secs(b.1, b.2)))?;
    Some(Holding { symbol: symbol.to_owned(), from_bar: from, to_bar: to, from: label(from), to: label(to), bars: to - from, time: long_time(secs(from, to)), still_held })
}

/// `3 days 2 hours`, `45 min`: the two largest parts of a time.
fn long_time(secs: f64) -> String {
    let secs = secs.max(0.0).round();
    let unit = [DAY, 3600.0, 60.0, 1.0].into_iter().position(|u| secs >= u).unwrap_or(3);
    let (large, small) = [(DAY, 3600.0), (3600.0, 60.0), (60.0, 1.0), (1.0, 1.0)][unit];
    let first = (secs / large).floor() * large;
    let rest = ((secs - first) / small).floor() * small;
    let show = |s: f64, unit: f64| {
        let (n, name) = (s / unit, show_duration(unit));
        let name = name.split_once(' ').map_or("", |(_, n)| n);
        format!("{n} {name}{}", if n != 1.0 && unit >= 3600.0 { "s" } else { "" })
    };
    if rest > 0.0 {
        format!("{} {}", show(first, large), show(rest, small))
    } else {
        show(first, large)
    }
}

fn by_reason(b: &Backtest) -> Vec<ByReason> {
    let mut out: BTreeMap<Option<&str>, ByReason> = BTreeMap::new();
    for (t, pnl) in b.trades.iter().filter_map(|t| Some((t, t.pnl?))) {
        let r = out.entry(t.reason.as_deref()).or_insert_with(|| ByReason { reason: t.reason.clone(), ..Default::default() });
        r.sales += 1;
        r.wins += (pnl > 0.0) as usize;
        r.pnl += pnl;
    }
    if out.keys().all(Option::is_none) {
        return vec![];
    }
    let mut list: Vec<ByReason> = out.into_values().collect();
    list.sort_by(|a, b| b.sales.cmp(&a.sales));
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market::{bars_from_closes, iso_timestamp, Market};
    use crate::sim::{backtest, Config};
    use serde_json::json;

    /// A machine whose single state runs `body` on every bar; `labels` are the bars' times.
    fn run(body: &str, closes: &[f64], bar_secs: f64, label: impl Fn(usize) -> String) -> Backtest {
        let src = format!("machine M {{ param sym: Symbol; param account: Account = SandBox; init {{ launch (p, A); }} process p {{ listen Tickers[sym]; state A: goto A {{ let i = bar_index(); {body} }} }} }}");
        let mut bars = bars_from_closes(closes, bar_secs);
        bars.iter_mut().enumerate().for_each(|(i, b)| b.label = label(i));
        let s = crate::model::parse(&src).unwrap_or_else(|e| panic!("{e:?}"));
        backtest(&s, &Market::single("TEST", bars, bar_secs), &Config::default()).unwrap_or_else(|e| panic!("{e:?}"))
    }

    fn hours() -> Schedule {
        let c: ezt_data::calendar::Calendar = serde_json::from_value(json!({ "name": "X", "time_zone": "Asia/Tokyo", "hours": ["Mon-Fri 09:00-15:00"] })).unwrap();
        c.schedule().unwrap()
    }

    #[test]
    fn each_day_has_its_profit_and_what_was_held_at_its_end() {
        // Six-hour bars from Monday 2026-12-14 00:00 UTC.
        let t = |i: usize| iso_timestamp(1_797_206_400 + i as i64 * 21_600);
        assert_eq!(t(0), "2026-12-14T00:00:00Z");
        let b = run("if i == 1 { account.buy(sym, 10); } if i == 5 { account.sell(sym, 4); } if i == 9 { account.sell(sym, 6); }", &[10.0, 10.0, 11.0, 12.0, 13.0, 15.0, 14.0, 14.0, 13.0, 12.0], 21_600.0, t);
        let r = Results::of(&b, 21_600.0, None);
        let days: Vec<_> = r.days.iter().map(|d| (d.day.as_str(), d.pnl.round(), d.realized.round(), d.trades, d.held_at_end.get("TEST").copied())).collect();
        assert_eq!(days, [("2026-12-14", 20.0, 0.0, 1, Some(10.0)), ("2026-12-15", 24.0, 20.0, 1, Some(6.0)), ("2026-12-16", -12.0, 12.0, 1, None)]);
        assert_eq!(r.days.iter().map(|d| d.pnl).sum::<f64>().round(), (b.stats.final_equity - b.stats.initial_cash).round());
        let h = r.longest_holding.unwrap();
        assert_eq!((h.from_bar, h.to_bar, h.bars, h.time.as_str(), h.still_held), (1, 9, 8, "2 days", false));
        assert!(r.by_reason.is_empty() && r.days_by == "UTC");
        // In Tokyo the evening in UTC is the next day.
        let r = Results::of(&b, 21_600.0, Some(&hours()));
        assert_eq!((r.days_by.as_str(), r.days[0].day.as_str(), r.days[0].trades, r.days[1].day.as_str()), ("X", "2026-12-14", 1, "2026-12-15"));
        assert_eq!(r.days.len(), 3);
    }

    #[test]
    fn prices_without_dates_are_counted_in_days() {
        let b = run("if i == 2 { account.buy(sym, 1); }", &[10.0; 50], 3_600.0, |i| format!("t+{i}"));
        let r = Results::of(&b, 3_600.0, None);
        assert_eq!(r.days.iter().map(|d| d.day.as_str()).collect::<Vec<_>>(), ["day 1", "day 2", "day 3"]);
        let h = r.longest_holding.unwrap();
        assert_eq!((h.still_held, h.bars, h.time.as_str()), (true, 47, "1 day 23 hours"));
    }

    #[test]
    fn sales_are_added_up_by_reason() {
        let body = "if i % 2 == 0 { account.buy(sym, 1); } else if i == 1 { account.sell(sym, 1, \"  target \"); } else if i == 3 { account.sell(sym, 1, \"stop\"); } else if i == 5 { account.sell(sym, 1); } else { account.sell(sym, 1, \"target\"); }";
        let b = run(body, &[10.0, 12.0, 12.0, 11.0, 11.0, 11.0, 11.0, 14.0], 86_400.0, |i| format!("2026-12-{:02}", i + 1));
        let r = Results::of(&b, 86_400.0, None);
        let seen: Vec<_> = r.by_reason.iter().map(|x| (x.reason.as_deref(), x.sales, x.wins, x.pnl)).collect();
        assert_eq!(seen, [(Some("target"), 2, 2, 5.0), (None, 1, 0, 0.0), (Some("stop"), 1, 0, -1.0)]);
    }

    #[test]
    fn a_waiting_order_keeps_its_reason_and_a_short_is_a_holding() {
        let b = run("if i == 0 { account.buy(sym, 1); account.sell_stop(sym, 1, 9, \"stop loss\"); } if i == 3 { account.short(sym, 2, \"weak\"); } if i == 5 { account.cover(sym, 2, \"time\"); }", &[10.0, 10.0, 8.0, 8.0, 7.0, 7.0], 86_400.0, |i| format!("2026-12-{:02}", i + 1));
        let reasons: Vec<_> = b.trades.iter().map(|t| (t.bar, t.side, t.reason.as_deref())).collect();
        assert_eq!(reasons, [(0, "buy", None), (2, "sell", Some("stop loss")), (3, "sell", Some("weak")), (5, "buy", Some("time"))]);
        let r = Results::of(&b, 86_400.0, None);
        assert_eq!(r.by_reason.iter().map(|x| x.reason.as_deref()).collect::<Vec<_>>(), [Some("stop loss"), Some("time")]);
        assert_eq!(r.days[3].held_at_end["TEST"], -2.0);
        assert_eq!(r.longest_holding.unwrap().bars, 2);
    }

    #[test]
    fn times_are_said_in_two_parts() {
        for (secs, said) in [(0.0, "0 s"), (45.0, "45 s"), (90.0, "1 min 30 s"), (3_600.0, "1 hour"), (7_260.0, "2 hours 1 min"), (90_000.0, "1 day 1 hour"), (864_000.0, "10 days")] {
            assert_eq!(long_time(secs), said);
        }
    }
}
