//! Paper runs: a deployment that may only trade with play money, and whose results are kept in the
//! database day after day so they can be compared with buy-and-hold over weeks.
//!
//! A deployment becomes a paper run when it is deployed with `"paper": true` (or when Studio runs
//! with `--paper-only`). Then:
//!
//! * Its orders go to the simulated account or to a brokerage connection that passes
//!   [`check_sandbox`]: the connection's environment is `paper`, and none of the hosts it talks to
//!   is a host of the mapping's real-money environment. The check runs when the run is deployed and
//!   again whenever it is restored after a restart, so a connection edited to point at a live
//!   account later is refused too.
//! * After every bar it processed, a [`Point`] (equity, cash, positions, the symbols' closes and the
//!   fills of that bar) is saved as a record of kind [`POINT_KIND`] in the configuration database:
//!   the platform database with `--db-url`, otherwise Studio's own SQLite database in the workspace.
//!   The run itself is a record of kind [`RUN_KIND`]. Records outlive the deployment, so deleting a
//!   finished deployment keeps its paper history.
//! * [`PaperResults::report`] rebuilds the equity curve, drawdowns, P&L and the buy-and-hold
//!   comparison (the same symbols, bought in equal amounts at the first bar's close) from the
//!   points.

use crate::sim::{Costs, PositionInfo, Trade};
use ezt_broker::{ConnectionSpec, Environment};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;

/// Kind of the record that describes a paper run (named after the deployment's id).
pub const RUN_KIND: &str = "paper_run";
/// Kind of the records that hold a run's results, one per processed bar (`<id>@<bar label>`).
pub const POINT_KIND: &str = "paper_point";

/// Refuses a brokerage connection that could reach real money: its environment must be `paper`,
/// and it must not send anything to a host that the mapping's live environment uses (a mapping
/// whose paper and live environments share a host cannot be told apart, so it is refused too).
pub fn check_sandbox(spec: &ConnectionSpec) -> Result<(), String> {
    if spec.environment() != Environment::Paper {
        return Err(format!("paper runs only trade through paper (sandbox) connections; `{}` uses real money", spec.name()));
    }
    let live = spec.mapping.live_hosts();
    if let Some(h) = spec.hosts().into_iter().find(|h| live.contains(h)) {
        return Err(format!("paper runs only trade through sandbox hosts; `{}` would send requests to {h}, a host of {}'s real-money environment", spec.name(), spec.mapping.api));
    }
    Ok(())
}

/// A paper run as it is stored (the deployment's settings that matter for reading its results).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Run {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub strategy_file: Option<String>,
    pub machine: String,
    pub symbols: Vec<String>,
    /// `simulated`, or the brokerage connection's name.
    pub execution: String,
    /// What the feed is, in words.
    pub feed: String,
    pub initial_cash: f64,
    pub created_ms: u64,
    /// The simulated account's fee and slippage in basis points (none at a brokerage, and in runs
    /// saved before this was kept).
    #[serde(default)]
    pub rates: Option<(f64, f64)>,
    #[serde(default)]
    pub warmup_bars: usize,
    /// The deployment's status when it last changed (`running`, `paused`, `stopped`...).
    pub status: String,
    #[serde(default)]
    pub reason: String,
    pub updated_ms: u64,
}

/// One fill, as kept with a point.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Fill {
    pub label: String,
    pub symbol: String,
    pub side: String,
    pub shares: f64,
    pub price: f64,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub pnl: Option<f64>,
    #[serde(default)]
    pub fee: f64,
    #[serde(default)]
    pub slippage: f64,
    /// The reason the strategy gave with the order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl From<&Trade> for Fill {
    fn from(t: &Trade) -> Self {
        Fill { label: t.label.clone(), symbol: t.symbol.clone(), side: t.side.to_owned(), shares: t.shares, price: t.price, state: t.state.clone(), pnl: t.pnl, fee: t.fee, slippage: t.slippage, reason: t.reason.clone() }
    }
}

/// A position after a bar.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Holding {
    pub symbol: String,
    pub shares: f64,
    pub avg_cost: f64,
    pub value: f64,
}

impl From<&PositionInfo> for Holding {
    fn from(p: &PositionInfo) -> Self {
        Holding { symbol: p.symbol.clone(), shares: p.shares, avg_cost: p.avg_cost, value: p.value }
    }
}

/// The state of a run after one bar.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Point {
    pub run: String,
    /// The bar's label (its time, ISO 8601).
    pub label: String,
    /// When the bar was processed (Unix ms).
    pub ts_ms: u64,
    pub equity: f64,
    pub cash: f64,
    pub closes: BTreeMap<String, f64>,
    #[serde(default)]
    pub positions: Vec<Holding>,
    #[serde(default)]
    pub fills: Vec<Fill>,
}

/// A run with its headline numbers, for a list.
#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    #[serde(flatten)]
    pub run: Run,
    /// Whether the deployment still exists in this Studio.
    pub deployed: bool,
    pub days: usize,
    pub first_label: Option<String>,
    pub last_label: Option<String>,
    pub equity: f64,
    pub pnl: f64,
    pub return_pct: f64,
    pub buy_hold_pct: f64,
    pub max_drawdown_pct: f64,
    pub buy_hold_max_drawdown_pct: f64,
    pub fills: usize,
}

/// A run's whole history, ready to chart.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub summary: RunSummary,
    pub labels: Vec<String>,
    pub equity: Vec<f64>,
    pub buy_hold: Vec<f64>,
    /// Drawdown from the running peak, as a non-positive percentage.
    pub drawdown_pct: Vec<f64>,
    pub buy_hold_drawdown_pct: Vec<f64>,
    pub cash: Vec<f64>,
    pub fills: Vec<Fill>,
    pub closed_trades: usize,
    pub win_rate_pct: Option<f64>,
    pub realized_pnl: f64,
    /// What trading cost (none for a run saved before costs were kept).
    pub costs: Option<Costs>,
    /// The positions after the last bar.
    pub positions: Vec<Holding>,
}

/// Drawdowns from the running peak (non-positive percentages) and the largest one (positive).
fn drawdowns(values: &[f64]) -> (Vec<f64>, f64) {
    let mut peak = f64::MIN;
    let mut worst = 0.0f64;
    let dd = values
        .iter()
        .map(|&v| {
            peak = peak.max(v);
            let d = if peak > 0.0 { (peak - v) / peak * 100.0 } else { 0.0 };
            worst = worst.max(d);
            -d
        })
        .collect();
    (dd, worst)
}

/// Builds the report of `run` from its points (any order).
pub fn build_report(run: Run, mut points: Vec<Point>, deployed: bool) -> Report {
    points.sort_by(|a, b| a.label.cmp(&b.label).then(a.ts_ms.cmp(&b.ts_ms)));
    // A bar saved twice (it cannot normally happen) counts once: the later save wins.
    points.dedup_by(|later, earlier| {
        if later.label == earlier.label {
            std::mem::swap(later, earlier);
            true
        } else {
            false
        }
    });
    let cash0 = run.initial_cash;
    let first = points.first().map(|p| p.closes.clone()).unwrap_or_default();
    let n_syms = first.len().max(1) as f64;
    let buy_hold: Vec<f64> = points
        .iter()
        .map(|p| {
            if first.is_empty() {
                return cash0;
            }
            // equal amounts of each symbol, bought at the first bar's close
            first.iter().map(|(s, f0)| cash0 / n_syms * p.closes.get(s).copied().filter(|c| *c > 0.0).unwrap_or(*f0) / f0).sum()
        })
        .collect();
    let equity: Vec<f64> = points.iter().map(|p| p.equity).collect();
    let (drawdown_pct, max_dd) = drawdowns(&equity);
    let (buy_hold_drawdown_pct, bh_max_dd) = drawdowns(&buy_hold);
    let fills: Vec<Fill> = points.iter().flat_map(|p| p.fills.iter().cloned()).collect();
    let closes: Vec<f64> = fills.iter().filter_map(|f| f.pnl).collect();
    let last_equity = equity.last().copied().unwrap_or(cash0);
    let last_bh = buy_hold.last().copied().unwrap_or(cash0);
    let pct = |v: f64| if cash0 > 0.0 { (v / cash0 - 1.0) * 100.0 } else { 0.0 };
    let summary = RunSummary {
        deployed,
        days: points.len(),
        first_label: points.first().map(|p| p.label.clone()),
        last_label: points.last().map(|p| p.label.clone()),
        equity: last_equity,
        pnl: last_equity - cash0,
        return_pct: pct(last_equity),
        buy_hold_pct: pct(last_bh),
        max_drawdown_pct: max_dd,
        buy_hold_max_drawdown_pct: bh_max_dd,
        fills: fills.len(),
        run,
    };
    Report {
        labels: points.iter().map(|p| p.label.clone()).collect(),
        cash: points.iter().map(|p| p.cash).collect(),
        positions: points.last().map(|p| p.positions.clone()).unwrap_or_default(),
        closed_trades: closes.len(),
        win_rate_pct: (!closes.is_empty()).then(|| closes.iter().filter(|p| **p > 0.0).count() as f64 / closes.len() as f64 * 100.0),
        realized_pnl: closes.iter().sum(),
        costs: (summary.run.rates.is_some() || summary.run.execution != "simulated").then(|| {
            Costs::new(summary.run.rates, fills.iter().map(|f| f.fee).sum(), fills.iter().map(|f| f.slippage).sum(), cash0, last_equity)
        }),
        summary,
        equity,
        buy_hold,
        drawdown_pct,
        buy_hold_drawdown_pct,
        fills,
    }
}

fn point_name(run: &str, label: &str) -> String {
    format!("{run}@{label}")
}

fn db_err(e: com::status::Status) -> String {
    match e {
        com::status::Status::Failed(e) => e.what().to_owned(),
        other => other.to_string(),
    }
}

/// Paper runs and their results, kept in a database.
pub struct PaperResults {
    db: Mutex<Box<dyn com::db::Store>>,
    place: String,
}

impl PaperResults {
    /// Opens the database `cfg` describes (creating its tables if the backend does that).
    pub fn open(cfg: &com::db::DbConfig) -> Result<Self, String> {
        let db = com::db::open(cfg).map_err(|e| format!("cannot keep paper results in the database {}: {}", cfg.to_url(), db_err(e)))?;
        Ok(Self::new(db, cfg.to_url()))
    }

    /// `place` says where the database is, in words (no password).
    pub fn new(db: Box<dyn com::db::Store>, place: String) -> Self {
        Self { db: Mutex::new(db), place }
    }

    /// An in-memory database, for tests.
    pub fn in_memory() -> Self {
        Self::open(&com::db::DbConfig::from_url("sqlite::memory:").expect("url")).expect("sqlite")
    }

    pub fn describe(&self) -> String {
        format!("the database {}", self.place)
    }

    fn with<T>(&self, f: impl FnOnce(&mut com::db::Configs) -> com::db::DbResult<T>) -> Result<T, String> {
        let mut db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut c = com::db::Configs::new(db.as_mut());
        f(&mut c).map_err(db_err)
    }

    /// Adds or updates a run.
    pub fn save_run(&self, run: &Run) -> Result<(), String> {
        let body = serde_json::to_value(run).map_err(|e| e.to_string())?;
        self.with(|c| c.put(RUN_KIND, &run.id, &body, None)).map(|_| ())
    }

    /// Saves a run's state after one bar (replacing one saved for the same bar).
    pub fn save_point(&self, p: &Point) -> Result<(), String> {
        let body = serde_json::to_value(p).map_err(|e| e.to_string())?;
        self.with(|c| c.put(POINT_KIND, &point_name(&p.run, &p.label), &body, None)).map(|_| ())
    }

    pub fn run(&self, id: &str) -> Result<Option<Run>, String> {
        let r = self.with(|c| c.get(RUN_KIND, id))?;
        Ok(r.and_then(|r| serde_json::from_value(r.body).ok()))
    }

    fn runs_raw(&self) -> Result<Vec<Run>, String> {
        let records = self.with(|c| c.list(Some(RUN_KIND)))?;
        Ok(records.into_iter().filter_map(|r| serde_json::from_value(r.body).ok()).collect())
    }

    /// Every point of every run, grouped by run.
    fn points_by_run(&self) -> Result<BTreeMap<String, Vec<Point>>, String> {
        let records = self.with(|c| c.list(Some(POINT_KIND)))?;
        let mut out: BTreeMap<String, Vec<Point>> = BTreeMap::new();
        for r in records {
            if let Ok(p) = serde_json::from_value::<Point>(r.body) {
                out.entry(p.run.clone()).or_default().push(p);
            }
        }
        Ok(out)
    }

    pub fn points(&self, id: &str) -> Result<Vec<Point>, String> {
        let prefix = format!("{id}@");
        let records = self.with(|c| c.list(Some(POINT_KIND)))?;
        Ok(records.into_iter().filter(|r| r.name.starts_with(&prefix)).filter_map(|r| serde_json::from_value::<Point>(r.body).ok()).filter(|p| p.run == id).collect())
    }

    /// Every run with its headline numbers, newest first. `deployed` says whether a deployment id
    /// still exists in this Studio.
    pub fn summaries(&self, deployed: &dyn Fn(&str) -> bool) -> Result<Vec<RunSummary>, String> {
        let mut points = self.points_by_run()?;
        let mut out: Vec<RunSummary> = self
            .runs_raw()?
            .into_iter()
            .map(|run| {
                let pts = points.remove(&run.id).unwrap_or_default();
                let d = deployed(&run.id);
                build_report(run, pts, d).summary
            })
            .collect();
        out.sort_by(|a, b| b.run.created_ms.cmp(&a.run.created_ms));
        Ok(out)
    }

    /// One run's whole history, or None if there is no such run.
    pub fn report(&self, id: &str, deployed: bool) -> Result<Option<Report>, String> {
        let Some(run) = self.run(id)? else { return Ok(None) };
        let points = self.points(id)?;
        Ok(Some(build_report(run, points, deployed)))
    }

    /// Removes a run and all its points. False if there was no such run.
    pub fn delete(&self, id: &str) -> Result<bool, String> {
        let prefix = format!("{id}@");
        let names: Vec<String> = self.with(|c| c.list(Some(POINT_KIND)))?.into_iter().map(|r| r.name).filter(|n| n.starts_with(&prefix)).collect();
        for n in names {
            self.with(|c| c.delete(POINT_KIND, &n))?;
        }
        self.with(|c| c.delete(RUN_KIND, id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(id: &str) -> Run {
        Run {
            id: id.into(),
            name: "trend".into(),
            strategy_file: Some("trend_rider.sm".into()),
            machine: "TrendRider".into(),
            symbols: vec!["AAA".into(), "BBB".into()],
            execution: "tradier-sandbox".into(),
            feed: "daily bars".into(),
            initial_cash: 1000.0,
            created_ms: 1,
            rates: Some((0.0, 0.0)),
            warmup_bars: 0,
            status: "running".into(),
            reason: String::new(),
            updated_ms: 1,
        }
    }

    fn point(run: &str, day: u32, equity: f64, a: f64, b: f64, fills: Vec<Fill>) -> Point {
        Point {
            run: run.into(),
            label: format!("2027-01-{day:02}T00:00:00Z"),
            ts_ms: day as u64,
            equity,
            cash: equity,
            closes: BTreeMap::from([("AAA".into(), a), ("BBB".into(), b)]),
            positions: vec![],
            fills,
        }
    }

    fn fill(pnl: Option<f64>) -> Fill {
        Fill { label: "x".into(), symbol: "AAA".into(), side: if pnl.is_some() { "sell" } else { "buy" }.into(), shares: 1.0, price: 10.0, state: String::new(), pnl, fee: 0.0, slippage: 0.0, reason: None }
    }

    #[test]
    fn report_compares_with_buy_and_hold_of_the_same_symbols() {
        let pts = vec![
            point("r", 3, 1100.0, 12.0, 20.0, vec![fill(Some(50.0))]),
            point("r", 1, 1000.0, 10.0, 20.0, vec![fill(None)]),
            point("r", 2, 900.0, 11.0, 20.0, vec![fill(Some(-20.0))]),
        ];
        let r = build_report(run("r"), pts, true);
        assert_eq!(r.labels.len(), 3);
        assert!(r.labels.windows(2).all(|w| w[0] < w[1]), "sorted by bar");
        // half the cash in each symbol at the first close: AAA 10 -> 12 is +20% on half, BBB flat
        assert!((r.buy_hold[2] - 1100.0).abs() < 1e-9, "{:?}", r.buy_hold);
        assert!((r.summary.buy_hold_pct - 10.0).abs() < 1e-9);
        assert!((r.summary.return_pct - 10.0).abs() < 1e-9);
        assert!((r.summary.pnl - 100.0).abs() < 1e-9);
        assert!((r.summary.max_drawdown_pct - 10.0).abs() < 1e-9, "1000 -> 900");
        assert_eq!(r.summary.buy_hold_max_drawdown_pct, 0.0);
        assert_eq!(r.drawdown_pct, vec![0.0, -10.0, 0.0]);
        assert_eq!((r.summary.fills, r.closed_trades), (3, 2));
        assert_eq!(r.win_rate_pct, Some(50.0));
        assert!((r.realized_pnl - 30.0).abs() < 1e-9);
    }

    #[test]
    fn an_empty_run_reports_its_starting_cash() {
        let r = build_report(run("r"), vec![], false);
        assert_eq!((r.summary.days, r.summary.equity, r.summary.return_pct), (0, 1000.0, 0.0));
        assert!(r.summary.first_label.is_none());
    }

    #[test]
    fn runs_and_points_are_kept_in_the_database_and_outlive_each_other() {
        let db = PaperResults::in_memory();
        db.save_run(&run("aaa")).unwrap();
        db.save_run(&Run { created_ms: 5, ..run("bbb") }).unwrap();
        db.save_point(&point("aaa", 1, 1000.0, 10.0, 20.0, vec![])).unwrap();
        db.save_point(&point("aaa", 2, 1010.0, 10.0, 20.0, vec![])).unwrap();
        // the same bar saved again replaces it
        db.save_point(&point("aaa", 2, 1020.0, 10.0, 20.0, vec![])).unwrap();
        db.save_point(&point("bbb", 1, 1000.0, 10.0, 20.0, vec![])).unwrap();
        let list = db.summaries(&|id| id == "aaa").unwrap();
        assert_eq!(list.iter().map(|s| s.run.id.as_str()).collect::<Vec<_>>(), ["bbb", "aaa"], "newest first");
        let a = list.iter().find(|s| s.run.id == "aaa").unwrap();
        assert_eq!((a.days, a.equity, a.deployed), (2, 1020.0, true));
        let r = db.report("aaa", true).unwrap().unwrap();
        assert_eq!(r.equity, vec![1000.0, 1020.0]);
        assert!(db.report("nope", false).unwrap().is_none());
        // a run id that is a prefix of another does not pick up the other's points
        db.save_run(&run("aa")).unwrap();
        assert_eq!(db.points("aa").unwrap().len(), 0);
        assert!(db.delete("aaa").unwrap());
        assert!(db.points("aaa").unwrap().is_empty());
        assert_eq!(db.points("bbb").unwrap().len(), 1, "other runs are untouched");
        assert!(!db.delete("aaa").unwrap());
    }

    fn spec(v: serde_json::Value) -> ConnectionSpec {
        let file: serde_json::Value = serde_json::from_str(include_str!("../../../examples/brokers/tradier.json")).unwrap();
        let mapping = file["configs"].as_array().unwrap().iter().find(|c| c["kind"] == "broker_mapping").unwrap()["body"].clone();
        let mut conn = json!({"name": "t", "credentials": {"token": {"env": "T"}, "account": {"env": "A"}}});
        for (k, val) in v.as_object().unwrap() {
            conn[k] = val.clone();
        }
        conn["mapping"] = mapping;
        ConnectionSpec::parse(&conn).unwrap()
    }

    #[test]
    fn only_sandbox_connections_pass() {
        assert!(check_sandbox(&spec(json!({}))).is_ok(), "the Tradier sandbox");
        assert!(check_sandbox(&spec(json!({"base_url": "http://127.0.0.1:18900"}))).is_ok(), "a local stand-in");
        let live = check_sandbox(&spec(json!({"environment": "live"}))).unwrap_err();
        assert!(live.contains("real money"), "{live}");
    }

    #[test]
    fn a_mapping_whose_paper_environment_points_at_the_live_host_is_refused() {
        let file: serde_json::Value = serde_json::from_str(include_str!("../../../examples/brokers/tradier.json")).unwrap();
        let mut mapping = file["configs"].as_array().unwrap().iter().find(|c| c["kind"] == "broker_mapping").unwrap()["body"].clone();
        mapping["environments"]["paper"]["base_url"] = "https://api.tradier.com".into();
        let conn = json!({"name": "t", "mapping": mapping, "credentials": {"token": {"env": "T"}, "account": {"env": "A"}}});
        let spec = ConnectionSpec::parse(&conn).unwrap();
        let e = check_sandbox(&spec).unwrap_err();
        assert!(e.contains("api.tradier.com"), "{e}");
    }
}
