//! Declarative strategy tests: a price path, optional parameter overrides, and
//! the behaviour you expect (trades, final position, final state, ...).
//!
//! ```json
//! { "tests": [ {
//!     "name": "buys below the floor and sells above the ceiling",
//!     "prices": [12, 11, 9, 9.5, 16, 17],
//!     "params": { "floor": 10, "ceiling": 15 },
//!     "expect": {
//!       "trades": [ { "bar": 3, "side": "buy" }, { "bar": 5, "side": "sell" } ],
//!       "final_shares": 0,
//!       "final_state": { "watch(TEST)": "WAIT" }
//!     }
//! } ] }
//! ```
//!
//! `prices` are closes. A test that needs highs, lows or real times gives `bars` instead.

use crate::market::{self, Bar, Market};
use crate::model::Strategy;
use crate::session::Sessions;
use crate::sim::{self, Backtest, Config};
use ezt_broker::FillRule;
use ezt_data::{BarSize, Calendar};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_TESTS: usize = 200;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct TestFile {
    pub tests: Vec<TestCase>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct TestCase {
    pub name: String,
    #[serde(default = "default_symbol", skip_serializing_if = "is_default_symbol")]
    pub symbol: String,
    /// Close prices, one per bar. Each bar opens at the close before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<Vec<f64>>,
    /// Whole bars, in place of `prices`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bars: Option<Vec<TestBar>>,
    /// Length of a bar; a day when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bar_size: Option<BarSize>,
    /// The trading hours behind `session`. A test holds its own, so it gives the same result everywhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar: Option<Calendar>,
    /// Trading costs in basis points of an order's value, as in a backtest.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fee_bps: f64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub slippage_bps: f64,
    /// When market orders fill: at the same close (when left out, whatever Settings say) or the next open.
    #[serde(default, skip_serializing_if = "is_same_close")]
    pub fill: FillRule,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// How the simulated account lists and prices options (defaults when left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<ezt_broker::options::SimulatedOptions>,
    /// Stand-in AI answers: a call whose question contains `match` gets
    /// `answer`. Any other AI call uses its fallback (no real AI in tests).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ai_answers: Vec<AiAnswer>,
    #[serde(default)]
    pub expect: Expect,
}

/// One bar of a test. The time is when the bar starts.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TestBar {
    pub time: String,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub volume: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct AiAnswer {
    #[serde(rename = "match")]
    pub matches: String,
    pub answer: String,
}

fn default_symbol() -> String {
    "TEST".into()
}

fn is_default_symbol(s: &String) -> bool {
    s == "TEST"
}

fn is_same_close(f: &FillRule) -> bool {
    *f == FillRule::SameClose
}

fn is_zero(n: &f64) -> bool {
    *n == 0.0
}

impl TestCase {
    /// The prices the test runs on.
    fn market(&self) -> Result<Market, String> {
        let bar_secs = self.bar_size.map_or(86_400.0, |b| b.secs() as f64);
        match (&self.prices, &self.bars) {
            (Some(_), Some(_)) => Err("give either `prices` or `bars`, not both".into()),
            (None, None) => Err("it has no prices; give `prices` (closes) or `bars` (time, open, high, low, close)".into()),
            (Some(p), None) => Ok(sim::market_from_closes(&self.symbol, p, bar_secs)),
            (None, Some(b)) => Ok(Market::single(&self.symbol, test_bars(b, bar_secs)?, bar_secs)),
        }
    }

    fn sessions(&self) -> Result<Sessions, String> {
        let s = Sessions::of(self.calendar.as_ref(), self.bars.is_some(), false)?;
        match s {
            // a test cannot use the calendars in Settings
            Sessions::Unset => Ok(Sessions::Missing("this strategy reads `session`, so the test needs a `calendar`, such as { \"time_zone\": \"Europe/London\", \"hours\": [\"Mon-Fri 08:00-16:30\"] }".into())),
            s => Ok(s),
        }
    }

    /// Gives a captured test the real bars in place of closes alone, and the calendar of a
    /// strategy that reads `session`. False when the bar size has no name in a test.
    pub fn keep_bars(&mut self, bars: &[Bar], bar_secs: f64, calendar: Option<Calendar>) -> bool {
        let Some(size) = BarSize::from_secs(bar_secs) else { return false };
        self.prices = None;
        self.bars = Some(bars.iter().map(|b| TestBar { time: b.label.clone(), open: b.open, high: b.high, low: b.low, close: b.close, volume: b.volume }).collect());
        self.bar_size = Some(size);
        self.calendar = calendar;
        true
    }
}

/// Checks the bars of a test: possible prices, in time order, no closer than the bar size.
fn test_bars(bars: &[TestBar], bar_secs: f64) -> Result<Vec<Bar>, String> {
    if bars.is_empty() {
        return Err("`bars` is empty".into());
    }
    let mut out: Vec<Bar> = Vec::with_capacity(bars.len());
    let mut before = None;
    for (i, b) in bars.iter().enumerate() {
        let (secs, label) = market::parse_time(&b.time).map_err(|e| format!("bar {i}: {e}"))?;
        if label.len() == 10 && bar_secs < 86_400.0 {
            return Err(format!("bar {i}: `{}` has no time of day, which bars shorter than a day need", b.time));
        }
        for (what, v) in [("open", b.open), ("high", b.high), ("low", b.low), ("close", b.close)] {
            if !(v.is_finite() && v > 0.0) {
                return Err(format!("bar {i}: {what} {v} is not a price above 0"));
            }
        }
        if !(b.volume.is_finite() && b.volume >= 0.0) {
            return Err(format!("bar {i}: volume {} is below 0", b.volume));
        }
        if b.high < b.low {
            return Err(format!("bar {i}: high {} is below low {}", b.high, b.low));
        }
        for (what, v) in [("open", b.open), ("close", b.close)] {
            if v > b.high {
                return Err(format!("bar {i}: high {} is below {what} {v}", b.high));
            }
            if v < b.low {
                return Err(format!("bar {i}: low {} is above {what} {v}", b.low));
            }
        }
        if let Some(earlier) = before {
            if secs <= earlier {
                return Err(format!("bar {i}: its time {} is not after bar {} ({})", b.time, i - 1, bars[i - 1].time));
            }
            // Days of 23 hours and months of 28 days are shorter than their size says.
            if ((secs - earlier) as f64) < bar_secs * 0.9 {
                return Err(format!("bar {i}: it starts {} seconds after bar {}, but `bar_size` says a bar lasts {bar_secs} seconds", secs - earlier, i - 1));
            }
        }
        before = Some(secs);
        out.push(Bar { label, open: b.open, high: b.high, low: b.low, close: b.close, volume: b.volume });
    }
    Ok(out)
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct Expect {
    /// The exact sequence of fills. Only the fields you give are compared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trades: Option<Vec<ExpectTrade>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_trades: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_trades: Option<usize>,
    /// How many orders of the last bar did not fill, in a test that fills at the next open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unfilled: Option<usize>,
    /// Shares held of the test symbol after the last bar.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_shares: Option<f64>,
    /// Final state per process instance, e.g. `{"watch(TEST)": "WAIT"}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_state: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_equity_at_least: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_drawdown_pct_at_most: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct ExpectTrade {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bar: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shares: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    /// The reason given with the order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TestResult {
    pub name: String,
    pub passed: bool,
    pub failures: Vec<String>,
    /// Set when the strategy could not be simulated at all.
    pub error: Option<String>,
    pub trades: usize,
    /// When the test's market orders filled.
    pub fill: FillRule,
    /// Orders placed on the last bar, which had no next open to fill at.
    pub unfilled: usize,
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * a.abs().max(b.abs()).max(1.0)
}

pub fn parse_tests(text: &str) -> Result<TestFile, String> {
    parse_tests_limited(text, MAX_TESTS)
}

/// Like [`parse_tests`] with a configurable limit on the number of tests (Settings, `limits`).
pub fn parse_tests_limited(text: &str, max_tests: usize) -> Result<TestFile, String> {
    let file: TestFile = serde_json::from_str(text).map_err(|e| format!("invalid test file: {e}"))?;
    if file.tests.is_empty() {
        return Err("the test file has no tests".into());
    }
    if file.tests.len() > max_tests {
        return Err(format!("at most {max_tests} tests are supported"));
    }
    for t in &file.tests {
        t.market().and(t.sessions().map(|_| ())).map_err(|e| format!("test `{}`: {e}", t.name))?;
    }
    Ok(file)
}

pub fn run_tests(strategy: &Strategy, file: &TestFile) -> Vec<TestResult> {
    file.tests.iter().map(|t| run_one(strategy, t)).collect()
}

fn run_one(strategy: &Strategy, t: &TestCase) -> TestResult {
    let failed = |error: String| TestResult { name: t.name.clone(), passed: false, failures: vec![], error: Some(error), trades: 0, fill: t.fill, unfilled: 0 };
    let market = match t.market() {
        Ok(m) => m,
        Err(e) => return failed(e),
    };
    let session = match t.sessions() {
        Ok(s) => s,
        Err(e) => return failed(e),
    };
    let cfg = Config { session, machine: t.machine.clone(), params: t.params.clone(), fee_bps: t.fee_bps, slippage_bps: t.slippage_bps, fill: t.fill, options: t.options.clone().unwrap_or_default(), ..Default::default() };
    let ai: Option<Box<dyn ezt_inference::Inference>> = if t.ai_answers.is_empty() {
        None
    } else {
        Some(Box::new(ezt_inference::runtime::Scripted { rules: t.ai_answers.iter().map(|a| (a.matches.clone(), a.answer.clone())).collect(), asked: vec![] }))
    };
    match sim::backtest_with_ai(strategy, &market, &cfg, ai) {
        Err(e) => failed(e.to_string()),
        Ok(b) => {
            let failures = check(&t.expect, &b);
            TestResult { name: t.name.clone(), passed: failures.is_empty(), failures, error: None, trades: b.trades.len(), fill: t.fill, unfilled: b.unfilled.len() }
        }
    }
}

fn check(e: &Expect, b: &Backtest) -> Vec<String> {
    let mut f = vec![];
    if let Some(expected) = &e.trades {
        if expected.len() != b.trades.len() {
            f.push(format!("expected {} trade(s) but the strategy made {}: [{}]", expected.len(), b.trades.len(), describe(b)));
        }
        for (i, (want, got)) in expected.iter().zip(&b.trades).enumerate() {
            let n = i + 1;
            if let Some(bar) = want.bar {
                if bar != got.bar {
                    f.push(format!("trade {n}: expected it on bar {bar} but it happened on bar {}", got.bar));
                }
            }
            if let Some(side) = &want.side {
                if side != got.side {
                    f.push(format!("trade {n}: expected a {side} but it was a {}", got.side));
                }
            }
            if let Some(shares) = want.shares {
                if !close(shares, got.shares) {
                    f.push(format!("trade {n}: expected {shares} shares but got {:.6}", got.shares));
                }
            }
            if let Some(price) = want.price {
                if !close(price, got.price) {
                    f.push(format!("trade {n}: expected price {price} but got {}", got.price));
                }
            }
            if let Some(reason) = &want.reason {
                if Some(reason) != got.reason.as_ref() {
                    f.push(format!("trade {n}: expected the reason `{reason}` but got {}", got.reason.as_ref().map_or("none".into(), |r| format!("`{r}`"))));
                }
            }
        }
    }
    if let Some(min) = e.min_trades {
        if b.trades.len() < min {
            f.push(format!("expected at least {min} trade(s) but got {}", b.trades.len()));
        }
    }
    if let Some(max) = e.max_trades {
        if b.trades.len() > max {
            f.push(format!("expected at most {max} trade(s) but got {}", b.trades.len()));
        }
    }
    if let Some(want) = e.unfilled {
        if b.unfilled.len() != want {
            f.push(format!("expected {want} unfilled order(s) at the end but there are {}", b.unfilled.len()));
        }
    }
    if let Some(want) = e.final_shares {
        let got = b.position.last().copied().unwrap_or(0.0);
        if !close(want, got) {
            f.push(format!("expected {want} shares at the end but held {got:.6}"));
        }
    }
    if let Some(want) = &e.final_state {
        for (proc, state) in want {
            match b.final_states.get(proc) {
                None => f.push(format!("no process instance `{proc}` (instances: {})", b.final_states.keys().cloned().collect::<Vec<_>>().join(", "))),
                Some(got) if got != state => f.push(format!("expected `{proc}` to end in state {state} but it ended in {got}")),
                _ => {}
            }
        }
    }
    if let Some(min) = e.final_equity_at_least {
        if b.stats.final_equity < min {
            f.push(format!("final equity {:.2} is below {min}", b.stats.final_equity));
        }
    }
    if let Some(max) = e.max_drawdown_pct_at_most {
        if b.stats.max_drawdown_pct > max {
            f.push(format!("max drawdown {:.2}% exceeds {max}%", b.stats.max_drawdown_pct));
        }
    }
    f
}

fn describe(b: &Backtest) -> String {
    b.trades.iter().map(|t| format!("{} on bar {}", t.side, t.bar)).collect::<Vec<_>>().join(", ")
}

/// Turns a backtest into a regression test that pins its trades and final state.
pub fn golden(name: &str, symbol: &str, prices: Vec<f64>, params: BTreeMap<String, serde_json::Value>, machine: Option<String>, b: &Backtest) -> TestCase {
    let trades = b
        .trades
        .iter()
        .map(|t| ExpectTrade { bar: Some(t.bar), side: Some(t.side.to_owned()), shares: None, price: None, reason: None })
        .collect();
    TestCase {
        name: name.to_owned(),
        symbol: symbol.to_owned(),
        prices: Some(prices),
        bars: None,
        bar_size: None,
        calendar: None,
        fee_bps: 0.0,
        slippage_bps: 0.0,
        fill: FillRule::default(),
        params,
        machine,
        options: None,
        ai_answers: vec![],
        expect: Expect {
            trades: Some(trades),
            final_shares: Some(b.position.last().copied().unwrap_or(0.0)),
            final_state: Some(b.final_states.clone()),
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parse;

    const THRESHOLD: &str = include_str!("../../../examples/threshold.sm");

    fn run(json: &str) -> Vec<TestResult> {
        run_tests(&parse(THRESHOLD).unwrap(), &parse_tests(json).unwrap())
    }

    #[test]
    fn a_test_can_fill_at_the_next_open() {
        let test = |extra: &str, expect: &str| {
            let bars = r#"[{"time":"2026-12-07","open":12,"high":12,"low":12,"close":12},{"time":"2026-12-08","open":10,"high":10,"low":9,"close":9},
                {"time":"2026-12-09","open":9,"high":9,"low":9,"close":9},{"time":"2026-12-10","open":14,"high":16,"low":14,"close":16},{"time":"2026-12-11","open":15,"high":16,"low":15,"close":16}]"#;
            run(&format!(r#"{{"tests":[{{"name":"a","bars":{bars},{extra}"expect":{expect}}}]}}"#)).remove(0)
        };
        let r = test("", r#"{"trades":[{"bar":2,"side":"buy","price":9},{"bar":4,"side":"sell","price":16}],"unfilled":0}"#);
        assert!(r.passed && r.fill == FillRule::SameClose, "{r:?}");
        let r = test(r#""fill":"next_open","#, r#"{"trades":[{"bar":3,"side":"buy","price":14}],"unfilled":1}"#);
        assert!(r.passed && r.fill == FillRule::NextOpen && r.unfilled == 1, "{r:?}");
        let r = test(r#""fill":"next_open","#, r#"{"unfilled":0}"#);
        assert!(!r.passed && r.failures[0].contains("unfilled"), "{r:?}");
        assert!(parse_tests(r#"{"tests":[{"name":"a","prices":[1],"fill":"tomorrow","expect":{}}]}"#).is_err());
    }

    /// The strategy in `docs/sml-guide.md`, which people and agents copy, has no
    /// problems and passes the tests printed under it.
    #[test]
    fn the_guides_strategy_passes_the_guides_tests() {
        let guide = include_str!("../../../docs/sml-guide.md");
        let block = |start: &str| {
            let from = guide.find(start).unwrap() + start.find('\n').unwrap() + 1;
            &guide[from..from + guide[from..].find("```").unwrap()]
        };
        let strategy = parse(block("```sml\nuse std::*;")).unwrap();
        let problems: Vec<String> = crate::analyze::analyze(&strategy).into_iter().map(|d| d.message).collect();
        assert_eq!(problems, Vec::<String>::new());
        let results = run_tests(&strategy, &parse_tests(block("```json\n{")).unwrap());
        assert_eq!(results.len(), 3);
        // The second example gives whole bars.
        let after = &guide[guide.find("### Prices or whole bars").unwrap()..];
        let from = after.find("```json\n").unwrap() + 8;
        let bars = parse_tests(&after[from..from + after[from..].find("```").unwrap()]).unwrap();
        for r in results.into_iter().chain(run_tests(&strategy, &bars)) {
            assert!(r.passed, "{}: {:?} {:?}", r.name, r.error, r.failures);
        }
    }

    const GOOD: &str = r#"{ "tests": [ {
        "name": "round trip",
        "prices": [12, 11, 9, 9.5, 16, 17],
        "params": { "floor": 10, "ceiling": 15 },
        "expect": { "trades": [ {"bar": 3, "side": "buy", "price": 9.5}, {"bar": 5, "side": "sell"} ],
                    "final_shares": 0, "final_state": { "watch(TEST)": "WAIT" }, "min_trades": 2, "max_trades": 2 }
    } ] }"#;

    #[test]
    fn passing_test() {
        let r = run(GOOD);
        assert!(r[0].passed, "{:?}", r[0]);
        assert_eq!(r[0].trades, 2);
    }

    const DAY_END: &str = include_str!("../../../examples/end_of_day.sm");

    #[test]
    fn the_end_of_day_example_passes_its_tests() {
        let s = parse(DAY_END).unwrap();
        assert_eq!(crate::analyze::analyze(&s).into_iter().map(|d| d.message).collect::<Vec<_>>(), Vec::<String>::new());
        let results = run_tests(&s, &parse_tests(include_str!("../../../examples/end_of_day.test.json")).unwrap());
        assert_eq!(results.len(), 3);
        for r in results {
            assert!(r.passed, "{}: {:?} {:?}", r.name, r.error, r.failures);
        }
    }

    #[test]
    fn a_session_needs_real_dates_and_a_calendar() {
        let run = |rest: &str| {
            let r = run_tests(&parse(DAY_END).unwrap(), &parse_tests(&format!(r#"{{"tests":[{{"name":"x",{rest},"expect":{{"max_trades":0}}}}]}}"#)).unwrap());
            r[0].error.clone().unwrap_or_default()
        };
        let calendar = r#""calendar":{"time_zone":"UTC","hours":["24 hours"]}"#;
        let bars = r#""bars":[{"time":"2026-12-14","open":1,"high":1,"low":1,"close":1},{"time":"2026-12-15","open":1,"high":1,"low":1,"close":1}]"#;
        assert!(run(&format!(r#""prices":[1,2,3],{calendar}"#)).contains("real dates and times"), "{}", run(&format!(r#""prices":[1,2,3],{calendar}"#)));
        assert!(run(bars).contains("the test needs a `calendar`"), "{}", run(bars));
        assert_eq!(run(&format!("{bars},{calendar}")), "");
        let wrong = parse_tests(r#"{"tests":[{"name":"x","prices":[1],"calendar":{"time_zone":"Mars","hours":["24 hours"]},"expect":{}}]}"#);
        assert!(wrong.unwrap_err().contains("not a time zone"));
    }

    #[test]
    fn failures_explain_the_difference() {
        let r = run(r#"{ "tests": [ {
            "name": "wrong expectations",
            "prices": [12, 11, 9, 9.5, 16, 17],
            "params": { "floor": 10, "ceiling": 15 },
            "expect": { "trades": [ {"bar": 2, "side": "sell"} ], "final_shares": 5, "final_state": { "watch(TEST)": "HOLD", "nope": "X" } }
        } ] }"#);
        assert!(!r[0].passed);
        let all = r[0].failures.join("\n");
        assert!(all.contains("expected 1 trade(s) but the strategy made 2"), "{all}");
        assert!(all.contains("expected it on bar 2 but it happened on bar 3"), "{all}");
        assert!(all.contains("expected a sell but it was a buy"), "{all}");
        assert!(all.contains("expected 5 shares at the end"), "{all}");
        assert!(all.contains("ended in WAIT"), "{all}");
        assert!(all.contains("no process instance `nope`"), "{all}");
    }

    #[test]
    fn simulation_errors_are_reported_per_test() {
        let r = run(r#"{ "tests": [ { "name": "bad", "prices": [1], "params": {}, "machine": "Nope" } ] }"#);
        assert!(!r[0].passed);
        assert!(r[0].error.as_deref().unwrap().contains("Nope"));
    }

    #[test]
    fn empty_expectations_pass_if_the_strategy_runs() {
        let r = run(r#"{ "tests": [ { "name": "smoke", "prices": [12, 13, 14] } ] }"#);
        assert!(r[0].passed);
    }

    #[test]
    fn rejects_malformed_files() {
        assert!(parse_tests("not json").unwrap_err().starts_with("invalid test file"));
        assert!(parse_tests(r#"{"tests": []}"#).unwrap_err().contains("no tests"));
        let e = parse_tests(r#"{"tests": [{"name": "x"}]}"#).unwrap_err();
        assert!(e.contains("test `x`") && e.contains("no prices"), "{e}");
        let e = parse_tests(r#"{"tests": [{"name": "x", "prices": [1], "bars": []}]}"#).unwrap_err();
        assert!(e.contains("not both"), "{e}");
    }

    /// A test file with one test on these minute bars: (time of day, open, high, low, close).
    fn on_bars(bars: &[(&str, f64, f64, f64, f64)], rest: &str) -> String {
        let bars: Vec<_> = bars.iter().map(|(t, o, h, l, c)| serde_json::json!({ "time": format!("2026-12-14T{t}Z"), "open": o, "high": h, "low": l, "close": c })).collect();
        format!(r#"{{ "tests": [ {{ "name": "minutes", "bar_size": "1min", "bars": {}{rest} }} ] }}"#, serde_json::to_string(&bars).unwrap())
    }

    #[test]
    fn a_test_can_give_whole_bars() {
        // The high and the low reach the limit orders, the closes never do.
        let src = "machine M { param sym: Symbol; param account: Account = SandBox; init { launch (p, IN); }
            process p { listen Tickers[sym];
              state IN: goto OUT { account.buy_limit(sym, 10, 99); }
              state OUT: goto DONE { account.sell_limit(sym, 10, 104); printf(\"%s %s %s\", Tickers[sym].open, Tickers[sym].high, Tickers[sym].low); }
              state DONE: goto DONE { } } }";
        let json = on_bars(
            &[("20:57:00", 100.0, 101.0, 100.0, 101.0), ("20:58:00", 101.0, 101.0, 98.5, 100.0), ("20:59:00", 100.0, 105.0, 100.0, 101.0)],
            r#", "expect": { "trades": [ { "bar": 1, "side": "buy", "price": 99 }, { "bar": 2, "side": "sell", "price": 104 } ], "final_shares": 0 }"#,
        );
        let file = parse_tests(&json).unwrap();
        let r = run_tests(&parse(src).unwrap(), &file);
        assert!(r[0].passed, "{:?}", r[0]);
        assert_eq!(parse_tests(&serde_json::to_string(&file).unwrap()).unwrap(), file);
        let m = file.tests[0].market().unwrap();
        assert_eq!((m.bar_secs, m.series["TEST"][2].label.as_str()), (60.0, "2026-12-14T20:59:00Z"));
    }

    #[test]
    fn impossible_bars_are_rejected() {
        let good = ("20:59:00", 100.0, 101.0, 99.0, 100.0);
        assert!(parse_tests(&on_bars(&[good], "")).is_ok());
        for (bars, why) in [
            (vec![("20:59:00", 100.0, 99.0, 98.0, 98.0)], "high 99 is below open 100"),
            (vec![("20:59:00", 100.0, 100.0, 99.0, 101.0)], "high 100 is below close 101"),
            (vec![("20:59:00", 100.0, 101.0, 100.5, 101.0)], "low 100.5 is above open 100"),
            (vec![("20:59:00", 100.0, 99.0, 101.0, 100.0)], "high 99 is below low 101"),
            (vec![("20:59:00", 0.0, 101.0, 0.0, 100.0)], "open 0 is not a price"),
            (vec![good, good], "is not after bar 0"),
            (vec![good, ("20:58:00", 100.0, 101.0, 99.0, 100.0)], "is not after bar 0"),
            (vec![good, ("20:59:30", 100.0, 101.0, 99.0, 100.0)], "30 seconds after bar 0"),
            (vec![("later", 100.0, 101.0, 99.0, 100.0)], "is not a time"),
            (vec![], "`bars` is empty"),
        ] {
            let e = parse_tests(&on_bars(&bars, "")).unwrap_err();
            assert!(e.contains("test `minutes`") && e.contains(why), "{e}");
        }
        // Minute bars need a time of day, and a misspelt field is not skipped over.
        let e = parse_tests(r#"{"tests":[{"name":"d","bar_size":"1min","bars":[{"time":"2026-12-14","open":1,"high":1,"low":1,"close":1}]}]}"#).unwrap_err();
        assert!(e.contains("no time of day"), "{e}");
        assert!(parse_tests(r#"{"tests":[{"name":"d","bars":[{"time":"2026-12-14","open":1,"hihg":1,"low":1,"close":1}]}]}"#).is_err());
        // Without a bar size they are days, and a gap (a weekend, a holiday) is fine.
        let days = r#"{"tests":[{"name":"d","bars":[{"time":"2026-12-11","open":1,"high":1,"low":1,"close":1},{"time":"2026-12-14","open":1,"high":1,"low":1,"close":1}]}]}"#;
        assert_eq!(parse_tests(days).unwrap().tests[0].market().unwrap().bar_secs, 86_400.0);
    }

    #[test]
    fn a_test_can_charge_fees_and_slippage() {
        let with = |costs: &str| run(&GOOD.replace("\"params\"", &format!("{costs} \"params\"")));
        assert!(with("")[0].passed);
        // Slippage moves the buy from 9.5 to 9.595; a fee leaves the price and lowers the equity.
        let r = with(r#""slippage_bps": 100,"#);
        assert!(r[0].failures.iter().any(|f| f.contains("expected price 9.5 but got 9.595")), "{:?}", r[0]);
        let costs = |fee: f64| {
            let mut file = parse_tests(GOOD).unwrap();
            file.tests[0].fee_bps = fee;
            file.tests[0].expect = Expect { final_equity_at_least: Some(1e9), ..Default::default() };
            run_tests(&parse(THRESHOLD).unwrap(), &file)[0].failures[0].clone()
        };
        assert_ne!(costs(0.0), costs(50.0));
        assert!(with(r#""fee_bps": -1,"#)[0].error.as_deref().unwrap().contains("fee_bps"));
    }

    #[test]
    fn golden_test_captures_behaviour_and_passes_against_the_same_strategy() {
        let s = parse(THRESHOLD).unwrap();
        let prices = vec![12.0, 11.0, 9.0, 9.5, 16.0, 17.0];
        let params: BTreeMap<String, serde_json::Value> = serde_json::from_str(r#"{"floor": 10, "ceiling": 15}"#).unwrap();
        let b = sim::backtest(&s, &sim::market_from_closes("TEST", &prices, 86_400.0), &Config { params: params.clone(), ..Default::default() }).unwrap();
        let t = golden("captured", "TEST", prices, params, None, &b);
        let file = TestFile { tests: vec![t] };
        // Round-trips through JSON and passes.
        let json = serde_json::to_string(&file).unwrap();
        let again = parse_tests(&json).unwrap();
        assert_eq!(again, file);
        assert!(run_tests(&s, &again)[0].passed);
        // A different strategy behaviour (other thresholds) now fails the pinned test.
        let mut changed = file.clone();
        changed.tests[0].params.insert("floor".into(), serde_json::json!(5));
        assert!(!run_tests(&s, &changed)[0].passed);
    }

    #[test]
    fn every_shipped_example_passes_its_tests() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let mut ran = 0;
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = e.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".test.json")) else { continue };
            let source = std::fs::read_to_string(dir.join(format!("{name}.sm"))).unwrap();
            let strategy = crate::model::parse(&source).unwrap_or_else(|d| panic!("{name}.sm line {}: {}", d.line, d.message));
            let errors: Vec<_> = crate::analyze::analyze(&strategy).into_iter().filter(|d| d.severity == crate::model::Severity::Error).collect();
            assert!(errors.is_empty(), "{name}.sm: {errors:?}");
            let file = parse_tests(&std::fs::read_to_string(&path).unwrap()).unwrap();
            for r in run_tests(&strategy, &file) {
                assert!(r.passed, "{name}: {}: {:?} {:?}", r.name, r.failures, r.error);
            }
            ran += 1;
        }
        assert!(ran >= 6, "found only {ran} example test files");
    }
}
