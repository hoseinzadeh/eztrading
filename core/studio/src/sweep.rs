//! Trying many parameter values: every combination is run on a training period and on the later
//! test period, ranked by the training period alone, with the test results beside it.
//!
//! The best of many tries looks good partly by luck, so a sweep says how many were made and
//! warns when a result rests on few trades or does not hold up in the test period. Both periods
//! can roll forward through the prices (walk-forward): the best values of each training period
//! are then judged on the test period right after it.

use crate::market::{self, Market};
use crate::model::Strategy;
use crate::sim::{self, Config, SimError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What Settings allow a sweep to do, and when it warns.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    pub combinations: usize,
    /// How long the backtests may take together.
    pub time: Duration,
    /// Backtests run side by side.
    pub workers: usize,
    /// The share of the prices kept for the test period when none is asked for, in percent.
    pub test_pct: f64,
    /// Fewer closed trades than this in a period give a warning.
    pub min_trades: usize,
    /// Training and test results further apart than this give a warning (see [`gap_pct`]).
    pub max_gap_pct: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { combinations: 200, time: Duration::from_secs(45), workers: 2, test_pct: 30.0, min_trades: 20, max_gap_pct: 50.0 }
    }
}

/// What makes one combination better than another in the training period.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RankBy {
    #[default]
    Return,
    /// The return divided by the largest fall on the way; losses are ranked by their size.
    ReturnPerDrawdown,
}

impl RankBy {
    pub const NAMES: [&'static str; 2] = ["return", "return_per_drawdown"];

    /// Losses are negative and gains are not, whatever the drawdown.
    fn worth(self, s: &Score) -> f64 {
        match self {
            RankBy::ReturnPerDrawdown if s.return_pct > 0.0 => s.return_pct / s.max_drawdown_pct,
            _ => s.return_pct,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// The values to try for each parameter.
    pub values: BTreeMap<String, Vec<Value>>,
    /// Bars of a training period. None: all bars before the test period.
    pub train_bars: Option<usize>,
    /// Bars of a test period. None: `Limits::test_pct` of all bars.
    pub test_bars: Option<usize>,
    /// The first day or time of the test period, instead of `test_bars`.
    pub test_start: Option<String>,
    /// Move both periods on by one test period at a time, up to the last bar.
    pub roll_forward: bool,
    pub rank_by: RankBy,
}

/// How a strategy did in one period.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Score {
    pub return_pct: f64,
    pub buy_hold_pct: f64,
    pub max_drawdown_pct: f64,
    pub closed_trades: usize,
    pub win_rate_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    /// Place in the training period, from 1.
    pub rank: usize,
    pub values: BTreeMap<String, Value>,
    pub train: Score,
    pub test: Score,
    /// The place it would have had in the test period.
    pub test_rank: usize,
    pub few_trades: bool,
    /// How far apart the two results are for their lengths, 0 (the same) to 100 and more.
    pub gap_pct: f64,
    pub large_gap: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Period {
    pub from: String,
    pub to: String,
    pub bars: usize,
}

/// One training period with the test period after it.
#[derive(Debug, Clone, Serialize)]
pub struct Window {
    pub train: Period,
    pub test: Period,
    /// Combinations that were run here.
    pub tried: usize,
    /// Every combination that ran without a mistake, the best in training first.
    #[serde(skip)]
    pub rows: Vec<Row>,
}

/// The test periods of a sweep that rolls forward, one after the other, each traded with the
/// values that were best in the training period before it.
#[derive(Debug, Clone, Serialize)]
pub struct Together {
    pub return_pct: f64,
    pub buy_hold_pct: f64,
    pub closed_trades: usize,
    pub periods: usize,
    pub periods_with_a_gain: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// How many combinations the lists of values make.
    pub combinations: usize,
    /// How many of them were run in at least one training period.
    pub combinations_tried: usize,
    pub backtests: usize,
    pub ranked_by: RankBy,
    pub windows: Vec<Window>,
    /// Bars at the start that are in no period, because the periods do not divide the prices evenly.
    pub bars_left_out: usize,
    /// Only when rolling forward.
    pub test_periods_together: Option<Together>,
    pub warnings: Vec<String>,
}

/// The number of combinations, if it is one that may be tried.
pub fn count(values: &BTreeMap<String, Vec<Value>>, limit: usize) -> Result<usize, String> {
    if values.is_empty() {
        return Err("`values` needs at least one parameter with a list of values to try, such as {\"fast\": [5, 10, 20]}".into());
    }
    if let Some((name, _)) = values.iter().find(|(_, v)| v.is_empty()) {
        return Err(format!("the list of values for `{name}` is empty"));
    }
    let n = values.values().try_fold(1usize, |n, v| n.checked_mul(v.len())).unwrap_or(usize::MAX);
    if n > limit {
        let sizes: Vec<String> = values.values().map(|v| v.len().to_string()).collect();
        return Err(format!("these lists make {} combinations, more than the {limit} allowed in Studio's Settings (Parameter sweeps). Try fewer or wider-spaced values", if sizes.len() > 1 { format!("{} = {n}", sizes.join(" × ")) } else { n.to_string() }));
    }
    Ok(n)
}

fn combination(values: &BTreeMap<String, Vec<Value>>, mut n: usize) -> BTreeMap<String, Value> {
    let mut one = BTreeMap::new();
    // The last parameter changes fastest.
    for (name, list) in values.iter().rev() {
        one.insert(name.clone(), list[n % list.len()].clone());
        n /= list.len();
    }
    one
}

/// The bar numbers of a training period and the test period after it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Bounds {
    train: usize,
    test: usize,
    end: usize,
}

fn bounds(plan: &Plan, labels: &[&str], limits: &Limits) -> Result<Vec<Bounds>, String> {
    let n = labels.len();
    if n < 4 {
        return Err(format!("there are only {n} bars, too few for a training and a test period"));
    }
    let test = match (&plan.test_start, plan.test_bars) {
        (Some(_), Some(_)) => return Err("give `test_start` or `test_bars`, not both".into()),
        (Some(_), None) if plan.roll_forward => return Err("rolling forward needs `test_bars`, the length of each test period, instead of `test_start`".into()),
        (Some(day), None) => {
            // Bars are labelled with the largest unit first, so their order is that of the text.
            let day = market::parse_time(day).map_err(|e| format!("`test_start`: {e}"))?.1;
            match labels.iter().position(|l| **l >= *day) {
                None => return Err(format!("the prices end on {}, before the test period starts ({day})", labels[n - 1])),
                Some(0) => return Err(format!("the prices start on {}, so nothing before the test period ({day}) is left for training", labels[0])),
                Some(i) => n - i,
            }
        }
        (None, Some(b)) => b,
        (None, None) => ((n as f64 * limits.test_pct / 100.0).round() as usize).clamp(2, n - 2),
    };
    if plan.roll_forward && plan.train_bars.is_none() {
        return Err("rolling forward needs `train_bars`, the length of each training period".into());
    }
    let train = plan.train_bars.unwrap_or_else(|| n.saturating_sub(test));
    if train < 2 || test < 2 {
        return Err("the training and the test period need at least 2 bars each".into());
    }
    let one = train.checked_add(test).filter(|one| *one <= n).ok_or_else(|| format!("{train} training bars and {test} test bars are more than the {n} bars there are"))?;
    let windows = if plan.roll_forward { (n - train) / test } else { 1 };
    if plan.roll_forward && windows < 2 {
        return Err(format!("{n} bars hold only one training period of {train} and test period of {test}, so there is nothing to roll forward; use shorter periods or more bars"));
    }
    // The last window ends on the last bar.
    let first = n - one - (windows - 1) * test;
    Ok((0..windows).map(|i| first + i * test).map(|at| Bounds { train: at, test: at + train, end: at + one }).collect())
}

/// How far apart two returns are once the first is scaled to the second's number of bars: their
/// difference in percent of the larger of the two. Above 100 one gained and the other lost.
fn gap_pct(train: &Score, train_bars: usize, test: &Score, test_bars: usize) -> f64 {
    let expected = ((1.0 + train.return_pct / 100.0).max(0.0).powf(test_bars as f64 / train_bars as f64) - 1.0) * 100.0;
    let larger = expected.abs().max(test.return_pct.abs());
    if larger == 0.0 { 0.0 } else { (expected - test.return_pct).abs() / larger * 100.0 }
}

fn score(s: &sim::Stats) -> Score {
    Score { return_pct: s.total_return_pct, buy_hold_pct: s.buy_hold_return_pct, max_drawdown_pct: s.max_drawdown_pct, closed_trades: s.closed_trades, win_rate_pct: s.win_rate_pct }
}

fn says(e: &SimError) -> String {
    match e.line {
        Some(l) => format!("line {l}: {}", e.message),
        None => e.message.clone(),
    }
}

/// Runs a sweep over prices that are already loaded. `cfg.params` holds the parameters that stay
/// the same. A strategy's AI calls get their fallback answers.
pub fn run(strategy: &Strategy, market: &Market, cfg: &Config, plan: &Plan, limits: &Limits) -> Result<Report, String> {
    let combinations = count(&plan.values, limits.combinations)?;
    if let Some(name) = plan.values.keys().find(|k| cfg.params.contains_key(*k)) {
        return Err(format!("`{name}` has a fixed value in `params` and a list in `values`; give one of them"));
    }
    let machine = match &cfg.machine {
        Some(name) => strategy.machines.iter().find(|m| m.name == *name),
        None => strategy.machines.first(),
    }
    .ok_or("the strategy has no such machine")?;
    // A backtest only warns about these; a sweep of a misspelled name would rank equal results.
    if let Some(name) = plan.values.keys().chain(cfg.params.keys()).find(|k| machine.params.iter().all(|p| p.name != **k)) {
        let names: Vec<&str> = machine.params.iter().map(|p| p.name.as_str()).collect();
        return Err(format!("`{name}` is not a parameter of machine {}, which has: {}", machine.name, names.join(", ")));
    }
    market.validate()?;
    let labels: Vec<&str> = market.series.values().next().map(|bars| bars.iter().map(|b| b.label.as_str()).collect()).unwrap_or_default();
    let bounds = bounds(plan, &labels, limits)?;

    let until = Instant::now() + limits.time;
    let (jobs, next) = (bounds.len().saturating_mul(combinations), AtomicUsize::new(0));
    type Done = (usize, Result<(Score, Score), SimError>);
    let done: Mutex<Vec<Done>> = Mutex::new(vec![]);
    std::thread::scope(|s| {
        for _ in 0..limits.workers.clamp(1, jobs) {
            s.spawn(|| loop {
                let job = next.fetch_add(1, Relaxed);
                if job >= jobs || Instant::now() >= until {
                    break;
                }
                let b = bounds[job / combinations];
                let mut cfg = cfg.clone();
                cfg.params.extend(combination(&plan.values, job % combinations));
                let period = |from, to| sim::backtest_period(strategy, market, from..to, &cfg, until);
                let result = match period(b.train, b.test).and_then(|train| Ok(train.zip(period(b.test, b.end)?))) {
                    Ok(None) => break, // out of time
                    Ok(Some((train, test))) => Ok((score(&train), score(&test))),
                    Err(e) => Err(e),
                };
                done.lock().unwrap_or_else(|e| e.into_inner()).push((job, result));
            });
        }
    });
    let mut done = done.into_inner().unwrap_or_else(|e| e.into_inner());
    done.sort_by_key(|d| d.0);
    let ran = done.len();
    let combinations_tried = done.iter().map(|d| d.0 % combinations).collect::<HashSet<_>>().len();

    let (mut failed, mut mistake) = (0, None);
    let mut windows: Vec<Window> = bounds
        .iter()
        .map(|b| {
            let period = |from: usize, to: usize| Period { from: labels[from].to_owned(), to: labels[to - 1].to_owned(), bars: to - from };
            Window { train: period(b.train, b.test), test: period(b.test, b.end), tried: 0, rows: vec![] }
        })
        .collect();
    for (job, result) in done {
        let w = &mut windows[job / combinations];
        w.tried += 1;
        match result {
            Ok((train, test)) => {
                let gap = gap_pct(&train, w.train.bars, &test, w.test.bars);
                let few_trades = train.closed_trades.min(test.closed_trades) < limits.min_trades;
                w.rows.push(Row { rank: 0, values: combination(&plan.values, job % combinations), train, test, test_rank: 0, few_trades, gap_pct: gap, large_gap: gap > limits.max_gap_pct });
            }
            Err(e) => {
                failed += 1;
                mistake.get_or_insert_with(|| says(&e));
            }
        }
    }
    let planned = windows.len();
    windows.retain(|w| w.tried > 0);
    for w in &mut windows {
        // The test period first, as it only fills in `test_rank`; the training period has the last word.
        let by = plan.rank_by;
        w.rows.sort_by(|a, b| by.worth(&b.test).total_cmp(&by.worth(&a.test)));
        places(&mut w.rows, |r| by.worth(&r.test), |r| &mut r.test_rank);
        w.rows.sort_by(|a, b| by.worth(&b.train).total_cmp(&by.worth(&a.train)).then_with(|| a.train.max_drawdown_pct.total_cmp(&b.train.max_drawdown_pct)));
        places(&mut w.rows, |r| by.worth(&r.train), |r| &mut r.rank);
    }
    if windows.iter().all(|w| w.rows.is_empty()) {
        return Err(match mistake {
            Some(m) => format!("none of the {combinations_tried} combinations tried could be run: {m}"),
            None => format!("not one combination was finished within the {} allowed in Studio's Settings (Parameter sweeps). Use fewer bars", took(limits.time)),
        });
    }

    let mut warnings = vec![];
    if ran < jobs {
        warnings.push(format!(
            "The sweep was stopped after the {} allowed in Studio's Settings (Parameter sweeps), with {ran} of {jobs} backtests done{}. Values that were not tried may be better; use fewer values or bars.",
            took(limits.time),
            if planned > 1 { format!(", in {} of {planned} training periods", windows.len()) } else { String::new() }
        ));
    }
    if let Some(m) = mistake {
        warnings.push(format!("{failed} backtest(s) stopped with a mistake and are not ranked. The first: {m}"));
    }
    warnings.extend(doubts(&windows, limits));
    let test_periods_together = plan.roll_forward.then(|| {
        let picks: Vec<&Score> = windows.iter().filter_map(|w| w.rows.first()).map(|r| &r.test).collect();
        let grown = |of: fn(&Score) -> f64| (picks.iter().map(|s| 1.0 + of(s) / 100.0).product::<f64>() - 1.0) * 100.0;
        Together {
            return_pct: grown(|s| s.return_pct),
            buy_hold_pct: grown(|s| s.buy_hold_pct),
            closed_trades: picks.iter().map(|s| s.closed_trades).sum(),
            periods: picks.len(),
            periods_with_a_gain: picks.iter().filter(|s| s.return_pct > 0.0).count(),
        }
    });
    Ok(Report { combinations, combinations_tried, backtests: ran, ranked_by: plan.rank_by, windows, bars_left_out: bounds[0].train, test_periods_together, warnings })
}

/// Numbers sorted rows from 1; equal results share a place.
fn places(rows: &mut [Row], worth: impl Fn(&Row) -> f64, place: impl Fn(&mut Row) -> &mut usize) {
    let mut last = (f64::NAN, 1);
    for (i, row) in rows.iter_mut().enumerate() {
        let w = worth(row);
        if w != last.0 {
            last = (w, i + 1);
        }
        *place(row) = last.1;
    }
}

fn took(t: Duration) -> String {
    crate::ast::show_duration(t.as_secs_f64())
}

/// Reasons not to trust the best values of each training period.
fn doubts(windows: &[Window], limits: &Limits) -> Vec<String> {
    let best: Vec<&Row> = windows.iter().filter_map(|w| w.rows.first()).collect();
    let mut out = vec![];
    match best[..] {
        [r] => {
            if r.few_trades {
                out.push(format!("Few trades: the best values closed {} in training and {} in the test period, and fewer than {} say little. The result may be luck.", r.train.closed_trades, r.test.closed_trades, limits.min_trades));
            }
            if r.large_gap {
                out.push(format!("Large gap: the best values made {:.1}% in training and {:.1}% in the test period, which is far apart even for periods of different length. They may fit the training period only.", r.train.return_pct, r.test.return_pct));
            }
        }
        _ => {
            let (few, apart) = (best.iter().filter(|r| r.few_trades).count(), best.iter().filter(|r| r.large_gap).count());
            if few > 0 {
                out.push(format!("Few trades: in {few} of {} periods the best values closed fewer than {} trades in training or in the test. Those results may be luck.", best.len(), limits.min_trades));
            }
            if apart > 0 {
                out.push(format!("Large gap: in {apart} of {} periods the training and the test result of the best values are far apart. The values may fit their training period only.", best.len()));
            }
        }
    }
    out
}

/// A workspace's turn to run a sweep: one at a time, so that calls an app repeats do not pile up.
pub struct Turn(PathBuf);

static SWEEPING: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);

impl Turn {
    pub fn take(workspace: &Path) -> Result<Turn, String> {
        let mut now = SWEEPING.lock().unwrap_or_else(|e| e.into_inner());
        if now.iter().any(|w| w == workspace) {
            return Err("another sweep is still running; try again when it is done".into());
        }
        now.push(workspace.to_owned());
        Ok(Turn(workspace.to_owned()))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        SWEEPING.lock().unwrap_or_else(|e| e.into_inner()).retain(|w| *w != self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parse;
    use serde_json::json;

    /// Buys `size` shares on its first bar and keeps them.
    const HOLDER: &str = "machine M { param sym: Symbol; param size: int = 1; param account: Account = SandBox; init { launch (p, START); } \
        process p { listen Tickers[sym]; state START: goto HOLD { account.buy(sym, size); } state HOLD; } }";

    fn plan(values: Value) -> Plan {
        Plan { values: serde_json::from_value(values).unwrap(), ..Default::default() }
    }

    fn sweep(src: &str, closes: &[f64], plan: &Plan, limits: &Limits) -> Result<Report, String> {
        run(&parse(src).unwrap(), &sim::market_from_closes("TEST", closes, 86_400.0), &Config::default(), plan, limits)
    }

    /// Up for the first `up` bars, then down.
    fn hill(up: usize, down: usize) -> Vec<f64> {
        (0..up).map(|i| 100.0 + i as f64).chain((0..down).map(|i| 100.0 + up as f64 - i as f64)).collect()
    }

    #[test]
    fn values_are_ranked_by_the_training_period_with_the_test_beside() {
        let r = sweep(HOLDER, &hill(60, 40), &Plan { test_bars: Some(40), ..plan(json!({ "size": [1, 300, 100] })) }, &Limits::default()).unwrap();
        assert_eq!((r.combinations, r.combinations_tried, r.backtests), (3, 3, 3));
        let w = &r.windows[0];
        assert_eq!((w.train.bars, w.test.bars, w.train.to < w.test.from), (60, 40, true));
        let sizes: Vec<&Value> = w.rows.iter().map(|r| &r.values["size"]).collect();
        assert_eq!(sizes, [&json!(300), &json!(100), &json!(1)], "the most shares gained the most in training");
        assert_eq!(w.rows.iter().map(|r| r.test_rank).collect::<Vec<_>>(), [3, 2, 1], "and lost the most in the test");
        let best = &w.rows[0];
        // Bought at 100 and at 159 at the last training bar; at 160 and 121 in the test.
        assert!((best.train.return_pct - 300.0 * 59.0 / 1000.0).abs() < 1e-9 && (best.test.return_pct + 300.0 * 39.0 / 1000.0).abs() < 1e-9, "{best:?}");
        assert!(best.gap_pct > 100.0 && best.large_gap && best.few_trades);
        assert!(r.warnings.iter().any(|w| w.starts_with("Few trades")) && r.warnings.iter().any(|w| w.starts_with("Large gap")), "{:?}", r.warnings);
    }

    #[test]
    fn a_result_that_holds_up_on_enough_trades_gives_no_warning() {
        let trader = "machine M { param sym: Symbol; param size: int = 1; param account: Account = SandBox; init { launch (p, OUT); } \
            process p { listen Tickers[sym]; state OUT: goto IN { account.buy(sym, size); } state IN: goto OUT { account.sell(sym, size); } } }";
        // Every purchase is sold one higher.
        let closes: Vec<f64> = (0..200).map(|i| if i % 2 == 0 { 100.0 } else { 101.0 }).collect();
        let r = sweep(trader, &closes, &plan(json!({ "size": [10, 100] })), &Limits::default()).unwrap();
        assert_eq!((r.windows[0].train.bars, r.windows[0].test.bars), (140, 60), "30% is kept for the test");
        assert!(r.warnings.is_empty() && r.windows[0].rows[0].gap_pct < 10.0, "{r:?}");
        // The two thresholds are settings.
        let strict = Limits { min_trades: 31, max_gap_pct: 0.0, ..Default::default() };
        assert_eq!(sweep(trader, &closes, &plan(json!({ "size": [10, 100] })), &strict).unwrap().warnings.len(), 2);
    }

    #[test]
    fn periods_roll_forward_to_the_last_bar() {
        let p = Plan { train_bars: Some(30), test_bars: Some(20), roll_forward: true, ..plan(json!({ "size": [1, 100] })) };
        let r = sweep(HOLDER, &hill(60, 45), &p, &Limits::default()).unwrap();
        // 105 bars: the first 15 are left over, and the test periods follow each other.
        assert_eq!((r.bars_left_out, r.windows.len(), r.backtests), (15, 3, 6));
        assert_eq!(r.windows[2].test.to, crate::market::label(104, 86_400.0));
        for pair in r.windows.windows(2) {
            assert!(pair[0].test.to < pair[1].test.from);
        }
        // The last training period loses, so there the fewest shares are the best.
        let picks: Vec<&Value> = r.windows.iter().map(|w| &w.rows[0].values["size"]).collect();
        assert_eq!(picks, [&json!(100), &json!(100), &json!(1)]);
        let all = r.test_periods_together.unwrap();
        let product: f64 = r.windows.iter().map(|w| 1.0 + w.rows[0].test.return_pct / 100.0).product();
        assert!((all.return_pct - (product - 1.0) * 100.0).abs() < 1e-9 && all.periods == 3, "{all:?}");
        assert!(r.warnings.iter().any(|w| w.contains("of 3 periods")), "{:?}", r.warnings);
    }

    #[test]
    fn a_period_can_read_the_prices_before_it_but_not_trade_them() {
        let src = "machine M { param sym: Symbol; param n: int = 5; param account: Account = SandBox; init { launch (p, WAIT); } \
            process p { listen Tickers[sym]; state WAIT: goto BUY on Tickers[sym].sma(n) > 0; state BUY: goto HOLD { account.buy(sym, 100); } state HOLD; } }";
        let closes: Vec<f64> = (0..40).map(|i| 100.0 + i as f64).collect();
        let r = sweep(src, &closes, &Plan { test_bars: Some(10), ..plan(json!({ "n": [5, 20] })) }, &Limits::default()).unwrap();
        // With the average known from the start it goes to BUY on the first test bar and buys on the second, at 131.
        assert_eq!(r.windows[0].rows.iter().map(|r| r.test_rank).collect::<Vec<_>>(), [1, 1], "equal results share a place");
        for row in &r.windows[0].rows {
            assert!((row.test.return_pct - 100.0 * 8.0 / 1000.0).abs() < 1e-9, "{row:?}");
        }
        assert_eq!(r.windows[0].rows[0].values["n"], 5, "in training the longer average had to wait");
    }

    #[test]
    fn the_test_period_can_start_on_a_day() {
        let labels: Vec<String> = (0..50).map(|i| crate::market::label(i, 86_400.0)).collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let at = |start: &str| bounds(&Plan { test_start: Some(start.into()), ..Default::default() }, &labels, &Limits::default());
        assert_eq!(at("2024-02-01").unwrap(), [Bounds { train: 0, test: 31, end: 50 }]);
        assert!(at("2025-01-01").unwrap_err().contains("the prices end"));
        assert!(at("2023-01-01").unwrap_err().contains("for training"));
        assert!(at("next week").unwrap_err().contains("not a time"));
        let wrong = |p: Plan| bounds(&p, &labels, &Limits::default()).unwrap_err();
        assert!(wrong(Plan { train_bars: Some(40), test_bars: Some(20), ..Default::default() }).contains("more than the 50"));
        assert!(wrong(Plan { train_bars: Some(usize::MAX), test_bars: Some(20), ..Default::default() }).contains("more than the 50"));
        assert!(wrong(Plan { test_bars: Some(10), roll_forward: true, ..Default::default() }).contains("train_bars"));
        assert!(wrong(Plan { train_bars: Some(30), test_bars: Some(20), roll_forward: true, ..Default::default() }).contains("nothing to roll"));
        assert!(wrong(Plan { test_bars: Some(10), test_start: Some("2024-02-01".into()), ..Default::default() }).contains("not both"));
    }

    #[test]
    fn combinations_and_run_time_are_limited() {
        let few = Limits { combinations: 5, ..Default::default() };
        let e = sweep(HOLDER, &hill(20, 20), &plan(json!({ "size": [1, 2, 3], "sym": ["TEST", "B"] })), &few).unwrap_err();
        assert!(e.contains("3 × 2 = 6") && e.contains("the 5 allowed"), "{e}");
        let e = sweep(HOLDER, &hill(20, 20), &plan(json!({ "size": [1, 2] })), &Limits { time: Duration::ZERO, ..Default::default() }).unwrap_err();
        assert!(e.contains("not one combination was finished"), "{e}");
        assert!(count(&BTreeMap::from([("a".into(), vec![])]), 9).unwrap_err().contains("empty"));
        assert!(count(&BTreeMap::new(), 9).is_err());
        let huge = (0..70).map(|i| (format!("p{i}"), vec![json!(0), json!(1)])).collect();
        assert!(count(&huge, 200).is_err());

        // Stopped in the middle, it reports what was tried.
        let many = plan(json!({ "size": (1..=2000).collect::<Vec<_>>() }));
        let r = sweep(HOLDER, &hill(3000, 3000), &many, &Limits { combinations: 2000, time: Duration::from_millis(1500), workers: 1, ..Default::default() }).unwrap();
        assert!(r.combinations == 2000 && r.combinations_tried > 0 && r.combinations_tried < 2000, "{} tried", r.combinations_tried);
        assert_eq!(r.windows[0].rows.len(), r.combinations_tried);
        assert!(r.warnings[0].contains("was stopped after"), "{:?}", r.warnings);
    }

    #[test]
    fn combinations_that_cannot_run_are_counted_and_not_ranked() {
        let r = sweep(HOLDER, &hill(20, 20), &plan(json!({ "size": [1, "many"] })), &Limits::default()).unwrap();
        assert_eq!((r.combinations_tried, r.windows[0].rows.len()), (2, 1));
        assert!(r.warnings[0].starts_with("1 backtest(s) stopped with a mistake"), "{:?}", r.warnings);
        let e = sweep(HOLDER, &hill(20, 20), &plan(json!({ "speed": [1, 2] })), &Limits::default()).unwrap_err();
        assert!(e.contains("`speed` is not a parameter of machine M, which has: sym, size, account"), "{e}");
        let e = sweep(HOLDER, &hill(20, 20), &plan(json!({ "size": ["few", "many"] })), &Limits::default()).unwrap_err();
        assert!(e.contains("none of the 2"), "{e}");
        let fixed = Config { params: serde_json::from_value(json!({ "size": 1 })).unwrap(), ..Default::default() };
        let e = run(&parse(HOLDER).unwrap(), &sim::market_from_closes("TEST", &hill(9, 9), 86_400.0), &fixed, &plan(json!({ "size": [1] })), &Limits::default()).unwrap_err();
        assert!(e.contains("give one of them"), "{e}");
    }

    #[test]
    fn gains_can_be_ranked_by_the_fall_on_the_way() {
        let s = |return_pct, max_drawdown_pct| Score { return_pct, buy_hold_pct: 0.0, max_drawdown_pct, closed_trades: 1, win_rate_pct: None };
        let by = RankBy::ReturnPerDrawdown;
        assert!(by.worth(&s(10.0, 5.0)) > by.worth(&s(20.0, 20.0)));
        assert!(by.worth(&s(1.0, 0.0)) > by.worth(&s(20.0, 20.0)));
        assert!(by.worth(&s(0.0, 0.0)) > by.worth(&s(-5.0, 50.0)) && by.worth(&s(-5.0, 5.0)) > by.worth(&s(-10.0, 50.0)));
        for (name, by) in RankBy::NAMES.iter().zip([RankBy::Return, RankBy::ReturnPerDrawdown]) {
            assert_eq!(json!(by), json!(name));
        }
    }

    #[test]
    fn a_workspace_runs_one_sweep_at_a_time() {
        let (a, b) = (Path::new("/sweep-test/a"), Path::new("/sweep-test/b"));
        let turn = Turn::take(a).unwrap();
        assert!(Turn::take(a).is_err() && Turn::take(b).is_ok());
        drop(turn);
        assert!(Turn::take(a).is_ok());
    }
}
