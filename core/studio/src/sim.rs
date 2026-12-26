//! A preview simulator for SML strategies.
//!
//! It interprets the strategy's AST over historical (or synthetic) bars and
//! mirrors the execution model of the generated C++ runtime:
//!
//! * a process wakes up on its interval (or on every bar if it `listen`s);
//! * on each wake-up it runs the actions of its **current** state, then tries the
//!   state's `goto`s in order; the first true guard changes the state, and the
//!   new state runs on the *next* wake-up, or in the same one after `goto X now`
//!   (each state at most once per wake-up);
//! * guards are plain booleans, evaluated on every wake-up.
//!
//! What it deliberately is **not**: the C++ engine. `SandBox` in the runtime
//! only counts shares; here orders fill at the bar's close (or, if the run asks for
//! it, at the next bar's open) against a simulated cash balance so that a backtest has a P&L. Constructs the simulator cannot
//! model (inline C++, `history()`, `record`, ...) stop the run with an error
//! naming the line, rather than being silently skipped.

use crate::ast::{self, BinOp, Expr, Stmt, StmtKind};
use ezt_broker::{self as bk, options, Broker};
use crate::market::{self, Bar, Market};
use crate::members::Kind;
use crate::session::{self, Sessions};
use crate::model::{EventDef, Interval, Machine, Process, Strategy};
use crate::syntax::{Rule, SmlParser};
use ezt_data::calendar::Moment;
use pest::Parser;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::collections::{BTreeMap, HashMap};

pub(crate) mod ai;
pub(crate) mod indicators;
mod stats;
pub mod news;
pub use news::News;
pub mod financials;
pub use financials::Financials;

/// Whether `name` is a function every strategy can call.
pub(crate) fn is_builtin(name: &str) -> bool {
    name == "news" || name == "financials" || stdlib::FUNCTIONS.contains(&name) || stats::FUNCTIONS.contains(&name)
}
pub(crate) mod stdlib;
#[cfg(test)]
mod lang_tests;

pub use ai::{for_backtest, AiMode, MAX_BACKTEST_CALLS};

const MAX_STEPS: u64 = 50_000_000;
const MAX_LOOP: usize = 10_000;
const MAX_DEPTH: usize = 32;
/// The clock of bars whose labels are not dates: 2024-01-01, in days since 1970-01-01.
const SYNTHETIC_START_DAY: f64 = 19_723.0;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SimError {
    pub line: Option<usize>,
    pub bar: Option<usize>,
    pub message: String,
}

impl std::fmt::Display for SimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(l) = self.line {
            write!(f, "line {l}: ")?;
        }
        write!(f, "{}", self.message)?;
        if let Some(b) = self.bar {
            write!(f, " (bar {b})")?;
        }
        Ok(())
    }
}

/// Internal failure: a real error, or "not enough history yet" which just
/// skips the current wake-up.
enum Fail {
    Err(SimError),
    NoHistory,
}

type R<T> = Result<T, Fail>;

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Unit,
    Num(f64),
    Bool(bool),
    Str(String),
    Dur(f64),
    Pos { sym: String, shares: f64 },
    Tick { sym: String, off: i64 },
    Tickers,
    Account,
    /// A handle to an order placed through the account (its id).
    Order(String),
    List(Vec<Value>),
    /// String keys to values (`Map()`, `m["k"] = v`).
    Map(BTreeMap<String, Value>),
    /// An indicator of a ticker, `off` bars back (`Tickers[s].sma(20)`).
    Ind { kind: indicators::IndKind, sym: String, n: usize, off: i64 },
    /// An AI connection (`""` = the default one).
    Ai(String),
}

impl Value {
    /// The built-in value whose listed fields and methods it has.
    fn members(&self) -> Option<Kind> {
        Some(match self {
            Value::Tick { .. } => Kind::Ticker,
            Value::Ind { .. } => Kind::Indicator,
            Value::Account => Kind::Account,
            Value::Pos { .. } => Kind::Position,
            Value::Order(_) => Kind::Order,
            _ => return None,
        })
    }

    fn kind(&self) -> &'static str {
        match self {
            Value::Unit => "an uninitialised value",
            Value::Num(_) => "a number",
            Value::Bool(_) => "a boolean",
            Value::Str(_) => "a string",
            Value::Dur(_) => "a duration",
            Value::Pos { .. } => "a position",
            Value::Tick { .. } => "a ticker",
            Value::Tickers => "`Tickers`",
            Value::Account => "an account",
            Value::Order(_) => "an order",
            Value::List(_) => "a list",
            Value::Map(_) => "a map",
            Value::Ind { .. } => "an indicator",
            Value::Ai(_) => "an AI connection",
        }
    }

    fn show(&self) -> String {
        match self {
            Value::Num(n) => format!("{n}"),
            Value::Bool(b) => b.to_string(),
            Value::Str(s) => s.clone(),
            Value::Dur(d) => ast::show_duration(*d),
            Value::Pos { sym, shares } => format!("{shares} {sym}"),
            Value::Order(id) => format!("order {id}"),
            Value::List(items) => format!("[{}]", items.iter().map(Value::show).collect::<Vec<_>>().join(", ")),
            Value::Map(m) => format!("{{{}}}", m.iter().map(|(k, v)| format!("{k}: {}", v.show())).collect::<Vec<_>>().join(", ")),
            Value::Ai(name) if name.is_empty() => "AI".into(),
            Value::Ai(name) => format!("AI `{name}`"),
            other => other.kind().to_owned(),
        }
    }
}

#[derive(Default)]
struct Env {
    scopes: Vec<HashMap<String, Value>>,
}

impl Env {
    fn has(&self, name: &str) -> bool {
        self.scopes.iter().any(|s| s.contains_key(name))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub machine: Option<String>,
    /// Parameter overrides: numbers, booleans, strings (`"5 min"`, `"AAPL"`) or arrays.
    pub params: BTreeMap<String, serde_json::Value>,
    pub initial_cash: f64,
    /// Trading cost per fill, in basis points of the traded value.
    pub fee_bps: f64,
    /// How much worse than the quoted price market and stop orders fill, in basis points.
    pub slippage_bps: f64,
    /// When market orders fill on the simulated account.
    pub fill: bk::FillRule,
    /// Finer prices inside each bar, used only to match resting orders in the order
    /// the moves happened.
    #[serde(skip)]
    pub detail: Arc<Detail>,
    /// News the strategy can read (none: `news()` is empty).
    #[serde(skip)]
    pub news: Option<Arc<News>>,
    /// Company figures the strategy can read (none: `financials()` gives its fallback).
    #[serde(skip)]
    pub financials: Option<Arc<Financials>>,
    pub risk: Risk,
    /// How options are listed, priced and settled on the simulated account, and the
    /// contract size and expiry time the engine books them with. All have defaults.
    pub options: options::SimulatedOptions,
    /// The trading calendar behind `session`.
    #[serde(skip)]
    pub session: Sessions,
    /// Prefix of the client order ids (a deployment uses its own id, so ids are unique per deployment).
    #[serde(skip)]
    pub client_prefix: Option<String>,
}

/// For each symbol, the finer candles inside bar 0, bar 1, ... (empty where there are none).
pub type Detail = BTreeMap<String, Vec<Vec<bk::Candle>>>;

/// Guards enforced by the engine itself.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Risk {
    /// A buy that would take a position above this value (at the fill price) is reduced.
    pub max_position_value: Option<f64>,
}

impl Default for Config {
    fn default() -> Self {
        Self { machine: None, params: BTreeMap::new(), initial_cash: 100_000.0, fee_bps: 0.0, slippage_bps: 0.0, fill: bk::FillRule::default(), detail: Default::default(), news: None, financials: None, risk: Risk::default(), options: options::SimulatedOptions::default(), session: Sessions::Unset, client_prefix: None }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Trade {
    pub bar: usize,
    pub label: String,
    pub symbol: String,
    pub side: &'static str,
    pub shares: f64,
    pub price: f64,
    pub process: String,
    pub state: String,
    /// Realised profit of a sell (after fees), against the average cost.
    pub pnl: Option<f64>,
    /// The fee of this fill, in money.
    pub fee: f64,
    /// What slippage cost on this fill, in money (it is in `price` already).
    pub slippage: f64,
    /// Why, as the strategy gave it with the order: `account.sell(sym, n, "stop loss")`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The longest reason kept with an order, in characters.
const MAX_REASON: usize = 100;

#[derive(Debug, Clone, Serialize)]
pub struct Timeline {
    pub process: String,
    pub states: Vec<String>,
    /// State index (into `states`) the process was in when it woke on each bar.
    pub series: Vec<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    pub bars: usize,
    pub initial_cash: f64,
    pub final_equity: f64,
    pub total_return_pct: f64,
    pub buy_hold_return_pct: f64,
    pub max_drawdown_pct: f64,
    pub fills: usize,
    pub closed_trades: usize,
    pub win_rate_pct: Option<f64>,
    pub realized_pnl: f64,
    pub exposure_pct: f64,
    /// What trading cost. `total_return_pct` is after these costs.
    pub costs: Costs,
    /// When market orders filled; none when a brokerage filled them.
    pub fill: Option<bk::FillRule>,
    /// The same in words, for whoever reads the results.
    pub fill_note: String,
}

fn fill_note(rule: Option<bk::FillRule>) -> String {
    match rule {
        Some(bk::FillRule::SameClose) => "Market orders filled at the close of the bar they were placed on, the same price the strategy had just read. Real orders go out after that, so expect somewhat worse, above all on short bars.",
        Some(bk::FillRule::NextOpen) => "Market orders filled at the open of the bar after the one they were placed on.",
        None => "The brokerage filled the orders.",
    }
    .to_owned()
}

/// An order placed on the last bar, which had no next bar to fill on.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Unfilled {
    pub bar: usize,
    pub label: String,
    pub symbol: String,
    pub side: &'static str,
    pub shares: f64,
    /// `market`, `limit 95` and so on.
    pub order: String,
    pub process: String,
    pub state: String,
}

/// What trading cost in a run, and the rates it was charged at.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Costs {
    /// The simulated account's rates; none when a brokerage filled the orders.
    pub fee_bps: Option<f64>,
    pub slippage_bps: Option<f64>,
    pub fees_paid: f64,
    pub slippage_paid: f64,
    pub total_paid: f64,
    /// The return of the same fills with the costs given back.
    pub return_before_costs_pct: f64,
    pub return_after_costs_pct: f64,
    /// The same in words, for whoever reads the results.
    pub note: String,
}

impl Costs {
    /// `rates` are a simulated account's fee and slippage in basis points; none at a brokerage.
    pub fn new(rates: Option<(f64, f64)>, fees_paid: f64, slippage_paid: f64, initial_cash: f64, equity: f64) -> Costs {
        let total_paid = fees_paid + slippage_paid;
        let pct = |v: f64| if initial_cash > 0.0 { (v / initial_cash - 1.0) * 100.0 } else { 0.0 };
        let note = match rates {
            Some((fee, slip)) if fee == 0.0 && slip == 0.0 => {
                "No trading costs were counted: the fee and the slippage are both zero. With real costs the result would be worse.".to_owned()
            }
            Some((fee, slip)) => format!("Each trade paid a fee of {fee} bps, and market and stop orders filled {slip} bps worse than the price (100 bps is 1%)."),
            None => "The fees are those the brokerage reported. Slippage is not counted apart: it is in the prices the orders filled at.".to_owned(),
        };
        Costs {
            fee_bps: rates.map(|r| r.0),
            slippage_bps: rates.map(|r| r.1),
            fees_paid,
            slippage_paid,
            total_paid,
            return_before_costs_pct: pct(equity + total_paid),
            return_after_costs_pct: pct(equity),
            note,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Backtest {
    pub machine: String,
    pub symbol: String,
    /// Every symbol in the run; `bars` and `position` are those of `symbol`.
    pub symbols: Vec<String>,
    pub bars: Vec<Bar>,
    /// Closing prices of the other symbols, bar for bar with `bars`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub closes: BTreeMap<String, Vec<f64>>,
    pub equity: Vec<f64>,
    /// The same cash split equally between the symbols on the first bar and held.
    pub buy_hold: Vec<f64>,
    pub drawdown_pct: Vec<f64>,
    /// Shares held of the primary symbol after each bar.
    pub position: Vec<f64>,
    pub trades: Vec<Trade>,
    /// With orders that fill at the next open: those of the last bar, which did not fill.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unfilled: Vec<Unfilled>,
    pub timelines: Vec<Timeline>,
    pub stats: Stats,
    pub warnings: Vec<String>,
    pub logs: Vec<String>,
    /// Final state of every process instance.
    pub final_states: BTreeMap<String, String>,
    /// AI calls the strategy made, and how many of them used their fallback.
    pub ai_calls: u64,
    pub ai_fallbacks: u64,
}

/// Shares or contracts held: negative for a short option. Prices are per share.
struct Holding {
    shares: f64,
    avg_cost: f64,
    /// Latest price seen (options have no bars of their own).
    mark: f64,
}

struct Instance {
    name: String,
    proc_idx: usize,
    state: usize,
    /// Whether the state's `on enter` block has run since the state was entered.
    entered: bool,
    /// The states it was in during the latest wake, from the one it woke in to the one it is in now.
    path: Vec<usize>,
    env: Env,
    started: bool,
    every: usize,
    wakes_every_bar: bool,
    /// `every` in milliseconds (none for processes without an interval); used on the wall clock.
    every_ms: Option<f64>,
    /// On the wall clock: when this timed process is next due (Unix ms).
    due_ms: Option<i64>,
}

/// How a running engine decides which timed processes wake on a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Clock {
    /// `every` is rounded to whole bars (backtests, replays and polled feeds).
    #[default]
    Bars,
    /// Each step carries its own time in milliseconds: processes that listen wake on each new
    /// price, and `every 100 ms` wakes when 100 ms have passed (live streams).
    Wall,
}

/// The bar, process and state an order that did not fill at once came from.
#[derive(Debug, Clone, Default)]
struct Origin {
    bar: usize,
    process: String,
    state: String,
    reason: Option<String>,
}

/// Mutable simulation data that lives between steps (so a run can be paused,
/// resumed and inspected). `Interp` only borrows the immutable parts.
#[derive(Default)]
struct State {
    mvars: HashMap<String, Value>,
    bar: usize,
    /// Time of the current bar, in days since 1970-01-01 (UTC).
    now: f64,
    /// Contract size and expiry time of options.
    opts: options::SimulatedOptions,
    /// Fee rate used only to size buys (the paper broker charges it; real brokers report their own).
    fee: f64,
    holdings: BTreeMap<String, Holding>,
    broker: Option<Box<dyn Broker>>,
    tracker: bk::FillTracker,
    /// Whether an order was placed since this was last cleared.
    ordered: bool,
    /// Orders that are still working at the broker.
    working: Vec<String>,
    /// Where each of them was placed.
    placed_by: HashMap<String, Origin>,
    /// The reason given with the order that is being placed or filled now.
    reason: Option<String>,
    /// When market orders fill; none at a brokerage.
    fill: Option<bk::FillRule>,
    /// Orders that waited for the next open and then filled in part or not at all: how many, and what the first said.
    cut_short: (usize, String),
    /// Latest snapshot of every order the strategy can hold a handle to.
    orders: HashMap<String, bk::Order>,
    seq: u64,
    prefix: String,
    account: Option<bk::Account>,
    /// Order ids, oldest first (for display).
    recent: std::collections::VecDeque<String>,
    /// Orders sent during the current step, described for the activity feed.
    placed: Vec<String>,
    realized: f64,
    /// Fees and slippage paid so far, in money.
    fees_paid: f64,
    slippage_paid: f64,
    /// The simulated account's fee and slippage (basis points); none at a brokerage.
    rates: Option<(f64, f64)>,
    closes: usize,
    wins: usize,
    trades: Vec<Trade>,
    logs: Vec<String>,
    warnings: Vec<String>,
    warned_cash: bool,
    steps: u64,
    line: usize,
    depth: usize,
    cur_process: String,
    cur_state: String,
    risk: Risk,
    /// Risk-guard actions of the current step (drained into the step report).
    notes: Vec<String>,
    /// Indicator values computed so far (EMA, RSI and ATR build on their past).
    ind: std::cell::RefCell<indicators::Memo>,
    /// How AI calls are answered in this run (none: every call falls back).
    ai: Option<Box<dyn ezt_inference::Inference>>,
    /// Outcome of the latest AI call (`None` = it worked).
    ai_last_error: Option<String>,
    /// AI problems already reported, so each is reported once.
    ai_reported: std::collections::HashSet<String>,
    ai_calls: u64,
    ai_fallbacks: u64,
    news: Option<Arc<News>>,
    financials: Option<Arc<Financials>>,
    sessions: Sessions,
    /// `session` on the current bar (none before the first bar, or when the strategy does not read it).
    session: Option<Result<Moment, String>>,
}

struct Interp<'a> {
    machine: &'a Machine,
    market: &'a Market,
    events: HashMap<&'a str, &'a EventDef>,
    st: State,
}

enum Flow {
    Normal,
    Return(Value),
    Break,
    Continue,
}

impl<'a> Interp<'a> {
    fn err<T>(&self, msg: impl Into<String>) -> R<T> {
        Err(Fail::Err(SimError { line: Some(self.st.line).filter(|l| *l > 0), bar: Some(self.st.bar), message: msg.into() }))
    }

    // ---- variables -----------------------------------------------------

    fn lookup(&self, env: &Env, name: &str) -> R<Value> {
        for s in env.scopes.iter().rev() {
            if let Some(v) = s.get(name) {
                return Ok(v.clone());
            }
        }
        if let Some(v) = self.st.mvars.get(name) {
            return Ok(v.clone());
        }
        match name {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            "Tickers" => Ok(Value::Tickers),
            "SandBox" | "Broker" => Ok(Value::Account),
            "AI" => Ok(Value::Ai(String::new())),
            session::NAME => self.err(session::alone()),
            _ => self.err(format!("unknown name `{name}` (not a parameter, variable or standard-library item)")),
        }
    }

    fn session(&self, field: &str) -> R<Value> {
        let m = match &self.st.session {
            None => return self.err("`session` has no price yet"),
            Some(Err(e)) => return self.err(e.clone()),
            Some(Ok(m)) => m,
        };
        Ok(match field {
            "date" => Value::Str(m.date.clone()),
            "minute" => Value::Num(m.minute as f64),
            "minutes_left" => Value::Num(m.minutes_left as f64),
            "is_open" => Value::Bool(m.is_open),
            "is_last_bar" => Value::Bool(m.is_last_bar),
            _ => return self.err(format!("`session` has no `{field}`; it has {}", session::FIELDS.join(", "))),
        })
    }

    fn assign(&mut self, env: &mut Env, name: &str, v: Value) -> R<()> {
        for s in env.scopes.iter_mut().rev() {
            if let Some(slot) = s.get_mut(name) {
                *slot = v;
                return Ok(());
            }
        }
        if let Some(slot) = self.st.mvars.get_mut(name) {
            *slot = v;
            return Ok(());
        }
        self.err(format!("cannot assign to `{name}`: it is not declared"))
    }

    fn default_for(&self, ty: Option<&str>) -> Value {
        match ty.map(str::trim) {
            Some("bool") => Value::Bool(false),
            Some("Position") => Value::Pos { sym: String::new(), shares: 0.0 },
            Some("Symbol") => Value::Str(String::new()),
            Some("duration") => Value::Dur(0.0),
            Some("Account") => Value::Account,
            Some("AI") => Value::Ai(String::new()),
            Some(t) if t.starts_with("Map") => Value::Map(BTreeMap::new()),
            Some("string") | Some("String") | Some("str") => Value::Str(String::new()),
            Some(t) if t.starts_with("Vec") => Value::List(vec![]),
            Some(t) if t.starts_with("int") || t.starts_with("uint") || t == "float" => Value::Num(0.0),
            _ => Value::Unit,
        }
    }

    // ---- coercions -----------------------------------------------------

    fn close_at(&self, sym: &str, off: i64) -> R<f64> {
        let Some(bars) = self.market.series.get(sym) else {
            return self.err(format!("no price data for symbol `{sym}`"));
        };
        let idx = self.st.bar as i64 + off;
        if idx < 0 {
            return Err(Fail::NoHistory);
        }
        if idx > self.st.bar as i64 {
            return self.err("a strategy cannot look into the future");
        }
        Ok(bars[idx as usize].close)
    }

    fn tick_field(&self, sym: &str, off: i64, field: &str) -> R<f64> {
        let Some(bars) = self.market.series.get(sym) else {
            return self.err(format!("no price data for symbol `{sym}`"));
        };
        let idx = self.st.bar as i64 + off;
        if idx < 0 {
            return Err(Fail::NoHistory);
        }
        if idx > self.st.bar as i64 {
            return self.err("a strategy cannot look into the future");
        }
        let b = &bars[idx as usize];
        match field {
            "close" => Ok(b.close),
            "open" => Ok(b.open),
            "high" => Ok(b.high),
            "low" => Ok(b.low),
            "volume" => Ok(b.volume),
            other => self.err(Kind::Ticker.problem(other, false).unwrap_or_else(|| format!("not simulated: a ticker's `{other}`"))),
        }
    }

    fn num(&self, v: &Value) -> R<f64> {
        match v {
            Value::Num(n) | Value::Dur(n) => Ok(*n),
            Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
            Value::Pos { shares, .. } => Ok(*shares),
            Value::Tick { sym, off } => self.close_at(sym, *off),
            Value::Ind { kind, sym, n, off } => self.ind_value(*kind, sym, *n, *off),
            other => self.err(format!("expected a number but found {}", other.kind())),
        }
    }

    fn truthy(&self, v: &Value) -> R<bool> {
        match v {
            Value::Bool(b) => Ok(*b),
            Value::Num(n) => Ok(*n != 0.0),
            Value::Pos { shares, .. } => Ok(*shares != 0.0),
            Value::Ind { .. } => Ok(self.num(v)? != 0.0),
            other => self.err(format!("expected a condition but found {}", other.kind())),
        }
    }

    // ---- expressions ---------------------------------------------------

    fn eval(&mut self, e: &Expr, env: &mut Env) -> R<Value> {
        self.st.steps += 1;
        if self.st.steps > MAX_STEPS {
            return self.err("step limit exceeded (runaway loop?)");
        }
        Ok(match e {
            Expr::Num(n) => Value::Num(n.value),
            Expr::Str(s) => Value::Str(s.clone()),
            Expr::Dur(d) => Value::Dur(*d),
            Expr::Ident(name) => self.lookup(env, name)?,
            Expr::Not(a) => {
                let v = self.eval(a, env)?;
                Value::Bool(!self.truthy(&v)?)
            }
            Expr::Neg(a) => match self.eval(a, env)? {
                Value::Dur(d) => Value::Dur(-d),
                v => Value::Num(-self.num(&v)?),
            },
            Expr::Unit(a, secs) => {
                let v = self.eval(a, env)?;
                Value::Dur(self.num(&v)? * secs)
            }
            Expr::Bin(BinOp::And, a, b) => {
                let l = self.eval(a, env)?;
                if !self.truthy(&l)? {
                    Value::Bool(false)
                } else {
                    let r = self.eval(b, env)?;
                    Value::Bool(self.truthy(&r)?)
                }
            }
            Expr::Bin(BinOp::Or, a, b) => {
                let l = self.eval(a, env)?;
                if self.truthy(&l)? {
                    Value::Bool(true)
                } else {
                    let r = self.eval(b, env)?;
                    Value::Bool(self.truthy(&r)?)
                }
            }
            Expr::Bin(op, a, b) => {
                let l = self.eval(a, env)?;
                let r = self.eval(b, env)?;
                self.binop(*op, &l, &r)?
            }
            Expr::Assign(op, target, value) => {
                let mut v = self.eval(value, env)?;
                if let Some(op) = op {
                    let cur = self.eval(target, env)?;
                    v = self.binop(*op, &cur, &v)?;
                }
                self.assign_place(env, target, v.clone())?;
                v
            }
            Expr::Cond(c, a, b) => {
                let cv = self.eval(c, env)?;
                if self.truthy(&cv)? {
                    self.eval(a, env)?
                } else {
                    self.eval(b, env)?
                }
            }
            Expr::Member(obj, field) if matches!(&**obj, Expr::Ident(n) if n == session::NAME && !env.has(n) && !self.st.mvars.contains_key(n)) => self.session(field)?,
            Expr::Member(obj, field) => {
                let o = self.eval(obj, env)?;
                self.field(&o, field)?
            }
            Expr::Index(obj, args) => {
                let base = self.eval(obj, env)?;
                if args.len() != 1 {
                    return self.err("indexing takes exactly one argument");
                }
                let idx = self.eval(&args[0], env)?;
                self.index(base, idx)?
            }
            Expr::Call(callee, args) => self.call(callee, args, env)?,
            Expr::Range(..) => Value::List(self.range_items(e, env)?),
            Expr::List(items) => {
                let mut out = vec![];
                for i in items {
                    out.push(self.eval(i, env)?);
                }
                Value::List(out)
            }
            Expr::Unsupported(what) => return self.err(format!("not simulated: {what}")),
        })
    }

    fn range_items(&mut self, e: &Expr, env: &mut Env) -> R<Vec<Value>> {
        let Expr::Range(a, b, inclusive) = e else { unreachable!() };
        let lo = self.eval(a, env)?;
        let hi = self.eval(b, env)?;
        let (lo, hi) = (self.num(&lo)?.floor() as i64, self.num(&hi)?.floor() as i64);
        let hi = if *inclusive { hi + 1 } else { hi };
        if hi - lo > 1_000_000 {
            return self.err("range is too large");
        }
        Ok((lo..hi).map(|i| Value::Num(i as f64)).collect())
    }

    fn binop(&self, op: BinOp, a: &Value, b: &Value) -> R<Value> {
        use BinOp::*;
        if let Some(v) = self.binop_more(op, a, b)? {
            return Ok(v);
        }
        let (x, y) = (self.num(a)?, self.num(b)?);
        let dur = |v: f64| Value::Dur(v);
        Ok(match op {
            Add | Sub => {
                let r = if op == Add { x + y } else { x - y };
                if matches!(a, Value::Dur(_)) && matches!(b, Value::Dur(_)) { dur(r) } else { Value::Num(r) }
            }
            Mul => {
                if matches!(a, Value::Dur(_)) != matches!(b, Value::Dur(_)) { dur(x * y) } else { Value::Num(x * y) }
            }
            Div | Rem => {
                if y == 0.0 {
                    return self.err("division by zero");
                }
                let r = if op == Div { x / y } else { x % y };
                if matches!(a, Value::Dur(_)) && !matches!(b, Value::Dur(_)) { dur(r) } else { Value::Num(r) }
            }
            Lt => Value::Bool(x < y),
            Le => Value::Bool(x <= y),
            Gt => Value::Bool(x > y),
            Ge => Value::Bool(x >= y),
            Eq => Value::Bool(x == y),
            Ne => Value::Bool(x != y),
            And | Or => unreachable!("short-circuit operators are handled in eval"),
        })
    }

    fn field(&self, obj: &Value, field: &str) -> R<Value> {
        if let Some(problem) = obj.members().and_then(|k| k.problem(field, false)) {
            return self.err(problem);
        }
        match obj {
            Value::Pos { shares, .. } if field == "shares" => Ok(Value::Num(*shares)),
            Value::Tick { sym, off } => Ok(Value::Num(self.tick_field(sym, *off, field)?)),
            other => self.field_more(other, field),
        }
    }

    fn index(&self, base: Value, idx: Value) -> R<Value> {
        match (base, idx) {
            (Value::Tickers, Value::Str(sym)) => {
                if self.market.series.contains_key(&sym) {
                    Ok(Value::Tick { sym, off: 0 })
                } else {
                    self.err(format!("no price data for symbol `{sym}` (available: {})", self.market.symbols().join(", ")))
                }
            }
            (Value::Tick { sym, off }, Value::Dur(d)) => {
                let bars = (d / self.market.bar_secs).round() as i64;
                Ok(Value::Tick { sym, off: off + bars })
            }
            (Value::List(items), v) => {
                let i = self.num(&v)?.floor();
                // A negative index counts from the end: `xs[-1]` is the last item.
                let i = if i < 0.0 { items.len() as f64 + i } else { i };
                match items.get(i as usize) {
                    Some(x) if i >= 0.0 => Ok(x.clone()),
                    _ => self.err(format!("list index out of range (the list has {} item(s))", items.len())),
                }
            }
            (b, i) => self.index_more(b, i),
        }
    }

    // ---- calls ---------------------------------------------------------

    fn call(&mut self, callee: &Expr, args: &[Expr], env: &mut Env) -> R<Value> {
        let mut vals = Vec::with_capacity(args.len());
        match callee {
            Expr::Ident(name) => {
                for a in args {
                    vals.push(self.eval(a, env)?);
                }
                self.call_function(name, vals)
            }
            Expr::Member(obj, method) => {
                let target = self.eval(obj, env)?;
                for a in args {
                    vals.push(self.eval(a, env)?);
                }
                if stdlib::mutates(&target, method) {
                    let (result, changed) = self.mutate(target, method, vals)?;
                    self.assign_place(env, obj, changed)?;
                    return Ok(result);
                }
                self.call_method(target, method, vals)
            }
            other => self.err(format!("`{}` is not callable", ast::show(other))),
        }
    }

    fn call_function(&mut self, name: &str, args: Vec<Value>) -> R<Value> {
        if let Some(ev) = self.events.get(name).copied() {
            if ev.params.len() != args.len() {
                return self.err(format!("`{name}` takes {} argument(s), got {}", ev.params.len(), args.len()));
            }
            if self.st.depth >= MAX_DEPTH {
                return self.err(format!("calls are nested more than {MAX_DEPTH} deep (runaway recursion?)"));
            }
            self.st.depth += 1;
            let saved_line = self.st.line;
            let mut env = Env { scopes: vec![ev.params.iter().cloned().zip(args).collect()] };
            let flow = self.exec_stmts(&ev.body, &mut env);
            self.st.depth -= 1;
            self.st.line = saved_line;
            return match flow? {
                Flow::Return(v) => Ok(v),
                _ => Ok(Value::Unit),
            };
        }
        match name {
            "printf" => {
                let mut shown = Vec::with_capacity(args.len());
                for a in args {
                    shown.push(match a {
                        Value::Tick { .. } | Value::Ind { .. } => Value::Num(self.num(&a)?),
                        other => other,
                    });
                }
                let text = self.format_printf(&shown);
                self.st.logs.push(format!("bar {}: {}", self.st.bar, text));
                Ok(Value::Unit)
            }
            "sleep" => Ok(Value::Unit),
            "news" => self.news_builtin(&args),
            "financials" => self.financials_builtin(&args),
            _ => self.builtin(name, args),
        }
    }

    fn format_printf(&self, args: &[Value]) -> String {
        let Some(Value::Str(fmt)) = args.first() else {
            return args.iter().map(Value::show).collect::<Vec<_>>().join(" ");
        };
        stdlib::format_values(fmt, &args[1..]).replace("\\n", "").trim_end().to_owned()
    }

    fn call_method(&mut self, target: Value, method: &str, mut args: Vec<Value>) -> R<Value> {
        if let Some(problem) = target.members().and_then(|k| k.problem(method, true)) {
            return self.err(problem);
        }
        let n = args.len();
        // Every call that places an order takes a reason as one more argument, a text.
        let takes = match (&target, method) {
            (Value::Account, "buy" | "sell" | "short" | "cover") => 2,
            (Value::Account, "buy_limit" | "sell_limit" | "buy_stop" | "sell_stop") => 3,
            (Value::Account, "buy_spread" | "sell_spread") => 4,
            _ => return self.method(target, method, args),
        };
        let why = args.pop_if(|a| matches!(a, Value::Str(_)) && n == takes + 1);
        self.st.reason = why.map(|w| w.show().trim().chars().take(MAX_REASON).collect::<String>()).filter(|w| !w.is_empty());
        let r = self.method(target, method, args);
        self.st.reason = None;
        r
    }

    fn method(&mut self, target: Value, method: &str, args: Vec<Value>) -> R<Value> {
        match (&target, method) {
            (Value::Account, "buy" | "sell") => {
                let [Value::Str(sym), qty] = &args[..] else {
                    return self.err(format!("`account.{method}` takes (symbol, shares), and a reason in quotes if you like"));
                };
                let qty = self.num(qty)?;
                self.fill(method == "buy", sym, qty)
            }
            (Value::Account, "short" | "cover") => {
                let [Value::Str(sym), qty] = &args[..] else {
                    return self.err(format!("`account.{method}` takes (symbol, shares), and a reason in quotes if you like"));
                };
                let qty = self.num(qty)?;
                if method == "short" {
                    self.short(sym, qty)
                } else {
                    self.cover(sym, qty)
                }
            }
            (Value::Account, "buy_limit" | "sell_limit" | "buy_stop" | "sell_stop") => {
                let [Value::Str(sym), qty, level] = &args[..] else {
                    return self.err(format!("`account.{method}` takes (symbol, shares, price), and a reason in quotes if you like"));
                };
                let (qty, level) = (self.num(qty)?, self.num(level)?);
                self.resting(method.starts_with("buy"), sym, qty, level, method.ends_with("stop"))
            }
            (Value::Account, "call_option" | "put_option") => {
                let [Value::Str(sym), strike, days] = &args[..] else {
                    return self.err(format!("`account.{method}` takes (symbol, strike, time to expiry), e.g. account.{method}(\"SPY\", 500, 30 days)"));
                };
                let strike = self.num(strike)?;
                let days = match days {
                    Value::Dur(d) => d / 86_400.0,
                    other => self.num(other)?,
                };
                self.pick_option(sym, method == "call_option", strike, days)
            }
            (Value::Account, "buy_spread" | "sell_spread") => {
                let [Value::Str(a), Value::Str(b), qty, price] = &args[..] else {
                    return self.err(format!("`account.{method}` takes (first contract, second contract, contracts, net price), and a reason in quotes if you like"));
                };
                let (qty, price) = (self.num(qty)?, self.num(price)?);
                self.spread(method == "buy_spread", a, b, qty, price)
            }
            (Value::Account, "cancel") => {
                let [order] = &args[..] else {
                    return self.err("`account.cancel` takes (order)");
                };
                let o = self.order_ref(order)?;
                self.cancel(&o.id)
            }
            (Value::Account, "cancel_all") => {
                if !args.is_empty() {
                    return self.err("`account.cancel_all` takes no arguments");
                }
                let mut n = 0.0;
                for id in self.st.working.clone() {
                    if let Value::Bool(true) = self.cancel(&id)? {
                        n += 1.0;
                    }
                }
                Ok(Value::Num(n))
            }
            (Value::Account, "open_orders") => {
                let mut ids = self.st.working.clone();
                ids.sort();
                Ok(Value::List(ids.into_iter().map(Value::Order).collect()))
            }
            (Value::Account, "position") => {
                let [Value::Str(sym)] = &args[..] else {
                    return self.err("`account.position` takes (symbol)");
                };
                let shares = self.st.holdings.get(sym).map_or(0.0, |h| h.shares);
                Ok(Value::Pos { sym: sym.clone(), shares })
            }
            (Value::Account, "cash" | "equity" | "buying_power") => {
                if !args.is_empty() {
                    return self.err(format!("`account.{method}` takes no arguments"));
                }
                let a = self.account_now()?;
                Ok(Value::Num(match method {
                    "cash" => a.cash,
                    "equity" => a.equity,
                    _ => a.buying_power,
                }))
            }
            (Value::Account, "bid" | "ask" | "last") => {
                let [Value::Str(sym)] = &args[..] else {
                    return self.err(format!("`account.{method}` takes (symbol)"));
                };
                let q = self.quote_of(sym)?;
                Ok(Value::Num(match method {
                    "bid" => q.bid,
                    "ask" => q.ask,
                    _ => q.last,
                }))
            }
            (Value::Order(_), m @ ("status" | "filled" | "price" | "remaining" | "is_open" | "is_filled" | "cancel")) => {
                if !args.is_empty() {
                    return self.err(format!("`order.{m}` takes no arguments"));
                }
                let o = self.order_ref(&target)?;
                Ok(match m {
                    "status" => Value::Str(o.state.as_str().to_owned()),
                    "filled" => Value::Num(o.filled_qty),
                    "price" => Value::Num(o.avg_price),
                    "remaining" => Value::Num(if o.state.is_done() { 0.0 } else { (o.qty - o.filled_qty).max(0.0) }),
                    "is_open" => Value::Bool(!o.state.is_done()),
                    "is_filled" => Value::Bool(o.state == bk::OrderState::Filled),
                    _ => self.cancel(&o.id)?,
                })
            }
            (Value::Pos { sym, shares }, "value") => {
                if sym.is_empty() || *shares == 0.0 {
                    return Ok(Value::Num(0.0));
                }
                if options::is_option(sym) {
                    let (sym, shares) = (sym.clone(), *shares);
                    let mark = self.price_of(&sym)?;
                    return Ok(Value::Num(shares * mark * self.st.opts.contract_size));
                }
                Ok(Value::Num(shares * self.close_at(sym, 0)?))
            }
            (Value::Str(s), m @ ("is_option" | "is_call" | "is_put" | "underlying" | "strike" | "expiry" | "days_left")) => {
                if !args.is_empty() {
                    return self.err(format!("`.{m}()` takes no arguments"));
                }
                let contract = options::OptionSymbol::parse(s);
                Ok(match (m, contract) {
                    ("is_option", c) => Value::Bool(c.is_some()),
                    ("is_call", c) => Value::Bool(c.is_some_and(|c| c.right == options::Right::Call)),
                    ("is_put", c) => Value::Bool(c.is_some_and(|c| c.right == options::Right::Put)),
                    ("underlying", None) => Value::Str(s.clone()),
                    (_, None) => return self.err(format!("`{s}` is not an option contract, so it has no `{m}`")),
                    ("underlying", Some(c)) => Value::Str(c.root),
                    ("strike", Some(c)) => Value::Num(c.strike),
                    ("expiry", Some(c)) => Value::Str(c.expiry),
                    (_, Some(c)) => Value::Num((self.st.opts.expires_at(&c) - self.st.now).max(0.0)),
                })
            }
            (Value::Tick { .. }, "history") => self.err("not simulated: `history()` (its exact semantics are defined by the C++ runtime)"),
            _ => self.method_more(target, method, args),
        }
    }

    // ---- orders ----------------------------------------------------------

    fn broker_fail(&self, e: bk::BrokerError) -> Fail {
        Fail::Err(SimError {
            line: Some(self.st.line).filter(|l| *l > 0),
            bar: Some(self.st.bar),
            message: format!("broker: {e}"),
        })
    }

    fn with_broker<T>(&mut self, f: impl FnOnce(&mut dyn Broker) -> bk::Result<T>) -> R<T> {
        let Some(b) = self.st.broker.as_mut() else {
            return self.err("no broker is attached to this run");
        };
        let r = f(b.as_mut());
        r.map_err(|e| self.broker_fail(e))
    }

    fn account_now(&mut self) -> R<bk::Account> {
        let a = self.with_broker(|b| b.account())?;
        self.st.account = Some(a.clone());
        Ok(a)
    }

    fn equity(&mut self) -> R<f64> {
        Ok(self.account_now()?.equity)
    }

    /// `path` is the bar as the broker sees it: one set of candles, or several finer ones in time order.
    fn begin_bar(&mut self, path: &[BTreeMap<String, bk::Candle>], now: f64) -> R<()> {
        self.st.now = now;
        if let Some(b) = self.st.broker.as_mut() {
            b.on_clock(now);
        }
        self.settle_expired();
        if let Some(b) = self.st.broker.as_mut() {
            for candles in path {
                b.on_bar(candles);
            }
        }
        self.sync_orders()?;
        self.refresh_marks();
        Ok(())
    }

    /// Options that expired since the last bar are settled in cash at their intrinsic
    /// value, against the underlying's last close (what the simulated account does).
    fn settle_expired(&mut self) {
        let now = self.st.now;
        let expired: Vec<(String, options::OptionSymbol, f64)> = self
            .st
            .holdings
            .iter()
            .filter(|(_, h)| h.shares != 0.0)
            .filter_map(|(s, h)| options::OptionSymbol::parse(s).filter(|o| self.st.opts.expires_at(o) <= now).map(|o| (s.clone(), o, h.shares)))
            .collect();
        if expired.is_empty() {
            return;
        }
        let real = self.st.broker.as_ref().is_some_and(|b| b.environment() != bk::Environment::Simulated);
        let saved = (std::mem::take(&mut self.st.cur_process), std::mem::take(&mut self.st.cur_state));
        self.st.cur_process = "expiry".into();
        self.st.cur_state = "settled".into();
        for (sym, o, held) in expired {
            let prev = self.st.bar.saturating_sub(1);
            let spot = self.market.series.get(&o.root).and_then(|s| s.get(prev)).map(|b| b.close);
            let value = spot.map_or(0.0, |s| o.intrinsic(s));
            self.apply_fill(bk::Fill {
                order_id: "expiry".into(),
                symbol: sym.clone(),
                side: if held > 0.0 { bk::Side::Sell } else { bk::Side::Buy },
                qty: held.abs(),
                price: value,
                fee: 0.0,
                slippage: 0.0,
            });
            let how = if value > 0.0 { "in the money" } else { "worthless" };
            self.st.notes.push(format!("`{sym}` expired {how}: {} contract(s) settled in cash at {value:.2} per share", held.abs()));
            if real {
                self.st.notes.push(format!(
                    "`{sym}`: a real brokerage usually exercises or assigns an in-the-money option into shares instead of paying cash; close options before they expire"
                ));
            }
        }
        (self.st.cur_process, self.st.cur_state) = saved;
    }

    /// Updates the price of every option held (they have no bars of their own).
    fn refresh_marks(&mut self) {
        let syms: Vec<String> = self.st.holdings.iter().filter(|(s, h)| h.shares != 0.0 && options::is_option(s)).map(|(s, _)| s.clone()).collect();
        for sym in syms {
            let q = match self.st.broker.as_mut() {
                Some(b) => b.quote(&sym),
                None => return,
            };
            if let (Ok(q), Some(h)) = (q, self.st.holdings.get_mut(&sym)) {
                let mark = mark_of(&q);
                if mark > 0.0 {
                    h.mark = mark;
                }
            }
        }
    }

    /// The current price of `sym`: the bar's close for a symbol with data, the broker's quote for an option.
    fn price_of(&mut self, sym: &str) -> R<f64> {
        if options::is_option(sym) {
            let q = self.quote_of(sym)?;
            let mark = mark_of(&q);
            if mark > 0.0 {
                return Ok(mark);
            }
            return self.err(format!("the broker has no price for `{sym}`"));
        }
        self.close_at(sym, 0)
    }

    /// `account.call_option` / `account.put_option`: the listed contract nearest the request.
    fn pick_option(&mut self, sym: &str, call: bool, strike: f64, days: f64) -> R<Value> {
        if options::is_option(sym) {
            return self.err(format!("`{sym}` is already an option contract; pass the underlying's symbol"));
        }
        if !self.market.series.contains_key(sym) {
            return self.err(format!("no price data for symbol `{sym}` (options need their underlying's prices)"));
        }
        if !(strike.is_finite() && strike > 0.0) {
            return self.err(format!("invalid strike {strike}"));
        }
        if !(days.is_finite() && days >= 0.0) {
            return self.err(format!("invalid time to expiry ({days} days)"));
        }
        let target = (self.st.now + days).floor() as i64;
        let right = if call { options::Right::Call } else { options::Right::Put };
        let listed = self.with_broker(|b| b.option_expirations(sym))?;
        let contract = self.with_broker(|b| options::choose(sym, right, strike, target, &listed, &mut |e| b.option_strikes(sym, e)))?;
        Ok(Value::Str(contract.occ()))
    }

    /// `account.buy_spread(a, b, n, max_debit)`: buy `a` and sell `b` together for at most
    /// `max_debit` per share; `account.sell_spread(a, b, n, min_credit)`: sell `a` and buy `b`
    /// for at least `min_credit`. Both legs fill together or not at all.
    fn spread(&mut self, buy: bool, a: &str, b: &str, qty: f64, price: f64) -> R<Value> {
        let (Some(oa), Some(ob)) = (options::OptionSymbol::parse(a), options::OptionSymbol::parse(b)) else {
            let bad = if options::is_option(a) { b } else { a };
            return self.err(format!("`{bad}` is not an option contract (get one with account.call_option or account.put_option)"));
        };
        if oa.root != ob.root {
            return self.err(format!("both legs of a spread must be options on the same underlying (`{}` and `{}`)", oa.root, ob.root));
        }
        if a == b {
            return self.err("the two legs of a spread must be different contracts");
        }
        if !self.market.series.contains_key(&oa.root) {
            return self.err(format!("no price data for `{}`, the underlying of the spread", oa.root));
        }
        if !(qty.is_finite() && qty >= 1.0) {
            return self.err(format!("a spread needs at least 1 contract, not {qty}"));
        }
        if !(price.is_finite() && price >= 0.0) {
            return self.err(format!("invalid net price {price} (per share, 0 or more)"));
        }
        let qty = qty.floor();
        let (first, second) = if buy { (bk::Side::Buy, bk::Side::Sell) } else { (bk::Side::Sell, bk::Side::Buy) };
        self.st.ordered = true;
        self.st.seq += 1;
        let req = bk::MultiLegRequest {
            underlying: oa.root.clone(),
            legs: vec![bk::Leg::new(a, first, qty), bk::Leg::new(b, second, qty)],
            price: if buy { bk::NetPrice::Debit { price } } else { bk::NetPrice::Credit { price } },
            tif: bk::Tif::Gtc,
            client_id: format!("{}-{}", self.st.prefix, self.st.seq),
        };
        let what = format!("{} spread {qty} × {a} / {b} at {price} {}", if buy { "BUY" } else { "SELL" }, if buy { "debit" } else { "credit" });
        let r = match self.st.broker.as_mut() {
            Some(br) => br.place_multileg(&req),
            None => return self.err("no broker is attached to this run"),
        };
        match r {
            Ok(o) => {
                self.absorb(&o);
                self.st.placed.push(format!("{what} → {} [{}]", o.state.as_str(), o.id));
                Ok(Value::Order(o.id))
            }
            Err(e) if matches!(e.kind, bk::ErrorKind::Rejected | bk::ErrorKind::Blocked | bk::ErrorKind::Unsupported) => {
                self.st.notes.push(format!("order refused: {what}: {}", e.message));
                let o = bk::Order {
                    id: format!("rejected-{}", self.st.seq),
                    client_id: req.client_id,
                    symbol: oa.root,
                    side: first,
                    qty,
                    kind: bk::Kind::Limit { limit: price },
                    tif: req.tif,
                    state: bk::OrderState::Rejected,
                    filled_qty: 0.0,
                    avg_price: 0.0,
                    fees: 0.0,
                    slippage: 0.0,
                    message: e.message,
                    legs: req.legs,
                };
                self.remember(&o);
                self.st.placed.push(format!("{what} was refused: {}", o.message));
                Ok(Value::Order(o.id))
            }
            Err(e) => Err(self.broker_fail(e)),
        }
    }

    /// Looks at every working order again and books new fills.
    fn sync_orders(&mut self) -> R<()> {
        for id in self.st.working.clone() {
            let r = match self.st.broker.as_mut() {
                Some(b) => b.order(&id),
                None => return Ok(()),
            };
            match r {
                Ok(o) => self.absorb(&o),
                Err(e) if e.kind == bk::ErrorKind::Rejected => {
                    self.st.notes.push(format!("order {id} is unknown to the broker ({e}); no longer tracked"));
                    self.st.working.retain(|w| w != &id);
                }
                Err(e) => return Err(self.broker_fail(e)),
            }
        }
        Ok(())
    }

    fn absorb(&mut self, o: &bk::Order) {
        // Replies to cancels and look-ups often leave out what we already know about the order.
        let merged;
        let o = match self.st.orders.get(&o.id) {
            Some(prev) => {
                merged = bk::Order {
                    kind: prev.kind,
                    tif: prev.tif,
                    qty: if o.qty > 0.0 { o.qty } else { prev.qty },
                    symbol: if o.symbol.is_empty() { prev.symbol.clone() } else { o.symbol.clone() },
                    client_id: if o.client_id.is_empty() { prev.client_id.clone() } else { o.client_id.clone() },
                    ..o.clone()
                };
                &merged
            }
            None => o,
        };
        let origin = self.st.placed_by.get(&o.id).cloned();
        if let Some(f) = self.st.tracker.update(o) {
            // The trade belongs to the process that placed the order, whichever ran last.
            let now = origin.as_ref().map(|by| {
                let set = |slot: &mut String, v: &str| std::mem::replace(slot, v.to_owned());
                (set(&mut self.st.cur_process, &by.process), set(&mut self.st.cur_state, &by.state), std::mem::replace(&mut self.st.reason, by.reason.clone()))
            });
            if o.legs.is_empty() {
                self.apply_fill(f);
            } else {
                self.apply_leg_fills(&o.legs.clone(), f);
            }
            if let Some(now) = now {
                (self.st.cur_process, self.st.cur_state, self.st.reason) = now;
            }
        }
        if o.state.is_done() {
            self.st.tracker.forget_finished(o);
            self.st.working.retain(|w| w != &o.id);
            self.st.placed_by.remove(&o.id);
            if !o.message.is_empty() {
                if let (Some(by), Some(bk::FillRule::NextOpen)) = (&origin, self.st.fill) {
                    self.st.cut_short.0 += 1;
                    if self.st.cut_short.0 == 1 {
                        self.st.cut_short.1 = format!("the {} of {} {} placed on bar {}: {}", o.side.as_str(), o.qty, o.symbol, by.bar, o.message);
                    }
                }
                self.st.notes.push(format!("order {} ({} {} {}): {}", o.id, o.side.as_str(), o.qty, o.symbol, o.message));
            }
        } else if !self.st.working.contains(&o.id) {
            self.st.working.push(o.id.clone());
            self.st.placed_by.insert(o.id.clone(), Origin { bar: self.st.bar, process: self.st.cur_process.clone(), state: self.st.cur_state.clone(), reason: self.st.reason.clone() });
        }
        self.remember(o);
    }

    fn remember(&mut self, o: &bk::Order) {
        if self.st.orders.len() > 5000 {
            self.st.orders.retain(|_, x| !x.state.is_done());
            let orders = &self.st.orders;
            self.st.recent.retain(|id| orders.contains_key(id));
        }
        if self.st.orders.insert(o.id.clone(), o.clone()).is_none() {
            self.st.recent.push_back(o.id.clone());
            if self.st.recent.len() > 200 {
                self.st.recent.pop_front();
            }
        }
    }

    /// A spread's fill, booked leg by leg. Leg quantities are in proportion to the
    /// largest leg, which is what the order's quantity counts.
    fn apply_leg_fills(&mut self, legs: &[bk::Leg], f: bk::Fill) {
        let largest = legs.iter().map(|l| l.qty).fold(0.0, f64::max);
        if largest <= 0.0 {
            return;
        }
        let mut parts = Vec::with_capacity(legs.len());
        for l in legs {
            let price = if l.price > 0.0 {
                l.price
            } else {
                // The brokerage reported only the net price: value the leg at its quote.
                self.st.broker.as_mut().and_then(|b| b.quote(&l.symbol).ok()).map_or(0.0, |q| mark_of(&q))
            };
            parts.push((l.symbol.clone(), l.side, l.qty / largest * f.qty, price));
        }
        let notional: f64 = parts.iter().map(|p| p.2 * p.3).sum();
        let n = parts.len() as f64;
        for (symbol, side, qty, price) in parts {
            let fee = if notional > 0.0 { f.fee * qty * price / notional } else { f.fee / n };
            self.apply_fill(bk::Fill { order_id: f.order_id.clone(), symbol, side, qty, price, fee, slippage: f.slippage / n });
        }
    }

    /// Books a fill: buys and sells that add to a position average its cost; those that
    /// reduce it realise a profit or loss (×100 per option contract). Options can be short.
    fn apply_fill(&mut self, f: bk::Fill) {
        let bar = self.st.bar;
        let chart_sym = options::OptionSymbol::parse(&f.symbol).map_or(f.symbol.clone(), |o| o.root);
        let label = self.market.series.get(&chart_sym).and_then(|s| s.get(bar)).map(|b| b.label.clone()).unwrap_or_default();
        let mult = self.st.opts.multiplier(&f.symbol);
        let h = self.st.holdings.entry(f.symbol.clone()).or_insert(Holding { shares: 0.0, avg_cost: 0.0, mark: f.price });
        h.mark = f.price;
        let mut pnl = None;
        let buy = f.side == bk::Side::Buy;
        let dir = if buy { 1.0 } else { -1.0 };
        let closing = if h.shares * dir < 0.0 { f.qty.min(h.shares.abs()) } else { 0.0 };
        if closing > 0.0 {
            let held_dir = h.shares.signum();
            let p = (f.price - h.avg_cost) * closing * held_dir * mult - f.fee * closing / f.qty;
            pnl = Some(p);
            self.st.realized += p;
            self.st.closes += 1;
            if p > 0.0 {
                self.st.wins += 1;
            }
            h.shares += dir * closing;
            if h.shares.abs() < 1e-12 {
                h.shares = 0.0;
                h.avg_cost = 0.0;
            }
        }
        let opening = f.qty - closing;
        if opening > 1e-12 {
            let held = h.shares.abs();
            h.avg_cost = (h.avg_cost * held + f.price * opening) / (held + opening);
            h.shares += dir * opening;
        }
        self.st.trades.push(Trade {
            bar,
            label,
            symbol: f.symbol,
            side: if buy { "buy" } else { "sell" },
            shares: f.qty,
            price: f.price,
            process: self.st.cur_process.clone(),
            state: self.st.cur_state.clone(),
            pnl,
            fee: f.fee,
            slippage: f.slippage,
            reason: self.st.reason.clone(),
        });
        self.st.fees_paid += f.fee;
        self.st.slippage_paid += f.slippage;
    }

    /// Sends an order. A refusal by the broker or by a safety limit is not an
    /// error of the strategy: it becomes a rejected order the strategy can
    /// inspect, plus a note. Outages and bad credentials stop the run.
    fn place(&mut self, sym: &str, side: bk::Side, qty: f64, kind: bk::Kind) -> R<bk::Order> {
        self.send(sym, side, qty, kind, false)
    }

    fn send(&mut self, sym: &str, side: bk::Side, qty: f64, kind: bk::Kind, short: bool) -> R<bk::Order> {
        self.st.ordered = true;
        self.st.seq += 1;
        let req = bk::OrderRequest {
            symbol: sym.to_owned(),
            side,
            qty,
            kind,
            tif: if kind == bk::Kind::Market { bk::Tif::Day } else { bk::Tif::Gtc },
            client_id: format!("{}-{}", self.st.prefix, self.st.seq),
        };
        let r = match self.st.broker.as_mut() {
            Some(b) if short => b.place_short(&req),
            Some(b) => b.place_order(&req),
            None => return self.err("no broker is attached to this run"),
        };
        match r {
            Ok(o) => {
                self.absorb(&o);
                self.st.placed.push(format!("{} {qty} {sym} ({}) → {} [{}]", side.as_str().to_uppercase(), kind.describe(), o.state.as_str(), o.id));
                Ok(o)
            }
            Err(e) if matches!(e.kind, bk::ErrorKind::Rejected | bk::ErrorKind::Blocked) || (short && e.kind == bk::ErrorKind::Unsupported) => {
                if e.kind != bk::ErrorKind::Blocked {
                    self.st.notes.push(format!("order refused: {} {qty} {sym} ({}): {}", side.as_str(), kind.describe(), e.message));
                }
                let o = bk::Order {
                    id: format!("rejected-{}", self.st.seq),
                    client_id: req.client_id,
                    symbol: sym.to_owned(),
                    side,
                    qty,
                    kind,
                    tif: req.tif,
                    state: bk::OrderState::Rejected,
                    filled_qty: 0.0,
                    avg_price: 0.0,
                    fees: 0.0,
                    slippage: 0.0,
                    message: e.message,
                    legs: Vec::new(),
                };
                self.remember(&o);
                self.st.placed.push(format!("{} {qty} {sym} ({}) was refused: {}", side.as_str().to_uppercase(), kind.describe(), o.message));
                Ok(o)
            }
            Err(e) => Err(self.broker_fail(e)),
        }
    }

    fn order_ref(&self, v: &Value) -> R<bk::Order> {
        match v {
            Value::Order(id) => match self.st.orders.get(id) {
                Some(o) => Ok(o.clone()),
                None => self.err(format!("unknown order `{id}`")),
            },
            other => self.err(format!("expected an order, got {}", other.kind())),
        }
    }

    /// Where the orders that wait for the next bar's open would leave the account if they filled at the
    /// latest price: the shares of each symbol they change, and what they add to the buying power.
    /// Nothing waits when market orders fill at once, and a brokerage does this sum itself.
    fn after_waiting(&mut self) -> R<(HashMap<String, f64>, f64)> {
        let (mut shares, mut power) = (HashMap::new(), 0.0);
        if self.st.fill != Some(bk::FillRule::NextOpen) {
            return Ok((shares, power));
        }
        let waiting: Vec<(String, bk::Side, f64)> =
            self.st.working.iter().filter_map(|id| self.st.orders.get(id)).filter(|o| o.kind == bk::Kind::Market && o.legs.is_empty()).map(|o| (o.symbol.clone(), o.side, o.qty - o.filled_qty)).collect();
        for (sym, side, qty) in waiting {
            let unit = self.price_of(&sym)? * self.st.opts.multiplier(&sym);
            let held = *shares.entry(sym.clone()).or_insert_with(|| self.st.holdings.get(&sym).map_or(0.0, |h| h.shares));
            let fee = self.st.fee;
            power += match side {
                // Buying back a short frees twice what it costs; other buys use up cash.
                bk::Side::Buy => {
                    let back = qty.min((-held).max(0.0));
                    back * unit - (qty - back) * unit * (1.0 + fee)
                }
                bk::Side::Sell => {
                    let closing = qty.min(held.max(0.0));
                    closing * unit * (1.0 - fee) - (qty - closing) * unit
                }
            };
            shares.insert(sym, held + if side == bk::Side::Buy { qty } else { -qty });
        }
        Ok((shares, power))
    }

    /// The position in `sym` once the orders placed so far have filled: what is held now when they
    /// fill at once, and with orders that wait for the next open, what those will make of it.
    fn position_to_be(&mut self, sym: &str) -> R<f64> {
        let held = self.st.holdings.get(sym).map_or(0.0, |h| h.shares);
        Ok(self.after_waiting()?.0.get(sym).copied().unwrap_or(held))
    }

    /// Sizes a buy or sell the way the strategy intends (cash, risk cap, holdings).
    fn size(&mut self, buy: bool, sym: &str, shares: f64, price: f64) -> R<f64> {
        let (waiting, power) = self.after_waiting()?;
        let held = waiting.get(sym).copied().unwrap_or_else(|| self.st.holdings.get(sym).map_or(0.0, |h| h.shares));
        let mult = self.st.opts.multiplier(sym);
        let option = mult > 1.0;
        if !buy {
            // Selling options short is done only as the covered side of a spread.
            let q = shares.min(held.max(0.0));
            return Ok(if option { q.floor() } else { q });
        }
        if option && shares.fract() != 0.0 {
            self.st.notes.push(format!("options trade in whole contracts: the buy of {shares} {sym} was rounded down to {}", shares.floor()));
        }
        let shares = if option { shares.floor() } else { shares };
        // Buying back shares sold short needs no buying power and no room under the cap.
        let cover = if option { 0.0 } else { shares.min((-held).max(0.0)) };
        let cash = (self.account_now()?.buying_power + power).max(0.0);
        let unit = price * mult * (1.0 + self.st.fee);
        let mut q = cover + (shares - cover).min(cash / unit);
        if q < shares - 1e-9 && !self.st.warned_cash {
            self.st.warned_cash = true;
            self.st.warnings.push(format!("not enough cash: the buy of {shares:.4} {sym} on bar {} was reduced to {q:.4}", self.st.bar));
        }
        // Buying back a short option only reduces risk, so the position cap does not apply to it.
        let closes_short = option && held < 0.0 && q <= -held + 1e-9;
        if let (Some(cap), false) = (self.st.risk.max_position_value, closes_short) {
            let room = ((cap - held * price * mult) / (price * mult)).max(0.0).max(cover);
            let room = if option { room.floor() } else { room };
            if q > room + 1e-12 {
                self.st.notes.push(format!("risk limit: the buy of {q:.4} {sym} was reduced to {room:.4} (max position value {cap})"));
                q = room;
            }
        }
        if option {
            q = q.floor();
        }
        Ok(q.max(0.0))
    }

    fn check_order_args(&mut self, sym: &str, shares: f64) -> R<f64> {
        if !shares.is_finite() || shares < 0.0 {
            return self.err(format!("invalid order size {shares}"));
        }
        self.st.ordered = true;
        if options::is_option(sym) {
            return self.price_of(sym);
        }
        let Some(bars) = self.market.series.get(sym) else {
            return self.err(format!("no price data for symbol `{sym}`"));
        };
        Ok(bars[self.st.bar].close)
    }

    /// Market order: buys are reduced to what cash and the risk cap allow, sells to what is held.
    /// The answer is the position after the order. With [`bk::FillRule::NextOpen`] the order still
    /// waits then, and the answer counts it as filled, so that `held = p.shares` right after a buy
    /// means the same under both rules; `account.position` gives what is held at that moment.
    fn fill(&mut self, buy: bool, sym: &str, shares: f64) -> R<Value> {
        let price = self.check_order_args(sym, shares)?;
        let q = self.size(buy, sym, shares, price)?;
        if q > 1e-12 {
            self.place(sym, if buy { bk::Side::Buy } else { bk::Side::Sell }, q, bk::Kind::Market)?;
        }
        let total = self.position_to_be(sym)?;
        Ok(Value::Pos { sym: sym.to_owned(), shares: total })
    }

    /// `account.short`: sells shares that are not held. A long position is left alone
    /// (the broker refuses), so closing it stays an explicit `sell`.
    fn short(&mut self, sym: &str, shares: f64) -> R<Value> {
        if options::is_option(sym) {
            return self.err("`account.short` is for shares; for options use puts or spreads");
        }
        let price = self.check_order_args(sym, shares)?;
        let held = self.position_to_be(sym)?;
        let mut q = shares;
        if let Some(cap) = self.st.risk.max_position_value {
            let room = ((cap + held.min(0.0) * price) / price).max(0.0);
            if q > room + 1e-12 {
                self.st.notes.push(format!("risk limit: the short of {q:.4} {sym} was reduced to {room:.4} (max position value {cap})"));
                q = room;
            }
        }
        if q > 1e-12 {
            self.send(sym, bk::Side::Sell, q, bk::Kind::Market, true)?;
        }
        let total = self.position_to_be(sym)?;
        Ok(Value::Pos { sym: sym.to_owned(), shares: total })
    }

    /// `account.cover`: buys back up to `shares` of a short position (never more).
    fn cover(&mut self, sym: &str, shares: f64) -> R<Value> {
        self.check_order_args(sym, shares)?;
        let held = self.position_to_be(sym)?;
        self.fill(true, sym, shares.min((-held).max(0.0)))
    }

    /// Limit or stop order (rests at the broker until it triggers or is cancelled).
    fn resting(&mut self, buy: bool, sym: &str, shares: f64, level: f64, stop: bool) -> R<Value> {
        let price = self.check_order_args(sym, shares)?;
        if !(level.is_finite() && level > 0.0) {
            return self.err(format!("invalid order price {level}"));
        }
        let q = self.size(buy, sym, shares, level.max(price))?;
        if q <= 1e-12 {
            return Ok(Value::Order(self.reject_locally(sym, buy, shares, "nothing to trade after cash, risk and holding limits")));
        }
        let kind = if stop { bk::Kind::Stop { stop: level } } else { bk::Kind::Limit { limit: level } };
        let o = self.place(sym, if buy { bk::Side::Buy } else { bk::Side::Sell }, q, kind)?;
        Ok(Value::Order(o.id))
    }

    fn reject_locally(&mut self, sym: &str, buy: bool, qty: f64, why: &str) -> String {
        self.st.seq += 1;
        let id = format!("rejected-{}", self.st.seq);
        let o = bk::Order {
                id: id.clone(),
                client_id: String::new(),
                symbol: sym.to_owned(),
                side: if buy { bk::Side::Buy } else { bk::Side::Sell },
                qty,
                kind: bk::Kind::Market,
                tif: bk::Tif::Day,
                state: bk::OrderState::Rejected,
                filled_qty: 0.0,
                avg_price: 0.0,
                fees: 0.0,
                slippage: 0.0,
                message: why.to_owned(),
                legs: Vec::new(),
        };
        self.remember(&o);
        id
    }

    fn cancel(&mut self, id: &str) -> R<Value> {
        if id.starts_with("rejected-") {
            return Ok(Value::Bool(false));
        }
        let r = match self.st.broker.as_mut() {
            Some(b) => b.cancel_order(id),
            None => return self.err("no broker is attached to this run"),
        };
        match r {
            Ok(o) => {
                let done = o.state == bk::OrderState::Canceled;
                self.absorb(&o);
                Ok(Value::Bool(done))
            }
            Err(e) if e.kind == bk::ErrorKind::Rejected => {
                self.st.notes.push(format!("could not cancel order {id}: {}", e.message));
                Ok(Value::Bool(false))
            }
            Err(e) => Err(self.broker_fail(e)),
        }
    }

    fn quote_of(&mut self, sym: &str) -> R<bk::Quote> {
        let data = options::OptionSymbol::parse(sym).map_or(sym.to_owned(), |o| o.root);
        if !self.market.series.contains_key(&data) {
            return self.err(format!("no price data for symbol `{data}`"));
        }
        self.with_broker(|b| b.quote(sym))
    }

    // ---- statements ----------------------------------------------------

    fn exec_block(&mut self, stmts: &[Stmt], env: &mut Env) -> R<Flow> {
        env.scopes.push(HashMap::new());
        let flow = self.exec_stmts(stmts, env);
        env.scopes.pop();
        flow
    }

    fn exec_stmts(&mut self, stmts: &[Stmt], env: &mut Env) -> R<Flow> {
        for s in stmts {
            self.st.line = s.line;
            match &s.kind {
                StmtKind::Decl { name, ty, init, is_static } => {
                    if *is_static && env.scopes.first().map_or(false, |sc| sc.contains_key(name)) {
                        continue;
                    }
                    let v = match init {
                        Some(e) => self.eval(e, env)?,
                        None => self.default_for(ty.as_deref()),
                    };
                    let scope = if *is_static { env.scopes.first_mut() } else { env.scopes.last_mut() };
                    scope.expect("env always has a scope").insert(name.clone(), v);
                }
                StmtKind::Expr(e) => {
                    self.eval(e, env)?;
                }
                StmtKind::If(c, then, other) => {
                    let cv = self.eval(c, env)?;
                    let branch = if self.truthy(&cv)? { then } else { other };
                    match self.exec_block(branch, env)? {
                        Flow::Normal => {}
                        other => return Ok(other),
                    }
                }
                StmtKind::While(c, body) => {
                    for n in 0.. {
                        if n >= MAX_LOOP {
                            return self.err(format!("`while` ran for more than {MAX_LOOP} iterations"));
                        }
                        self.st.line = s.line;
                        let cv = self.eval(c, env)?;
                        if !self.truthy(&cv)? {
                            break;
                        }
                        match self.exec_block(body, env)? {
                            Flow::Return(v) => return Ok(Flow::Return(v)),
                            Flow::Break => break,
                            Flow::Normal | Flow::Continue => {}
                        }
                    }
                }
                StmtKind::Loop(body) => {
                    for n in 0.. {
                        if n >= MAX_LOOP {
                            return self.err(format!("`loop` ran for more than {MAX_LOOP} iterations (is a `break` missing?)"));
                        }
                        match self.exec_block(body, env)? {
                            Flow::Return(v) => return Ok(Flow::Return(v)),
                            Flow::Break => break,
                            Flow::Normal | Flow::Continue => {}
                        }
                    }
                }
                StmtKind::For(var, iter, body) => {
                    let items = match iter {
                        Expr::Range(..) => self.range_items(iter, env)?,
                        other => match self.eval(other, env)? {
                            Value::List(items) => items,
                            v => return self.err(format!("cannot iterate over {}", v.kind())),
                        },
                    };
                    for item in items {
                        env.scopes.push(HashMap::from([(var.clone(), item)]));
                        let flow = self.exec_stmts(body, env);
                        env.scopes.pop();
                        match flow? {
                            Flow::Return(v) => return Ok(Flow::Return(v)),
                            Flow::Break => break,
                            Flow::Normal | Flow::Continue => {}
                        }
                    }
                }
                StmtKind::Return(e) => {
                    let v = match e {
                        Some(e) => self.eval(e, env)?,
                        None => Value::Unit,
                    };
                    return Ok(Flow::Return(v));
                }
                StmtKind::Break => return Ok(Flow::Break),
                StmtKind::Continue => return Ok(Flow::Continue),
                StmtKind::Listen => {}
                StmtKind::Unsupported(what) => return self.err(format!("not simulated: {what}")),
            }
        }
        Ok(Flow::Normal)
    }

    // ---- setup ---------------------------------------------------------

    fn from_json(&mut self, v: &serde_json::Value, env: &mut Env) -> R<Value> {
        use serde_json::Value as J;
        Ok(match v {
            J::Number(n) => Value::Num(n.as_f64().unwrap_or(0.0)),
            J::Bool(b) => Value::Bool(*b),
            J::Array(items) => {
                let mut out = vec![];
                for i in items {
                    out.push(self.from_json(i, env)?);
                }
                Value::List(out)
            }
            J::String(s) => {
                // "5 min" is an expression; a bare word such as AAPL is just a symbol.
                let parsed = SmlParser::parse(Rule::expr, s).ok().and_then(|mut p| p.next()).filter(|p| p.as_str().trim() == s.trim());
                match parsed {
                    Some(pair) => match self.eval(&ast::expr(pair), env) {
                        Ok(v) => v,
                        Err(_) => Value::Str(s.trim().to_owned()),
                    },
                    None => Value::Str(s.clone()),
                }
            }
            other => return self.err(format!("unsupported parameter value {other}")),
        })
    }

    fn init_machine(&mut self, overrides: &BTreeMap<String, serde_json::Value>) -> R<()> {
        let machine = self.machine;
        let mut env = Env { scopes: vec![HashMap::new()] };
        let symbols: Vec<Value> = self.market.symbols().into_iter().map(Value::Str).collect();
        for key in overrides.keys() {
            if !machine.params.iter().any(|p| &p.name == key) {
                self.st.warnings.push(format!("`{key}` is not a parameter of machine {} and was ignored", machine.name));
            }
        }
        for p in &machine.params {
            self.st.line = p.line;
            let v = if let Some(o) = overrides.get(&p.name) {
                self.from_json(o, &mut env)?
            } else {
                match (&p.default, p.ty.as_str()) {
                    (Some(Expr::List(items)), t) if items.is_empty() && t.starts_with("Vec") => Value::List(symbols.clone()),
                    (Some(d), _) => self.eval(d, &mut env)?,
                    (None, t) if t.starts_with("Vec") => Value::List(symbols.clone()),
                    (None, "Symbol") => symbols.first().cloned().unwrap_or(Value::Unit),
                    (None, "Account") => Value::Account,
                    (None, "AI") => Value::Ai(String::new()),
                    (None, _) => return self.err(format!("parameter `{}` has no default; give it a value", p.name)),
                }
            };
            // An `AI` parameter names a connection (empty: the default one).
            let v = match (p.ty.as_str(), v) {
                ("AI", Value::Str(name)) => Value::Ai(name.trim().to_owned()),
                ("AI", Value::Unit) => Value::Ai(String::new()),
                (_, v) => v,
            };
            self.st.mvars.insert(p.name.clone(), v.clone());
            env.scopes[0].insert(p.name.clone(), v);
        }
        // Machine-level `let`/`static`/`const` live next to the parameters.
        let mut scope_env = Env { scopes: vec![HashMap::new()] };
        for s in &machine.vars {
            if let StmtKind::Decl { name, ty, init, .. } = &s.kind {
                self.st.line = s.line;
                let v = match init {
                    Some(e) => self.eval(e, &mut scope_env)?,
                    None => self.default_for(ty.as_deref()),
                };
                self.st.mvars.insert(name.clone(), v);
            }
        }
        Ok(())
    }

    fn launch_all(&mut self) -> R<Vec<Instance>> {
        let machine = self.machine;
        let mut out = vec![];
        for l in &machine.launches {
            self.st.line = l.line;
            let Some((proc_idx, process)) = machine.processes.iter().enumerate().find(|(_, p)| p.name == l.process) else {
                return self.err(format!("`launch` refers to process `{}`, which does not exist", l.process));
            };
            let Some(state) = process.states.iter().position(|s| s.name == l.state) else {
                return self.err(format!("`launch` starts `{}` in state `{}`, which is not declared", process.name, l.state));
            };
            if l.args.len() != process.args.len() {
                return self.err(format!("process `{}` takes {} argument(s) but `launch` passes {}", process.name, process.args.len(), l.args.len()));
            }
            // Expand `for x in xs`.
            let mut iterations: Vec<Option<(String, Value)>> = vec![None];
            if let Some((var, iter)) = &l.for_each {
                let mut env = Env { scopes: vec![HashMap::new()] };
                let items = match iter {
                    Expr::Range(..) => self.range_items(iter, &mut env)?,
                    other => match self.eval(other, &mut env)? {
                        Value::List(items) => items,
                        v => return self.err(format!("cannot iterate over {}", v.kind())),
                    },
                };
                iterations = items.into_iter().map(|v| Some((var.clone(), v))).collect();
            }
            for it in iterations {
                let mut env = Env { scopes: vec![HashMap::new()] };
                if let Some((var, v)) = &it {
                    env.scopes[0].insert(var.clone(), v.clone());
                }
                let mut args = vec![];
                for a in &l.args {
                    args.push(self.eval(a, &mut env)?);
                }
                let mut inst_env = Env { scopes: vec![HashMap::new()] };
                for ((name, _), v) in process.args.iter().zip(&args) {
                    inst_env.scopes[0].insert(name.clone(), v.clone());
                }
                let name = if args.is_empty() { process.name.clone() } else { format!("{}({})", process.name, args.iter().map(Value::show).collect::<Vec<_>>().join(", ")) };
                let every_secs = self.every_secs(process, &mut inst_env)?;
                let every = every_secs.map_or(1, |s| ((s / self.market.bar_secs).round() as usize).max(1));
                let every_ms = every_secs.map(|s| s * 1000.0);
                out.push(Instance { name, proc_idx, state, entered: false, path: vec![], env: inst_env, started: false, every, wakes_every_bar: process.listens, every_ms, due_ms: None });
            }
        }
        Ok(out)
    }

    /// The process's interval in seconds (none for a process without one).
    fn every_secs(&mut self, p: &Process, env: &mut Env) -> R<Option<f64>> {
        let secs = match &p.interval {
            Interval::Continuous => return Ok(None),
            Interval::Every(e) => {
                self.st.line = p.line;
                let v = self.eval(e, env)?;
                self.num(&v)?
            }
        };
        if !(secs.is_finite() && secs > 0.0) {
            return self.err(format!("process `{}` has an invalid interval", p.name));
        }
        Ok(Some(secs))
    }

    fn wake(&mut self, inst: &mut Instance) -> R<()> {
        let process = &self.machine.processes[inst.proc_idx];
        self.st.cur_process = inst.name.clone();
        inst.path.clear();
        inst.path.push(inst.state);
        if !inst.started {
            inst.started = true;
            self.exec_stmts(&process.prologue, &mut inst.env)?;
        }
        // Each state runs at most once per wake, so a ring of `goto X now` ends.
        let mut ran = vec![];
        while !ran.contains(&inst.state) {
            ran.push(inst.state);
            if !self.run_state(process, inst)? {
                break;
            }
        }
        Ok(())
    }

    /// Runs the state the process is in. True if a `goto X now` moved it.
    fn run_state(&mut self, process: &Process, inst: &mut Instance) -> R<bool> {
        let state = &process.states[inst.state];
        self.st.cur_state = state.name.clone();
        self.st.line = state.line;
        if !inst.entered {
            // Without enough price history the block is tried again at the next wake, unless it
            // has ordered something already: an order is never repeated.
            self.st.ordered = false;
            let done = self.exec_block(&state.on_enter, &mut inst.env);
            inst.entered = done.is_ok() || self.st.ordered;
            done?;
        }
        if !state.actions.is_empty() {
            self.exec_block(&state.actions, &mut inst.env)?;
        }
        for g in &state.gotos {
            let fire = match &g.guard {
                None => true,
                Some(e) => {
                    self.st.line = g.line;
                    let v = self.eval(e, &mut inst.env)?;
                    self.truthy(&v)?
                }
            };
            if fire {
                match process.states.iter().position(|s| s.name == g.target) {
                    Some(i) => {
                        (inst.state, inst.entered) = (i, false);
                        inst.path.push(i);
                    }
                    None => {
                        self.st.line = g.line;
                        return self.err(format!("`goto {}`: process `{}` has no state with that name", g.target, process.name));
                    }
                }
                return Ok(g.now);
            }
        }
        Ok(false)
    }
}

/// Everything recorded bar by bar.
#[derive(Debug, Clone, Default)]
pub struct Recording {
    pub equity: Vec<f64>,
    /// Drawdown from the running peak, as a non-positive percentage.
    pub drawdown_pct: Vec<f64>,
    /// Shares of the primary symbol held after each bar.
    pub position: Vec<f64>,
    /// State index of each process instance when it woke on each bar.
    pub series: Vec<Vec<usize>>,
    peak: f64,
    max_dd: f64,
    invested_bars: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Transition {
    pub bar: usize,
    pub process: String,
    pub from: String,
    pub to: String,
}

/// What one `Engine::step` did.
#[derive(Debug, Clone, Serialize)]
pub struct StepReport {
    pub bar: usize,
    pub label: String,
    pub equity: f64,
    /// Current drawdown from the peak, as a positive percentage.
    pub drawdown_pct: f64,
    pub trades: Vec<Trade>,
    pub transitions: Vec<Transition>,
    pub logs: Vec<String>,
    /// Warnings (e.g. cash ran out) and risk-limit actions.
    pub notes: Vec<String>,
    /// Orders sent to the broker during this step.
    pub orders: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PositionInfo {
    pub symbol: String,
    /// Shares, or contracts for an option (negative: a sold spread leg).
    pub shares: f64,
    /// Per share, also for an option (one contract is `contract.contract_size` shares).
    pub avg_cost: f64,
    pub last_price: f64,
    pub value: f64,
    pub unrealized_pnl: f64,
    /// For an option: what the contract is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract: Option<ContractInfo>,
}

/// An option position's contract, for display.
#[derive(Debug, Clone, Serialize)]
pub struct ContractInfo {
    pub underlying: String,
    pub right: options::Right,
    pub strike: f64,
    /// `YYYY-MM-DD`.
    pub expiry: String,
    /// Days until it stops trading (fractional, 0 once expired).
    pub days_left: f64,
    pub contract_size: f64,
    /// The underlying's latest price, when the run has it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_price: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessInfo {
    pub name: String,
    pub state: String,
    pub states: Vec<String>,
    pub wake_every_bars: usize,
    pub wakes_every_bar: bool,
    /// The process's `every` in milliseconds, if it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub every_ms: Option<f64>,
}

/// An incremental run of a strategy: feed it one bar at a time. A backtest is
/// this over a historical series; a live deployment is this over a feed.
pub struct Engine {
    strategy: Arc<Strategy>,
    machine_idx: usize,
    market: Market,
    st: State,
    instances: Vec<Instance>,
    rec: Recording,
    primary: String,
    detail: Arc<Detail>,
    initial_cash: f64,
    clock: Clock,
    /// Bars of past prices given with [`Engine::seed`] before the first real step: the strategy can
    /// read them (averages, highs) but never woke on them, and returns are measured after them.
    warmup: usize,
}

/// A quote's usable price: the last trade, else the middle of bid and ask.
fn mark_of(q: &bk::Quote) -> f64 {
    if q.last > 0.0 {
        q.last
    } else if q.bid > 0.0 && q.ask > 0.0 {
        (q.bid + q.ask) / 2.0
    } else {
        q.bid.max(q.ask).max(0.0)
    }
}

/// Whether a process wakes on a wall-clock step at `at` (Unix ms), and when it is next due.
/// A timed process keeps its own cadence: after a late step it is due at the next multiple of its
/// interval, so wake-ups do not drift and missed ones are not run in a burst.
fn wakes_at(inst: &mut Instance, at: i64, fresh: bool) -> bool {
    let Some(every) = inst.every_ms else {
        // no interval: like a bar feed, it runs on every step that brings a price
        return fresh || !inst.wakes_every_bar;
    };
    let every = every.max(1.0);
    let timed = match inst.due_ms {
        None => {
            inst.due_ms = Some(at + every.round() as i64);
            true
        }
        Some(due) if at >= due => {
            let missed = ((at - due) as f64 / every).floor() + 1.0;
            inst.due_ms = Some(due + (missed * every).round() as i64);
            true
        }
        Some(_) => false,
    };
    timed || (inst.wakes_every_bar && fresh)
}

fn plain(message: impl Into<String>) -> SimError {
    SimError { line: None, bar: None, message: message.into() }
}

fn fail_to_err(f: Fail, bar: usize) -> SimError {
    match f {
        Fail::Err(e) => e,
        Fail::NoHistory => SimError { line: None, bar: Some(bar), message: "not enough price history while setting up the strategy".into() },
    }
}

impl Engine {
    /// Sets the strategy up (parameters, launches) without consuming any bars yet.
    pub fn new(strategy: Arc<Strategy>, symbols: &[String], bar_secs: f64, cfg: &Config) -> Result<Engine, SimError> {
        let broker = paper_account(cfg);
        Self::with_broker(strategy, symbols, bar_secs, cfg, Box::new(broker))
    }

    /// Like `new`, but orders go to `broker` (a simulated account, or a real brokerage).
    pub fn with_broker(strategy: Arc<Strategy>, symbols: &[String], bar_secs: f64, cfg: &Config, broker: Box<dyn Broker>) -> Result<Engine, SimError> {
        Self::with_broker_and_ai(strategy, symbols, bar_secs, cfg, broker, None)
    }

    /// Like `with_broker`, and AI calls are answered by `ai` (without it, every
    /// AI call uses its fallback). It is in place before the strategy is set
    /// up, so calls made while starting are answered (and recorded) too.
    pub fn with_broker_and_ai(
        strategy: Arc<Strategy>,
        symbols: &[String],
        bar_secs: f64,
        cfg: &Config,
        broker: Box<dyn Broker>,
        ai: Option<Box<dyn ezt_inference::Inference>>,
    ) -> Result<Engine, SimError> {
        if symbols.is_empty() || symbols.len() > market::MAX_SYMBOLS {
            return Err(plain(format!("between 1 and {} symbols are required", market::MAX_SYMBOLS)));
        }
        if !(bar_secs.is_finite() && bar_secs >= 1.0) {
            return Err(plain("bar_seconds must be at least 1"));
        }
        if !(cfg.initial_cash.is_finite() && cfg.initial_cash > 0.0) {
            return Err(plain("initial_cash must be positive"));
        }
        if !(cfg.fee_bps.is_finite() && (0.0..=1000.0).contains(&cfg.fee_bps)) {
            return Err(plain("fee_bps must be between 0 and 1000"));
        }
        if !(cfg.slippage_bps.is_finite() && (0.0..=1000.0).contains(&cfg.slippage_bps)) {
            return Err(plain("slippage_bps must be between 0 and 1000"));
        }
        if let Some(cap) = cfg.risk.max_position_value {
            if !(cap.is_finite() && cap > 0.0) {
                return Err(plain("max_position_value must be positive"));
            }
        }
        cfg.options.validate().map_err(plain)?;
        let machine_idx = match &cfg.machine {
            Some(n) => strategy.machines.iter().position(|m| &m.name == n).ok_or_else(|| plain(format!("there is no machine named `{n}`")))?,
            None if strategy.machines.is_empty() => return Err(plain("the strategy defines no machine")),
            None => 0,
        };
        let market = Market { bar_secs, series: symbols.iter().map(|s| (s.clone(), vec![])).collect() };
        let (st, instances) = {
            let machine = &strategy.machines[machine_idx];
            let events: HashMap<&str, &EventDef> = strategy.events.iter().chain(&machine.events).chain(&strategy.functions).chain(&machine.functions).map(|e| (e.name.as_str(), e)).collect();
            let reads_session = session::used(&strategy, machine);
            if reads_session {
                cfg.session.ready().map_err(plain)?;
            }
            let sessions = if reads_session { cfg.session.clone() } else { Sessions::Unset };
            let simulated = broker.environment() == bk::Environment::Simulated;
            let prefix = cfg.client_prefix.clone().unwrap_or_else(|| "sim".into());
            let st = State { rates: simulated.then_some((cfg.fee_bps, cfg.slippage_bps)), fill: simulated.then_some(cfg.fill), fee: if simulated { (cfg.fee_bps + cfg.slippage_bps) / 10_000.0 } else { 0.0 }, news: cfg.news.clone(), financials: cfg.financials.clone(), risk: cfg.risk.clone(), opts: cfg.options.clone(), broker: Some(broker), prefix, ai, sessions, ..Default::default() };
            let mut it = Interp { machine, market: &market, events, st };
            it.init_machine(&cfg.params).map_err(|f| fail_to_err(f, 0))?;
            let instances = it.launch_all().map_err(|f| fail_to_err(f, 0))?;
            (it.st, instances)
        };
        if instances.is_empty() {
            return Err(plain("no process was launched: add `init { launch (process, STATE); }` to the machine"));
        }
        let rec = Recording { series: vec![vec![]; instances.len()], peak: f64::MIN, ..Default::default() };
        let primary = market.symbols()[0].clone();
        Ok(Engine { strategy, machine_idx, market, st, instances, rec, primary, detail: cfg.detail.clone(), initial_cash: cfg.initial_cash, clock: Clock::Bars, warmup: 0 })
    }

    fn machine(&self) -> &Machine {
        &self.strategy.machines[self.machine_idx]
    }

    pub fn machine_name(&self) -> &str {
        &self.machine().name
    }

    pub fn primary(&self) -> &str {
        &self.primary
    }

    pub fn bar_count(&self) -> usize {
        self.market.len()
    }

    /// How many of [`Engine::bar_count`]'s bars are past prices given with [`Engine::seed`].
    pub fn warmup_bars(&self) -> usize {
        self.warmup
    }

    /// Adds one bar of past prices before the first real step. The strategy can read it (a moving
    /// average, a recent high) but no process wakes on it and nothing is traded, so a strategy that
    /// needs 50 days of history can act on its first live bar instead of 50 days later. Its equity is
    /// the starting cash, and returns (the strategy's and buy-and-hold's) are measured from the first
    /// real bar.
    pub fn seed(&mut self, bars: &BTreeMap<String, Bar>) -> Result<(), SimError> {
        if self.market.len() > self.warmup {
            return Err(plain("past prices can only be added before the first bar is processed"));
        }
        for sym in self.market.series.keys() {
            match bars.get(sym) {
                None => return Err(plain(format!("the past prices have no bar for {sym}"))),
                Some(b) if !(b.close.is_finite() && b.close > 0.0) => return Err(plain(format!("{sym}: invalid close price {} in the past prices", b.close))),
                _ => {}
            }
        }
        for (sym, series) in self.market.series.iter_mut() {
            series.push(bars[sym].clone());
        }
        for (k, inst) in self.instances.iter().enumerate() {
            self.rec.series[k].push(inst.state);
        }
        let rec = &mut self.rec;
        rec.peak = rec.peak.max(self.initial_cash);
        rec.equity.push(self.initial_cash);
        rec.drawdown_pct.push(0.0);
        rec.position.push(0.0);
        self.warmup += 1;
        Ok(())
    }

    pub fn bar_secs(&self) -> f64 {
        self.market.bar_secs
    }

    pub fn bars(&self, symbol: &str) -> &[Bar] {
        self.market.series.get(symbol).map_or(&[], |v| v.as_slice())
    }

    pub fn recording(&self) -> &Recording {
        &self.rec
    }

    pub fn trades(&self) -> &[Trade] {
        &self.st.trades
    }

    pub fn logs(&self) -> &[String] {
        &self.st.logs
    }

    /// Replaces how AI calls are answered from now on.
    pub fn set_inference(&mut self, ai: Option<Box<dyn ezt_inference::Inference>>) {
        self.st.ai = ai;
    }

    /// AI calls made so far, and how many of them used their fallback.
    pub fn ai_counts(&self) -> (u64, u64) {
        (self.st.ai_calls, self.st.ai_fallbacks)
    }

    pub fn warnings(&self) -> &[String] {
        &self.st.warnings
    }

    /// Says where a process's `every` does not do what it reads like on this series: a backtest
    /// has one price per bar, so an interval finer than a bar, or one that is not a whole number
    /// of bars, is rounded, and a process that `listen`s wakes on every bar whatever its interval.
    fn note_intervals(&mut self) {
        let bar = self.market.bar_secs;
        let mut notes = vec![];
        for inst in &self.instances {
            let Some(ms) = inst.every_ms else { continue };
            let secs = ms / 1000.0;
            let (every, bar_text) = (ast::show_duration(secs), ast::show_duration(bar));
            if inst.wakes_every_bar && (secs / bar - 1.0).abs() < 1e-3 {
                continue; // once per bar either way
            }
            if inst.wakes_every_bar {
                notes.push(format!("process `{}` has `every {every}` and also `listen`s, so in a backtest it wakes on every bar ({bar_text}) and the interval makes no difference; remove the `listen` for the interval to apply", inst.name));
            } else if secs < bar * 0.999 {
                notes.push(format!("process `{}` runs every {every}, but the bars are {bar_text} long, so it wakes once per bar and the interval makes no difference; use a bar size of {every} or smaller to simulate it", inst.name));
            } else if ((secs / bar) - (secs / bar).round()).abs() > 1e-6 {
                notes.push(format!("process `{}` runs every {every}, which is not a whole number of {bar_text} bars; it wakes every {} bar(s)", inst.name, inst.every));
            }
        }
        self.st.warnings.extend(notes);
    }

    /// Feeds the next bar of every symbol and runs one wake-up cycle.
    /// Switches to the wall clock: every later step must come through `step_at`.
    pub fn set_clock(&mut self, clock: Clock) {
        self.clock = clock;
    }

    pub fn clock(&self) -> Clock {
        self.clock
    }

    /// On the wall clock: when the earliest timed process is next due (Unix ms). The caller steps
    /// then, with the latest prices and `fresh` false, if no new price arrives before.
    pub fn next_due_ms(&self) -> Option<i64> {
        if self.clock != Clock::Wall {
            return None;
        }
        self.instances.iter().filter(|i| i.every_ms.is_some()).filter_map(|i| i.due_ms).min()
    }

    /// One step on the bar clock (backtests, replays, polled feeds).
    pub fn step(&mut self, bars: &BTreeMap<String, Bar>) -> Result<StepReport, SimError> {
        self.step_inner(bars, None)
    }

    /// One step on the wall clock at `at_ms` (Unix ms). `fresh` says whether a new price arrived;
    /// processes that `listen` wake only then, timed processes wake when they are due. Replaying
    /// the same steps with the same times gives the same result.
    pub fn step_at(&mut self, bars: &BTreeMap<String, Bar>, at_ms: i64, fresh: bool) -> Result<StepReport, SimError> {
        self.step_inner(bars, Some((at_ms, fresh)))
    }

    fn step_inner(&mut self, bars: &BTreeMap<String, Bar>, wall: Option<(i64, bool)>) -> Result<StepReport, SimError> {
        for sym in self.market.series.keys() {
            match bars.get(sym) {
                None => return Err(plain(format!("the feed delivered no bar for {sym}"))),
                Some(b) if !(b.close.is_finite() && b.close > 0.0) => return Err(plain(format!("{sym}: invalid close price {}", b.close))),
                _ => {}
            }
        }
        for (sym, series) in self.market.series.iter_mut() {
            series.push(bars[sym].clone());
        }
        let idx = self.market.len() - 1;
        let strategy = self.strategy.clone();
        let machine = &strategy.machines[self.machine_idx];
        let events: HashMap<&str, &EventDef> = strategy.events.iter().chain(&machine.events).chain(&strategy.functions).chain(&machine.functions).map(|e| (e.name.as_str(), e)).collect();
        let mut st = std::mem::take(&mut self.st);
        st.bar = idx;
        if st.sessions.ready().is_ok() {
            st.session = Some(st.sessions.at(&bars[&self.primary].label, self.market.bar_secs, wall.map(|(at, _)| at.div_euclid(1000))));
        }
        st.steps = 0; // the runaway-loop guard applies per bar, not over the lifetime of a deployment
        let (trades_before, logs_before, warn_before) = (st.trades.len(), st.logs.len(), st.warnings.len());
        let mut it = Interp { machine, market: &self.market, events, st };

        let mut transitions = vec![];
        let mut failure = None;
        let candles: BTreeMap<String, bk::Candle> =
            bars.iter().map(|(s, b)| (s.clone(), bk::Candle { open: b.open, high: b.high, low: b.low, close: b.close })).collect();
        let now = options::time_of(&bars[&self.primary].label).unwrap_or(SYNTHETIC_START_DAY + idx as f64 * self.market.bar_secs / 86_400.0);
        let path = bar_path(&self.detail, idx, &candles);
        if let Err(f) = it.begin_bar(&path, now) {
            failure = Some(fail_to_err(f, idx));
        }
        for (k, inst) in self.instances.iter_mut().enumerate() {
            if failure.is_some() {
                break;
            }
            self.rec.series[k].push(inst.state);
            let wakes = match wall {
                None => inst.wakes_every_bar || idx % inst.every == 0,
                Some((at, fresh)) => wakes_at(inst, at, fresh),
            };
            if wakes {
                match it.wake(inst) {
                    Ok(()) | Err(Fail::NoHistory) => {}
                    Err(f) => {
                        failure = Some(fail_to_err(f, idx));
                        break;
                    }
                }
                let states = &machine.processes[inst.proc_idx].states;
                for hop in inst.path.windows(2).filter(|hop| hop[0] != hop[1]) {
                    transitions.push(Transition { bar: idx, process: inst.name.clone(), from: states[hop[0]].name.clone(), to: states[hop[1]].name.clone() });
                }
            }
        }
        let equity = match it.equity() {
            Ok(e) => e,
            Err(f) => {
                failure.get_or_insert(fail_to_err(f, idx));
                0.0
            }
        };
        let mut st = it.st;
        if let Some(b) = st.broker.as_mut() {
            let extra = b.drain_notes();
            st.notes.extend(extra);
        }
        if let Some(e) = failure {
            self.st = st;
            return Err(e);
        }
        self.record(&st, idx, equity);
        let report = StepReport {
            bar: idx,
            label: self.market.series[&self.primary][idx].label.clone(),
            equity,
            drawdown_pct: -self.rec.drawdown_pct[idx],
            trades: st.trades[trades_before..].to_vec(),
            transitions,
            logs: st.logs[logs_before..].to_vec(),
            notes: st.warnings[warn_before..].iter().cloned().chain(std::mem::take(&mut st.notes)).collect(),
            orders: std::mem::take(&mut st.placed),
        };
        self.st = st;
        Ok(report)
    }

    fn record(&mut self, st: &State, idx: usize, equity: f64) {
        let rec = &mut self.rec;
        rec.peak = rec.peak.max(equity);
        let dd = if rec.peak > 0.0 { (rec.peak - equity) / rec.peak * 100.0 } else { 0.0 };
        rec.max_dd = rec.max_dd.max(dd);
        rec.equity.push(equity);
        rec.drawdown_pct.push(-dd);
        rec.position.push(st.holdings.get(&self.primary).map_or(0.0, |h| h.shares));
        if st.holdings.values().any(|h| h.shares != 0.0) {
            rec.invested_bars += 1;
        }
        debug_assert_eq!(rec.equity.len(), idx + 1);
    }

    /// Closes every position at the latest price (a manual intervention): short options
    /// are bought back first, then everything held is sold.
    pub fn flatten(&mut self) -> Result<Vec<Trade>, SimError> {
        if self.market.is_empty() {
            return Ok(vec![]);
        }
        let idx = self.market.len() - 1;
        let strategy = self.strategy.clone();
        let machine = &strategy.machines[self.machine_idx];
        let events: HashMap<&str, &EventDef> = HashMap::new();
        let mut st = std::mem::take(&mut self.st);
        let before = st.trades.len();
        st.bar = idx;
        st.cur_process = "manual".into();
        st.cur_state = "flatten".into();
        let mut it = Interp { machine, market: &self.market, events, st };
        let mut held: Vec<(String, f64)> = it.st.holdings.iter().filter(|(_, h)| h.shares != 0.0).map(|(s, h)| (s.clone(), h.shares)).collect();
        held.sort_by_key(|(_, shares)| *shares > 0.0);
        let mut failure = None;
        for (sym, shares) in held {
            if let Err(f) = it.fill(shares < 0.0, &sym, shares.abs()) {
                failure = Some(fail_to_err(f, idx));
                break;
            }
        }
        let equity = match it.equity() {
            Ok(e) => e,
            Err(f) => {
                failure.get_or_insert(fail_to_err(f, idx));
                self.rec.equity.last().copied().unwrap_or(self.initial_cash)
            }
        };
        let st = it.st;
        let mut st = st;
        st.placed.clear();
        let trades = st.trades[before..].to_vec();
        // Replace the last recorded point: the liquidation happened on this bar.
        self.rec.equity.pop();
        self.rec.drawdown_pct.pop();
        self.rec.position.pop();
        let invested = self.rec.invested_bars;
        if st.holdings.values().all(|h| h.shares == 0.0) && invested > 0 {
            self.rec.invested_bars -= 1;
        }
        self.record(&st, idx, equity);
        self.st = st;
        match failure {
            Some(e) => Err(e),
            None => Ok(trades),
        }
    }

    /// What the cash would be worth split equally between the symbols and held.
    fn buy_hold(&self) -> Vec<f64> {
        let each = self.initial_cash / self.market.series.len().max(1) as f64;
        let mut total = vec![0.0; self.market.len()];
        for bars in self.market.series.values() {
            // bought on the first real bar; past prices given with `seed` only count as cash
            let first = bars.get(self.warmup).map_or(1.0, |b| b.close);
            for (i, (t, b)) in total.iter_mut().zip(bars).enumerate() {
                *t += if i < self.warmup { each } else { each / first * b.close };
            }
        }
        total
    }

    pub fn stats(&self) -> Stats {
        let n = (self.market.len() - self.warmup).max(1);
        let equity = self.rec.equity.last().copied().unwrap_or(self.initial_cash);
        let buy_hold_final = self.buy_hold().last().copied().unwrap_or(self.initial_cash);
        Stats {
            bars: self.market.len() - self.warmup,
            initial_cash: self.initial_cash,
            final_equity: equity,
            total_return_pct: (equity / self.initial_cash - 1.0) * 100.0,
            buy_hold_return_pct: (buy_hold_final / self.initial_cash - 1.0) * 100.0,
            max_drawdown_pct: self.rec.max_dd,
            fills: self.st.trades.len(),
            closed_trades: self.st.closes,
            win_rate_pct: (self.st.closes > 0).then(|| self.st.wins as f64 / self.st.closes as f64 * 100.0),
            realized_pnl: self.st.realized,
            exposure_pct: self.rec.invested_bars as f64 / n as f64 * 100.0,
            costs: Costs::new(self.st.rates, self.st.fees_paid, self.st.slippage_paid, self.initial_cash, equity),
            fill: self.st.fill,
            fill_note: fill_note(self.st.fill),
        }
    }

    /// Cash as of the last bar (the broker's account).
    pub fn cash(&self) -> f64 {
        self.st.account.as_ref().map_or(self.initial_cash, |a| a.cash)
    }

    pub fn max_position_value(&self) -> Option<f64> {
        self.st.risk.max_position_value
    }

    /// Changes the position-size guard of a running engine.
    pub fn set_max_position_value(&mut self, cap: Option<f64>) -> Result<(), SimError> {
        if let Some(c) = cap {
            if !(c.is_finite() && c > 0.0) {
                return Err(plain("max_position_value must be positive"));
            }
        }
        self.st.risk.max_position_value = cap;
        Ok(())
    }

    /// The most recent orders, newest first, as last seen.
    pub fn recent_orders(&self, n: usize) -> Vec<bk::Order> {
        self.st.recent.iter().rev().filter_map(|id| self.st.orders.get(id)).take(n).cloned().collect()
    }

    pub fn working_orders(&self) -> usize {
        self.st.working.len()
    }

    pub fn broker_environment(&self) -> bk::Environment {
        self.st.broker.as_ref().map_or(bk::Environment::Simulated, |b| b.environment())
    }

    pub fn account(&self) -> Option<&bk::Account> {
        self.st.account.as_ref()
    }

    pub fn broker_name(&self) -> String {
        self.st.broker.as_ref().map(|b| b.name().to_owned()).unwrap_or_default()
    }

    /// Cancels every working order at the broker (positions are left alone).
    /// Returns the notes it produced and how many orders are still working.
    pub fn cancel_all_orders(&mut self) -> Result<(usize, Vec<String>), SimError> {
        let idx = self.market.len().saturating_sub(1);
        let strategy = self.strategy.clone();
        let machine = &strategy.machines[self.machine_idx];
        let events: HashMap<&str, &EventDef> = HashMap::new();
        let mut st = std::mem::take(&mut self.st);
        st.bar = idx;
        let before = st.working.len();
        let mut it = Interp { machine, market: &self.market, events, st };
        let mut failure = None;
        for id in it.st.working.clone() {
            if let Err(f) = it.cancel(&id) {
                failure = Some(fail_to_err(f, idx));
                break;
            }
        }
        let mut st = it.st;
        let notes = std::mem::take(&mut st.notes);
        let left = st.working.len();
        self.st = st;
        match failure {
            Some(e) => Err(e),
            None => Ok((before - left, notes)),
        }
    }

    pub fn positions(&self) -> Vec<PositionInfo> {
        let last = self.market.len().saturating_sub(1);
        self.st
            .holdings
            .iter()
            .filter(|(_, h)| h.shares != 0.0)
            .map(|(sym, h)| {
                let price = self.market.series.get(sym).and_then(|s| s.get(last)).map_or(h.mark, |b| b.close);
                let mult = self.st.opts.multiplier(sym);
                let contract = options::OptionSymbol::parse(sym).map(|o| ContractInfo {
                    days_left: (self.st.opts.expires_at(&o) - self.st.now).max(0.0),
                    underlying_price: self.market.series.get(&o.root).and_then(|s| s.get(last)).map(|b| b.close),
                    underlying: o.root,
                    right: o.right,
                    strike: o.strike,
                    expiry: o.expiry,
                    contract_size: mult,
                });
                PositionInfo {
                    symbol: sym.clone(),
                    shares: h.shares,
                    avg_cost: h.avg_cost,
                    last_price: price,
                    value: h.shares * price * mult,
                    unrealized_pnl: (price - h.avg_cost) * h.shares * mult,
                    contract,
                }
            })
            .collect()
    }

    pub fn processes(&self) -> Vec<ProcessInfo> {
        let machine = self.machine();
        self.instances
            .iter()
            .map(|i| {
                let p = &machine.processes[i.proc_idx];
                ProcessInfo {
                    name: i.name.clone(),
                    state: p.states[i.state].name.clone(),
                    states: p.states.iter().map(|s| s.name.clone()).collect(),
                    wake_every_bars: i.every,
                    wakes_every_bar: i.wakes_every_bar,
                    every_ms: i.every_ms,
                }
            })
            .collect()
    }

    pub fn final_states(&self) -> BTreeMap<String, String> {
        self.processes().into_iter().map(|p| (p.name, p.state)).collect()
    }

    pub fn timelines(&self) -> Vec<Timeline> {
        self.timelines_from(0)
    }

    /// The state timelines from bar `from` on (cloning only that slice).
    pub fn timelines_from(&self, from: usize) -> Vec<Timeline> {
        let machine = self.machine();
        self.instances
            .iter()
            .zip(&self.rec.series)
            .map(|(inst, ser)| Timeline {
                process: inst.name.clone(),
                states: machine.processes[inst.proc_idx].states.iter().map(|s| s.name.clone()).collect(),
                series: ser[from.min(ser.len())..].to_vec(),
            })
            .collect()
    }

    /// With orders that fill at the next open, those placed on the last bar: there was no next one.
    fn unfilled(&self) -> Vec<Unfilled> {
        let last = self.market.len().saturating_sub(1);
        if self.st.fill != Some(bk::FillRule::NextOpen) {
            return vec![];
        }
        self.st
            .working
            .iter()
            .filter_map(|id| Some((self.st.orders.get(id)?, self.st.placed_by.get(id).filter(|by| by.bar == last)?)))
            .map(|(o, by)| Unfilled {
                bar: last,
                label: self.market.series[&self.primary].get(last).map(|b| b.label.clone()).unwrap_or_default(),
                symbol: o.symbol.clone(),
                side: o.side.as_str(),
                shares: o.qty - o.filled_qty,
                order: o.kind.describe(),
                process: by.process.clone(),
                state: by.state.clone(),
            })
            .collect()
    }

    pub fn into_backtest(mut self) -> Backtest {
        let stats = self.stats();
        let unfilled = self.unfilled();
        if !unfilled.is_empty() {
            let list: Vec<String> = unfilled.iter().map(|u| format!("{} {} {} ({}) by {}", u.side, u.shares, u.symbol, u.order, u.process)).collect();
            self.st.warnings.push(format!("{} order(s) on the last bar did not fill, because there was no next bar to fill on: {}", unfilled.len(), list.join("; ")));
        }
        let (cut, first) = std::mem::take(&mut self.st.cut_short);
        if cut > 0 {
            self.st.warnings.push(format!("{cut} order(s) that waited for the next bar's open filled only in part or not at all, because the price or the account had changed by then. The first: {first}"));
        }
        let primary_bars = self.market.series[&self.primary].clone();
        let buy_hold = self.buy_hold();
        Backtest {
            machine: self.machine().name.clone(),
            symbol: self.primary.clone(),
            symbols: self.market.symbols(),
            closes: self.market.series.iter().filter(|(s, _)| **s != self.primary).map(|(s, v)| (s.clone(), v.iter().map(|b| b.close).collect())).collect(),
            bars: primary_bars,
            equity: self.rec.equity.clone(),
            buy_hold,
            drawdown_pct: self.rec.drawdown_pct.clone(),
            position: self.rec.position.clone(),
            timelines: self.timelines(),
            final_states: self.final_states(),
            trades: self.st.trades,
            unfilled,
            stats,
            warnings: self.st.warnings,
            logs: self.st.logs,
            ai_calls: self.st.ai_calls,
            ai_fallbacks: self.st.ai_fallbacks,
        }
    }
}

/// The candles the broker works orders through for bar `idx`: the finer ones where
/// there are any, ending at the bar's close; otherwise the bar itself.
fn bar_path(detail: &Detail, idx: usize, candles: &BTreeMap<String, bk::Candle>) -> Vec<BTreeMap<String, bk::Candle>> {
    let fine = |s: &str| detail.get(s).and_then(|v| v.get(idx)).filter(|v| !v.is_empty());
    let steps = candles.keys().filter_map(|s| fine(s)).map(Vec::len).max().unwrap_or(0);
    if steps == 0 {
        return vec![candles.clone()];
    }
    let mut path: Vec<BTreeMap<String, bk::Candle>> = (0..steps)
        .map(|k| candles.keys().filter_map(|s| Some((s.clone(), *fine(s)?.get(k)?))).collect())
        .collect();
    let close = |c: &bk::Candle| bk::Candle { open: c.close, high: c.close, low: c.close, close: c.close };
    path.push(candles.iter().map(|(s, c)| (s.clone(), if fine(s).is_some() { close(c) } else { *c })).collect());
    path
}

/// Runs the strategy over the market and returns the full backtest record.
pub fn backtest(strat: &Strategy, market: &Market, cfg: &Config) -> Result<Backtest, SimError> {
    backtest_with_ai(strat, market, cfg, None)
}

/// The simulated account of `cfg`, the same for backtests, tests and practice bots, so that the
/// same prices and costs give the same fills.
fn paper_account(cfg: &Config) -> bk::PaperBroker {
    bk::PaperBroker::new(cfg.initial_cash, cfg.fee_bps).with_slippage(cfg.slippage_bps).with_fill(cfg.fill).with_options(cfg.options.clone())
}

/// A backtest whose AI calls are answered by `ai` (see `AiMode`).
pub fn backtest_with_ai(strat: &Strategy, market: &Market, cfg: &Config, ai: Option<Box<dyn ezt_inference::Inference>>) -> Result<Backtest, SimError> {
    let mut engine = replay_engine(strat, market, cfg, ai)?;
    engine.note_intervals();
    for i in 0..market.len() {
        engine.step(&bars_at(market, i))?;
    }
    Ok(engine.into_backtest())
}

/// How a strategy did on the bars of `period` alone. It starts there with its cash and can read
/// the prices before (averages, recent highs), but did not trade on them. Gives up with `None`
/// once it is `until`.
pub fn backtest_period(strat: &Strategy, market: &Market, period: std::ops::Range<usize>, cfg: &Config, until: std::time::Instant) -> Result<Option<Stats>, SimError> {
    let mut engine = replay_engine(strat, market, cfg, None)?;
    for i in 0..period.end.min(market.len()) {
        if i % 64 == 0 && std::time::Instant::now() >= until {
            return Ok(None);
        }
        if i < period.start {
            engine.seed(&bars_at(market, i))?;
        } else {
            engine.step(&bars_at(market, i))?;
        }
    }
    Ok(Some(engine.stats()))
}

/// An engine with a simulated account for these prices, which are not fed to it yet.
fn replay_engine(strat: &Strategy, market: &Market, cfg: &Config, ai: Option<Box<dyn ezt_inference::Inference>>) -> Result<Engine, SimError> {
    market.validate().map_err(plain)?;
    if cfg.fill == bk::FillRule::NextOpen {
        if let Some((sym, i)) = market.series.iter().find_map(|(s, v)| Some((s, v.iter().position(|b| !(b.open.is_finite() && b.open > 0.0))?))) {
            return Err(plain(format!("orders cannot fill at the next open: {sym} has no opening price on bar {i}. Use prices with opens, or let orders fill at the same close")));
        }
    }
    Engine::with_broker_and_ai(Arc::new(strat.clone()), &market.symbols(), market.bar_secs, cfg, Box::new(paper_account(cfg)), ai)
}

fn bars_at(market: &Market, i: usize) -> BTreeMap<String, Bar> {
    market.series.iter().map(|(s, v)| (s.clone(), v[i].clone())).collect()
}

/// Convenience for tests and the CLI: close prices for a single symbol.
pub fn market_from_closes(symbol: &str, closes: &[f64], bar_secs: f64) -> Market {
    Market::single(symbol, market::bars_from_closes(closes, bar_secs), bar_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::parse;

    const THRESHOLD: &str = include_str!("../../../examples/threshold.sm");

    fn run(src: &str, closes: &[f64], cfg: Config) -> Result<Backtest, SimError> {
        backtest(&parse(src).unwrap(), &market_from_closes("TEST", closes, 86_400.0), &cfg)
    }

    fn cfg(params: serde_json::Value) -> Config {
        Config { params: serde_json::from_value(params).unwrap(), ..Default::default() }
    }

    #[test]
    fn a_backtest_says_when_an_interval_cannot_apply() {
        let closes = [12.0, 11.0, 9.0, 9.5];
        let market = |bar: f64| market_from_closes("TEST", &closes, bar);
        let src = |every: &str, listen: &str| format!("machine M {{ init {{ launch (p, A); }} process p() every {every} {{ {listen} state A: goto A; }} }}");
        let notes = |src: String, bar: f64| backtest(&parse(&src).unwrap(), &market(bar), &Config::default()).unwrap().warnings;
        // The shipped example: `listen` and `every 5 min` on daily bars.
        let w = notes(THRESHOLD.to_owned(), 86_400.0);
        assert!(w.iter().any(|m| m.contains("also `listen`s") && m.contains("every 5 min")), "{w:?}");
        // Finer than a bar, without listen.
        let w = notes(src("5 min", ""), 86_400.0);
        assert!(w.iter().any(|m| m.contains("once per bar") && m.contains("every 5 min") && m.contains("1 day")), "{w:?}");
        // Not a whole number of bars.
        let w = notes(src("90 min", ""), 3600.0);
        assert!(w.iter().any(|m| m.contains("not a whole number") && m.contains("2 bar")), "{w:?}");
        // Whole bars: nothing to say.
        assert!(notes(src("2 hour", ""), 3600.0).iter().all(|m| !m.contains("process")));
    }

    #[test]
    fn threshold_trades_with_one_cycle_delay_per_transition() {
        let b = run(THRESHOLD, &[12.0, 11.0, 9.0, 9.5, 16.0, 17.0, 17.0], cfg(serde_json::json!({"floor": 10, "ceiling": 15}))).unwrap();
        // bar 2: WAIT sees 9 < 10 -> BUY; bar 3: BUY runs (fills at 9.5) -> HOLD;
        // bar 4: HOLD sees 16 > 15 -> SELL; bar 5: SELL runs (fills at 17) -> WAIT.
        let seen: Vec<_> = b.trades.iter().map(|t| (t.bar, t.side, t.price)).collect();
        assert_eq!(seen, [(3, "buy", 9.5), (5, "sell", 17.0)]);
        let shares = 500.0 / 9.5;
        assert!((b.trades[0].shares - shares).abs() < 1e-9);
        assert!((b.trades[1].pnl.unwrap() - (17.0 - 9.5) * shares).abs() < 1e-6);
        assert_eq!(b.final_states["watch(TEST)"], "WAIT");
        assert_eq!(b.position, [0.0, 0.0, 0.0, shares, shares, 0.0, 0.0]);
        assert!((b.stats.final_equity - (100_000.0 + (17.0 - 9.5) * shares)).abs() < 1e-6);
        assert_eq!((b.stats.fills, b.stats.closed_trades), (2, 1));
        assert_eq!(b.stats.win_rate_pct, Some(100.0));
    }

    #[test]
    fn timeline_records_the_state_each_bar_woke_in() {
        let b = run(THRESHOLD, &[12.0, 11.0, 9.0, 9.5, 16.0, 17.0], cfg(serde_json::json!({"floor": 10, "ceiling": 15}))).unwrap();
        let t = &b.timelines[0];
        let names: Vec<_> = t.series.iter().map(|&i| t.states[i].as_str()).collect();
        assert_eq!(names, ["WAIT", "WAIT", "WAIT", "BUY", "HOLD", "SELL"]);
    }

    #[test]
    fn no_trades_when_the_price_never_crosses() {
        let b = run(THRESHOLD, &[12.0, 13.0, 14.0], cfg(serde_json::json!({"floor": 10, "ceiling": 15}))).unwrap();
        assert!(b.trades.is_empty());
        assert_eq!(b.stats.total_return_pct, 0.0);
        assert!((b.stats.buy_hold_return_pct - (14.0 / 12.0 - 1.0) * 100.0).abs() < 1e-9);
    }

    #[test]
    fn fees_and_cash_limits() {
        let mut c = cfg(serde_json::json!({"floor": 10, "ceiling": 15, "invest": 1000}));
        c.initial_cash = 100.0;
        let b = run(THRESHOLD, &[9.0, 9.0, 9.0, 20.0, 20.0, 20.0], c).unwrap();
        assert!(b.warnings.iter().any(|w| w.contains("not enough cash")), "{:?}", b.warnings);
        assert!((b.trades[0].shares - 100.0 / 9.0).abs() < 1e-9);

        let mut c = cfg(serde_json::json!({"floor": 10, "ceiling": 15, "invest": 900}));
        c.fee_bps = 100.0; // 1%
        let b = run(THRESHOLD, &[9.0, 9.0, 9.0, 20.0, 20.0, 20.0], c).unwrap();
        let t = &b.trades;
        assert_eq!(t.len(), 2);
        let fee_in = t[0].shares * 9.0 * 0.01;
        let fee_out = t[1].shares * 20.0 * 0.01;
        assert!((b.stats.final_equity - (100_000.0 + (20.0 - 9.0) * t[0].shares - fee_in - fee_out)).abs() < 1e-6);
    }

    #[test]
    fn unknown_override_is_a_warning_and_missing_default_is_an_error() {
        let b = run(THRESHOLD, &[12.0, 13.0], cfg(serde_json::json!({"nope": 1}))).unwrap();
        assert!(b.warnings.iter().any(|w| w.contains("`nope`")));
        let e = run("machine M { param x: float; init { launch (p, A); } process p { state A; } }", &[1.0], Config::default()).unwrap_err();
        assert!(e.message.contains("parameter `x` has no default"), "{e}");
    }

    #[test]
    fn transient_variables_run_like_any_other() {
        // `transient` only says what a restarted cluster bot need not keep.
        let src = r#"
machine M {
    param sym: Symbol;
    transient let bars: int = 0;
    init { launch (p, A); }
    process p every 1 day {
        transient static seen = 0;
        transient let step: int = 2;
        listen Tickers[sym];
        state A: goto A { bars = bars + 1; seen = seen + step; printf("%d %d", bars, seen); }
    }
}
"#;
        let b = run(src, &[10.0, 11.0, 12.0], Config::default()).unwrap();
        assert!(b.logs.last().unwrap().ends_with("3 6"), "{:?}", b.logs);
    }

    #[test]
    fn events_history_indexing_and_statics() {
        let src = r#"
event rising(const signal ticker: Ticker) {
    for i in 0..2 {
        if ticker[-i days] < ticker[-(i+1) days] { return false; }
    }
    return true;
}
machine M {
    param sym: Symbol;
    param n: float = 1.0;
    init { launch (p, WAIT); }
    process p every 1 day {
        let pos: Position;
        listen Tickers[sym];
        state WAIT: goto BUY on rising(Tickers[sym]);
        state BUY: goto HOLD { pos = account.buy(sym, n); }
        state HOLD;
    }
}
"#;
        // Needs two prior bars; strictly rising 10, 11, 12 -> bar 2 sees rising, bar 3 buys.
        let b = run(src, &[10.0, 11.0, 12.0, 13.0, 14.0], Config::default()).unwrap_err();
        // `account` is not a parameter here: the error must say so and name the line.
        assert!(b.message.contains("unknown name `account`"), "{b}");
        assert!(b.line.is_some());

        let src = src.replace("param n: float = 1.0;", "param n: float = 1.0;\n    param account: Account = SandBox;");
        let b = run(&src, &[10.0, 11.0, 12.0, 13.0, 14.0], Config::default()).unwrap();
        assert_eq!(b.trades.len(), 1);
        assert_eq!((b.trades[0].bar, b.trades[0].price), (3, 13.0));
        // Not enough history on bars 0 and 1: the process simply stays in WAIT.
        let t = &b.timelines[0];
        assert_eq!(t.series[..3], [0, 0, 0]);
    }

    #[test]
    fn falling_prices_do_not_trigger_the_rising_event() {
        let src = r#"
event rising(const signal ticker: Ticker) {
    for i in 0..2 { if ticker[-i days] < ticker[-(i+1) days] { return false; } }
    return true;
}
machine M {
    param sym: Symbol;
    param account: Account = SandBox;
    init { launch (p, WAIT); }
    process p { listen Tickers[sym]; state WAIT: goto BUY on rising(Tickers[sym]); state BUY { account.buy(sym, 1); } }
}
"#;
        let b = run(src, &[10.0, 9.0, 8.0, 7.0], Config::default()).unwrap();
        assert!(b.trades.is_empty());
    }

    #[test]
    fn unsupported_constructs_stop_the_run_with_a_line() {
        let src = "machine M {\n param sym: Symbol;\n init { launch (p, A); }\n process p {\n  state A: goto A { x = Tickers[sym].history(2 days); }\n }\n}";
        let e = run(src, &[1.0, 2.0], Config::default()).unwrap_err();
        assert!(e.message.contains("history"), "{e}");
        assert_eq!(e.line, Some(5));

        let e = run("machine M { init { launch (p, A); } process p { state A: goto A { record x in y; } } }", &[1.0], Config::default()).unwrap_err();
        assert!(e.message.contains("not simulated"), "{e}");
    }

    #[test]
    fn on_enter_acts_once_per_entry_before_the_rest_of_the_state() {
        let src = "machine M { param sym: Symbol; param account: Account = SandBox; init { launch (p, A); }
            process p { listen Tickers[sym]; let entry = 0.0; let n = 0;
              state A: goto B on Tickers[sym] >= entry * 1.02 { on enter { entry = Tickers[sym].close; account.buy(sym, 2); } n = n + 1; }
              state B: goto B on Tickers[sym] > 20, goto A { on enter { account.sell(sym, 1); } } } }";
        let b = run(src, &[10.0, 10.1, 10.0, 10.2, 21.0, 22.0, 12.0, 12.0, 12.1], Config::default()).unwrap();
        let seen: Vec<_> = b.trades.iter().map(|t| (t.bar, t.side, t.state.as_str())).collect();
        // Entered by the launch, once more by each `goto B` out of B, and again on coming back.
        assert_eq!(seen, [(0, "buy", "A"), (4, "sell", "B"), (5, "sell", "B"), (7, "buy", "A")]);
    }

    #[test]
    fn goto_now_runs_the_new_state_on_the_same_bar() {
        let src = |now: &str| format!("machine M {{ param sym: Symbol; param account: Account = SandBox; init {{ launch (p, WAIT); }}
            process p {{ listen Tickers[sym];
              state WAIT: goto BUY {now} on Tickers[sym] < 10;
              state BUY: goto HOLD {{ account.buy(sym, 1); }}
              state HOLD: goto SELL {now} on Tickers[sym] > 15;
              state SELL: goto WAIT {{ account.sell(sym, 1); }} }} }}");
        let closes = [12.0, 9.0, 11.0, 16.0, 17.0, 9.5, 9.0, 16.5, 18.0];
        for fill in [bk::FillRule::SameClose, bk::FillRule::NextOpen] {
            let seen = |now: &str| {
                let b = run(&src(now), &closes, Config { fill, ..Config::default() }).unwrap();
                b.trades.iter().map(|t| (t.bar, t.side, t.price, t.state.clone())).collect::<Vec<_>>()
            };
            // Prices given as closes open at the close before, so the next open is the signal's close.
            let later = (fill == bk::FillRule::NextOpen) as usize;
            let at = |bar: usize, side: &'static str, state: &str| (bar + later, side, closes[bar], state.to_string());
            assert_eq!(seen("now"), [at(1, "buy", "BUY"), at(3, "sell", "SELL"), at(5, "buy", "BUY"), at(7, "sell", "SELL")], "{fill:?}");
            assert_eq!(seen("")[..3], [at(2, "buy", "BUY"), at(4, "sell", "SELL"), at(6, "buy", "BUY")], "{fill:?}");
        }
    }

    #[test]
    fn goto_now_trades_like_an_order_written_into_the_block() {
        // The same strategy three ways: with `now`, with the order in an `if` in the block of the
        // state that sees the signal, and with a plain `goto`.
        let machine = |states: &str| format!("machine M {{ param sym: Symbol; param account: Account = SandBox; init {{ launch (p, START); }}
            process p {{ listen Tickers[sym]; let stretched = false; let calm = false; let core = 0.0;
              state START: goto HOLD {{ core = floor(9000 / Tickers[sym].close); account.buy(sym, core); }} {states} }} }}");
        let with = |now: &str| machine(&format!("
              state HOLD: goto TRIM {now} on Tickers[sym] > Tickers[sym].sma(10) * 1.03;
              state TRIM: goto WAIT {{ account.sell(sym, floor(core / 4)); }}
              state WAIT: goto REFILL {now} on Tickers[sym] < Tickers[sym].sma(10);
              state REFILL: goto HOLD {{ account.buy(sym, floor(core / 4)); }}"));
        let by_hand = machine("
              state HOLD: goto WAIT on stretched { stretched = Tickers[sym] > Tickers[sym].sma(10) * 1.03; if stretched { account.sell(sym, floor(core / 4)); } }
              state WAIT: goto HOLD on calm { calm = Tickers[sym] < Tickers[sym].sma(10); if calm { account.buy(sym, floor(core / 4)); } }");
        let mut x = 7u64;
        let mut price = 100.0;
        let bars: Vec<Bar> = (0..1000).map(|i| {
            let mut step = || {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (x >> 33) as f64 / (1u64 << 31) as f64 - 0.5
            };
            let open = price * (1.0 + 0.02 * step());
            price = open * (1.0 + 0.04 * step());
            Bar { label: market::label(i, 86_400.0), open, high: open.max(price) * 1.003, low: open.min(price) * 0.997, close: price, volume: 1000.0 }
        }).collect();
        for fill in [bk::FillRule::SameClose, bk::FillRule::NextOpen] {
            let result = |src: &str| {
                let market = Market::single("TEST", bars.clone(), 86_400.0);
                let b = backtest(&parse(src).unwrap(), &market, &Config { fill, initial_cash: 10_000.0, fee_bps: 1.0, slippage_bps: 5.0, ..Config::default() }).unwrap();
                (b.trades.iter().map(|t| (t.bar, t.side, t.shares, t.price)).collect::<Vec<_>>(), b.equity.clone())
            };
            let (now, hand, plain) = (result(&with("now")), result(&by_hand), result(&with("")));
            assert!(now.0.len() > 30, "{}", now.0.len());
            assert_eq!(now, hand, "{fill:?}");
            assert_ne!(now, plain, "{fill:?}");
        }
    }

    #[test]
    fn goto_now_runs_each_state_once_per_wake_up_and_reports_every_step() {
        let src = "machine M { param sym: Symbol; param account: Account = SandBox; init { launch (p, A); }
            process p { listen Tickers[sym];
              state A: goto B now { account.buy(sym, 1); }
              state B: goto C now on Tickers[sym] > 10, goto B now { on enter { account.buy(sym, 2); } }
              state C: goto A now { account.sell(sym, 1); } } }";
        let mut e = engine(src, &Config::default());
        let mut seen = vec![];
        for (i, p) in [11.0, 9.0, 9.0, 12.0].iter().enumerate() {
            let r = e.step(&bar_of(*p, i)).unwrap();
            let states: Vec<_> = r.trades.iter().map(|t| t.state.as_str()).collect();
            let steps: Vec<_> = r.transitions.iter().map(|t| format!("{}{}", t.from, t.to)).collect();
            seen.push(format!("{} | {} | {}", states.join(" "), steps.join(" "), e.processes()[0].state));
        }
        // Back in A, A waits for the next wake-up; B sent to itself is entered again at the next.
        assert_eq!(seen, ["A B C | AB BC CA | A", "A B | AB | B", "B |  | B", "B C A | BC CA AB | B"]);
    }

    #[test]
    fn actions_repeat_every_wake_up_until_a_guard_fires() {
        // The pitfall documented in docs/sml-language.md: a guarded state keeps running its action.
        let src = "machine M { param sym: Symbol; param account: Account = SandBox; init { launch (p, A); }
            process p { listen Tickers[sym]; state A: goto B on Tickers[sym] > 100 { account.buy(sym, 1); } state B; } }";
        let b = run(src, &[10.0, 10.0, 10.0], Config::default()).unwrap();
        assert_eq!(b.trades.len(), 3);
    }

    #[test]
    fn process_interval_maps_to_bars() {
        let src = "machine M { param sym: Symbol; param account: Account = SandBox; init { launch (p, A); }
            process p every 3 days { state A: goto A { account.buy(sym, 1); } } }";
        let b = run(src, &[1.0; 10], Config::default()).unwrap();
        let bars: Vec<_> = b.trades.iter().map(|t| t.bar).collect();
        assert_eq!(bars, [0, 3, 6, 9]);
    }

    #[test]
    fn runaway_loops_are_stopped() {
        let src = "machine M { init { launch (p, A); } process p { state A: goto A { loop { } } } }";
        let e = run(src, &[1.0], Config::default()).unwrap_err();
        assert!(e.message.contains("iterations"), "{e}");
    }

    #[test]
    fn momentum_example_enters_after_two_up_days_and_exits_on_target_or_stop() {
        let src = include_str!("../../../examples/momentum.sm");
        // Up, up (enter next bar at 12), +10% target is 13.2 -> exit when price >= 13.2.
        let closes = [10.0, 11.0, 11.5, 12.0, 12.5, 13.5, 13.0, 12.0, 11.0, 10.0];
        let b = run(src, &closes, Config::default()).unwrap();
        let seen: Vec<_> = b.trades.iter().map(|t| (t.bar, t.side, t.price)).collect();
        // bar 2 sees 11.5 >= 11 >= 10 -> ENTER; bar 3 buys at 12; bar 4/5: 13.5 >= 13.2 -> PROFIT; bar 6 sells at 13.
        assert_eq!(seen[0], (3, "buy", 12.0));
        assert_eq!(seen[1], (6, "sell", 13.0));
        // After the exit the process is FLAT and re-enters once two up-days are seen again (not here: prices fall).
        assert_eq!(b.final_states["trade(TEST)"], "FLAT");
    }

    fn engine(src: &str, cfg: &Config) -> Engine {
        Engine::new(Arc::new(parse(src).unwrap()), &["TEST".to_string()], 86_400.0, cfg).unwrap()
    }

    fn bar_of(price: f64, i: usize) -> BTreeMap<String, Bar> {
        let mut b = market::bars_from_closes(&[price], 86_400.0).remove(0);
        b.label = market::label(i, 86_400.0);
        BTreeMap::from([("TEST".to_string(), b)])
    }

    #[test]
    fn stepping_bar_by_bar_gives_the_same_result_as_a_batch_backtest() {
        let closes = [12.0, 11.0, 9.0, 9.5, 16.0, 17.0, 17.0, 8.0, 9.0, 16.0, 16.0];
        let c = cfg(serde_json::json!({"floor": 10, "ceiling": 15}));
        let batch = run(THRESHOLD, &closes, c.clone()).unwrap();
        let mut e = engine(THRESHOLD, &c);
        let mut seen_trades = vec![];
        for (i, p) in closes.iter().enumerate() {
            let r = e.step(&bar_of(*p, i)).unwrap();
            assert_eq!(r.bar, i);
            seen_trades.extend(r.trades);
        }
        assert_eq!(seen_trades, batch.trades);
        assert_eq!(e.recording().equity, batch.equity);
        assert_eq!(e.final_states(), batch.final_states);
        let b2 = e.into_backtest();
        assert_eq!(b2.stats.fills, batch.stats.fills);
        assert_eq!(b2.timelines[0].series, batch.timelines[0].series);
    }

    #[test]
    fn step_reports_trades_and_state_transitions_as_they_happen() {
        let mut e = engine(THRESHOLD, &cfg(serde_json::json!({"floor": 10, "ceiling": 15})));
        let mut transitions = vec![];
        let mut fills = vec![];
        for (i, p) in [12.0, 9.0, 9.5, 16.0, 17.0].iter().enumerate() {
            let r = e.step(&bar_of(*p, i)).unwrap();
            transitions.extend(r.transitions.iter().map(|t| format!("{}:{}->{}", t.bar, t.from, t.to)));
            fills.extend(r.trades.iter().map(|t| format!("{}:{}", t.bar, t.side)));
        }
        assert_eq!(transitions, ["1:WAIT->BUY", "2:BUY->HOLD", "3:HOLD->SELL", "4:SELL->WAIT"]);
        assert_eq!(fills, ["2:buy", "4:sell"]);
        assert_eq!(e.processes()[0].state, "WAIT");
    }

    #[test]
    fn positions_and_cash_are_visible_while_running() {
        let mut e = engine(THRESHOLD, &cfg(serde_json::json!({"floor": 10, "ceiling": 15})));
        for (i, p) in [9.0, 9.0, 12.0].iter().enumerate() {
            e.step(&bar_of(*p, i)).unwrap();
        }
        let pos = e.positions();
        assert_eq!(pos.len(), 1);
        assert!((pos[0].shares - 500.0 / 9.0).abs() < 1e-9);
        assert_eq!(pos[0].last_price, 12.0);
        assert!((pos[0].unrealized_pnl - (12.0 - 9.0) * 500.0 / 9.0).abs() < 1e-9);
        assert!((e.cash() - 99_500.0).abs() < 1e-9);
        assert_eq!(e.processes()[0].state, "HOLD");
    }

    #[test]
    fn flatten_sells_everything_at_the_last_price_and_updates_the_equity_point() {
        let mut e = engine(THRESHOLD, &cfg(serde_json::json!({"floor": 10, "ceiling": 15})));
        for (i, p) in [9.0, 9.0, 12.0].iter().enumerate() {
            e.step(&bar_of(*p, i)).unwrap();
        }
        let equity_before = *e.recording().equity.last().unwrap();
        let trades = e.flatten().unwrap();
        assert_eq!(trades.len(), 1);
        assert_eq!((trades[0].side, trades[0].price, trades[0].process.as_str(), trades[0].state.as_str()), ("sell", 12.0, "manual", "flatten"));
        assert!(e.positions().is_empty());
        assert!((e.cash() - (100_000.0 + (12.0 - 9.0) * 500.0 / 9.0)).abs() < 1e-6);
        // No fees: liquidating at the same price leaves equity unchanged, and the series length is intact.
        assert!((*e.recording().equity.last().unwrap() - equity_before).abs() < 1e-6);
        assert_eq!(e.recording().equity.len(), 3);
        assert_eq!(e.recording().position.len(), 3);
        assert!(e.flatten().unwrap().is_empty(), "nothing left to sell");
        // The strategy continues afterwards.
        let r = e.step(&bar_of(13.0, 3)).unwrap();
        assert_eq!(r.bar, 3);
    }

    #[test]
    fn position_value_cap_reduces_buys_and_says_so() {
        let mut c = cfg(serde_json::json!({"floor": 10, "ceiling": 15, "invest": 1000}));
        c.risk.max_position_value = Some(300.0);
        let mut e = engine(THRESHOLD, &c);
        let mut notes = vec![];
        for (i, p) in [9.0, 9.0, 9.0].iter().enumerate() {
            notes.extend(e.step(&bar_of(*p, i)).unwrap().notes);
        }
        let pos = e.positions();
        assert!((pos[0].value - 300.0).abs() < 1e-6, "{pos:?}");
        assert!(notes.iter().any(|n| n.contains("risk limit")), "{notes:?}");
        let mut bad = c.clone();
        bad.risk.max_position_value = Some(-1.0);
        assert!(Engine::new(Arc::new(parse(THRESHOLD).unwrap()), &["TEST".to_string()], 86_400.0, &bad).is_err());
    }

    #[test]
    fn a_runtime_error_is_returned_and_the_engine_stays_inspectable() {
        let src = "machine M { param sym: Symbol; init { launch (p, A); } process p { state A: goto A { record x in y; } } }";
        let mut e = engine(src, &Config::default());
        let err = e.step(&bar_of(5.0, 0)).unwrap_err();
        assert!(err.message.contains("not simulated"));
        assert_eq!(e.bar_count(), 1);
        assert_eq!(e.processes()[0].state, "A");
    }

    #[test]
    fn step_requires_a_bar_for_every_symbol_and_a_valid_price() {
        let mut e = engine(THRESHOLD, &Config::default());
        assert!(e.step(&BTreeMap::new()).unwrap_err().message.contains("no bar for TEST"));
        assert!(e.step(&bar_of(0.0, 0)).unwrap_err().message.contains("invalid close"));
        assert_eq!(e.bar_count(), 0, "a rejected bar is not recorded");
    }

    #[test]
    fn the_step_limit_is_per_bar_so_long_runs_do_not_hit_it() {
        let mut e = engine(THRESHOLD, &cfg(serde_json::json!({"floor": 10, "ceiling": 15})));
        for i in 0..300 {
            e.step(&bar_of(12.0, i)).unwrap();
        }
        // Pretend a lot of work was already done: the counter must not carry over.
        e.st.steps = MAX_STEPS - 5;
        e.step(&bar_of(12.0, 300)).unwrap();
        assert!(e.st.steps < 1000);
    }

    #[test]
    fn config_is_validated() {
        let s = parse(THRESHOLD).unwrap();
        let m = market_from_closes("T", &[1.0, 2.0], 86_400.0);
        assert!(backtest(&s, &m, &Config { initial_cash: 0.0, ..Default::default() }).is_err());
        assert!(backtest(&s, &m, &Config { fee_bps: -1.0, ..Default::default() }).is_err());
        assert!(backtest(&s, &m, &Config { machine: Some("Nope".into()), ..Default::default() }).unwrap_err().message.contains("Nope"));
    }

    #[test]
    fn printf_formats_into_the_log() {
        let src = "machine M { param sym: Symbol; init { launch (p, A); } process p { state A: goto A { printf(\"price is %f\", Tickers[sym]); } } }";
        let b = run(src, &[4.5], Config::default()).unwrap();
        assert_eq!(b.logs, ["bar 0: price is 4.5"]);
    }
}

#[cfg(test)]
mod example_tests {
    use crate::model::parse;
    use crate::testing;

    /// The shipped example tests must pass against the shipped example strategies.
    #[test]
    fn shipped_example_tests_pass() {
        for (src, tests) in [
            (include_str!("../../../examples/threshold.sm"), include_str!("../../../examples/threshold.test.json")),
            (include_str!("../../../examples/momentum.sm"), include_str!("../../../examples/momentum.test.json")),
            (include_str!("../../../examples/bracket.sm"), include_str!("../../../examples/bracket.test.json")),
            (include_str!("../../../examples/regime_switch.sm"), include_str!("../../../examples/regime_switch.test.json")),
            (include_str!("../../../examples/trend_rider.sm"), include_str!("../../../examples/trend_rider.test.json")),
            (include_str!("../../../examples/trend_spreads.sm"), include_str!("../../../examples/trend_spreads.test.json")),
        ] {
            let results = testing::run_tests(&parse(src).unwrap(), &testing::parse_tests(tests).unwrap());
            for r in &results {
                assert!(r.passed, "{}: {:?} {:?}", r.name, r.failures, r.error);
            }
        }
    }

}

#[cfg(test)]
mod order_tests {
    use super::*;
    use crate::model::parse;

    const THRESHOLD: &str = include_str!("../../../examples/threshold.sm");

    fn run(src: &str, closes: &[f64], cfg: Config) -> Result<Backtest, SimError> {
        backtest(&parse(src).unwrap(), &market_from_closes("TEST", closes, 86_400.0), &cfg)
    }

    fn cfg(params: serde_json::Value) -> Config {
        Config { params: serde_json::from_value(params).unwrap(), ..Default::default() }
    }

    fn bar_of(price: f64, i: usize) -> BTreeMap<String, Bar> {
        let mut b = market::bars_from_closes(&[price], 86_400.0).remove(0);
        b.label = market::label(i, 86_400.0);
        BTreeMap::from([("TEST".to_string(), b)])
    }

    const BRACKET: &str = include_str!("../../../examples/bracket.sm");

    fn bracket(closes: &[f64]) -> Backtest {
        run(BRACKET, closes, cfg(serde_json::json!({}))).unwrap()
    }

    #[test]
    fn a_limit_entry_rests_until_the_dip_and_the_profit_target_fills_later() {
        let b = bracket(&[100.0, 100.0, 97.0, 96.0, 100.0, 105.0, 105.0, 105.0]);
        let seen: Vec<_> = b.trades.iter().map(|t| (t.bar, t.side, (t.price * 100.0).round() / 100.0)).collect();
        assert_eq!(seen, [(2, "buy", 98.0), (5, "sell", 101.92)]);
        assert!((b.trades[0].shares - 1000.0 / 98.0).abs() < 1e-9);
        assert!(b.trades[1].pnl.unwrap() > 0.0);
        // the untriggered stop was cancelled, so nothing else happens afterwards
        assert_eq!(b.stats.fills, 2);
        assert_eq!(b.position.last().copied(), Some(0.0));
    }

    #[test]
    fn the_stop_loss_fills_at_the_stop_and_the_other_exit_is_cancelled() {
        let b = bracket(&[100.0, 100.0, 97.0, 96.0, 90.0, 90.0, 90.0, 90.0]);
        let sells: Vec<_> = b.trades.iter().filter(|t| t.side == "sell").collect();
        assert_eq!(sells.len(), 1);
        assert!((sells[0].price - 98.0 * 0.97).abs() < 1e-9, "{}", sells[0].price);
        assert!(sells[0].pnl.unwrap() < 0.0);
    }

    #[test]
    fn account_numbers_order_status_and_cancel_are_available_to_the_strategy() {
        let src = "machine M { param sym: Symbol; param account: Account = SandBox; init { launch (p, A); }
            process p { let o: Order; let c: float; let q: float; let st: string; listen Tickers[sym];
              state A: goto B { o = account.buy_limit(sym, 10, 50); c = account.cash(); q = account.last(sym); }
              state B: goto C on o.is_open() { st = o.status(); printf(\"%s %s %s\", st, c, q); }
              state C: goto D { printf(\"cancelled=%s\", o.cancel()); }
              state D { printf(\"final %s\", o.status()); } } }";
        let b = run(src, &[100.0, 100.0, 100.0, 100.0, 100.0], cfg(serde_json::json!({"sym": "TEST"}))).unwrap();
        assert!(b.trades.is_empty());
        assert!(b.logs.iter().any(|l| l.contains("open 100000 100")), "{:?}", b.logs);
        assert!(b.logs.iter().any(|l| l.contains("cancelled=true")), "{:?}", b.logs);
        assert!(b.logs.iter().any(|l| l.contains("final canceled")), "{:?}", b.logs);
    }

    #[test]
    fn a_broker_refusal_is_a_note_and_a_rejected_order_not_a_crash() {
        let src = "machine M { param sym: Symbol; param account: Account = SandBox; init { launch (p, A); }
            process p { let o: Order; listen Tickers[sym];
              state A: goto B { o = account.sell_limit(sym, 5, 120); }
              state B { printf(\"%s\", o.status()); } } }";
        let b = run(src, &[100.0, 100.0, 100.0], cfg(serde_json::json!({"sym": "TEST"}))).unwrap();
        assert!(b.logs.iter().any(|l| l.contains("rejected")), "{:?}", b.logs);
    }

    #[test]
    fn engines_can_run_on_any_broker_and_the_orders_reach_it() {
        use std::sync::{Arc as A, Mutex};
        struct Spy(bk::PaperBroker, A<Mutex<Vec<String>>>);
        impl Broker for Spy {
            fn name(&self) -> &str { "spy" }
            fn environment(&self) -> bk::Environment { bk::Environment::Paper }
            fn account(&mut self) -> bk::Result<bk::Account> { self.0.account() }
            fn positions(&mut self) -> bk::Result<Vec<bk::Position>> { self.0.positions() }
            fn quote(&mut self, s: &str) -> bk::Result<bk::Quote> { self.0.quote(s) }
            fn place_order(&mut self, r: &bk::OrderRequest) -> bk::Result<bk::Order> {
                self.1.lock().unwrap().push(format!("{} {} {} {}", r.client_id, r.side.as_str(), r.qty, r.symbol));
                self.0.place_order(r)
            }
            fn cancel_order(&mut self, id: &str) -> bk::Result<bk::Order> { self.0.cancel_order(id) }
            fn order(&mut self, id: &str) -> bk::Result<bk::Order> { self.0.order(id) }
            fn open_orders(&mut self) -> bk::Result<Vec<bk::Order>> { self.0.open_orders() }
            fn on_bar(&mut self, c: &BTreeMap<String, bk::Candle>) { self.0.on_bar(c) }
        }
        let seen = A::new(Mutex::new(vec![]));
        let broker = Spy(bk::PaperBroker::new(10_000.0, 0.0), seen.clone());
        let c = Config { params: serde_json::from_value(serde_json::json!({"floor": 10, "ceiling": 15})).unwrap(), client_prefix: Some("dep1".into()), ..Default::default() };
        let mut e = Engine::with_broker(Arc::new(parse(THRESHOLD).unwrap()), &["TEST".to_string()], 86_400.0, &c, Box::new(broker)).unwrap();
        for (i, p) in [12.0, 9.0, 9.0, 9.0, 16.0, 17.0].iter().enumerate() {
            e.step(&bar_of(*p, i)).unwrap();
        }
        let log = seen.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "{log:?}");
        assert!(log[0].starts_with("dep1-1 buy ") && log[1].starts_with("dep1-2 sell "), "{log:?}");
        assert!(e.cash() > 10_000.0, "the sale at 17 left a profit in the broker's account");
    }
}

#[cfg(test)]
mod option_tests {
    use super::*;
    use crate::model::parse;
    use crate::testing;

    const EXAMPLE: &str = include_str!("../../../examples/options.sm");

    /// A one-process strategy around `states` (which may use `sym`, `c`, `d`, `pos` and `o`).
    fn strategy(states: &str) -> String {
        format!(
            r#"use std::*;
machine T {{
    param equities: Vec<Symbol> as "Equities";
    param account: Account = SandBox as "Account";
    init {{ launch (p(sym), A) for sym in equities; }}
    process p(sym: Symbol) every 1 day {{
        let c: Symbol;
        let d: Symbol;
        let pos: Position;
        let o: Order;
        listen Tickers[sym];
        {states}
    }}
}}"#
        )
    }

    fn fixed_vol() -> Config {
        Config { options: options::SimulatedOptions { volatility: Some(0.3), ..Default::default() }, ..Default::default() }
    }

    fn engine(src: &str, cfg: &Config) -> Engine {
        Engine::new(Arc::new(parse(src).unwrap()), &["TEST".to_string()], 86_400.0, cfg).unwrap()
    }

    fn bar_of(price: f64, i: usize) -> BTreeMap<String, Bar> {
        let mut b = market::bars_from_closes(&[price], 86_400.0).remove(0);
        b.label = market::label(i, 86_400.0);
        BTreeMap::from([("TEST".to_string(), b)])
    }

    fn run(src: &str, closes: &[f64], cfg: &Config) -> Backtest {
        backtest(&parse(src).unwrap(), &market_from_closes("TEST", closes, 86_400.0), cfg).unwrap()
    }

    #[test]
    fn contracts_are_picked_from_the_listing_and_describe_themselves() {
        let src = strategy(
            r#"state A: goto B {
                c = account.call_option(sym, 104.6, 20 days);
                d = account.put_option(sym, 95, 0);
                printf("%s %s %s %s %s %s %s", c, c.strike(), c.expiry(), c.days_left(), c.is_call(), c.is_put(), c.underlying());
                printf("%s %s %s %s", d, d.is_put(), sym.is_option(), sym.underlying());
            }
            state B: goto B on false;"#,
        );
        let b = run(&src, &[100.0, 100.0], &Config::default());
        // Day 0 is Monday 2024-01-01: 20 days on is Sunday the 21st, so the Friday after it.
        assert_eq!(b.logs[0], "bar 0: TEST240126C00105000 105 2024-01-26 25.875 true false TEST");
        assert_eq!(b.logs[1], "bar 0: TEST240105P00095000 true false TEST", "0 days: the first expiry");
    }

    #[test]
    fn listings_follow_the_configured_rules() {
        let src = strategy(r#"state A: goto B { c = account.call_option(sym, 104.6, 1 day); printf("%s", c); } state B: goto B on false;"#);
        let opts = options::SimulatedOptions { expiry_weekdays: vec![2], strike_steps: vec![[1e6, 10.0]], ..Default::default() };
        let b = run(&src, &[100.0], &Config { options: opts, ..Default::default() });
        assert_eq!(b.logs[0], "bar 0: TEST240102C00100000", "Tuesdays only, strikes every 10");
        let bad = Config { options: options::SimulatedOptions { contract_size: 0.0, ..Default::default() }, ..Default::default() };
        let err = backtest(&parse(&src).unwrap(), &market_from_closes("TEST", &[100.0], 86_400.0), &bad).unwrap_err();
        assert!(err.message.contains("contract_size"), "{err}");
    }

    #[test]
    fn a_contract_trades_like_a_share_but_is_worth_a_hundred_of_them() {
        let src = strategy(
            r#"state A: goto B {
                c = account.call_option(sym, 100, 30 days);
                pos = account.buy(c, 2.7);
                printf("%s %s", account.position(c), account.position(c).value());
            }
            state B: goto C on false;"#,
        );
        let mut e = engine(&src, &fixed_vol());
        let r = e.step(&bar_of(100.0, 0)).unwrap();
        assert_eq!(r.trades.len(), 1);
        let t = &r.trades[0];
        assert_eq!((t.symbol.as_str(), t.side, t.shares), ("TEST240202C00100000", "buy", 2.0));
        assert!(t.price > 3.0 && t.price < 6.0, "a 30-day at-the-money call at 30% vol: {}", t.price);
        assert!(r.notes.iter().any(|n| n.contains("whole contracts")), "{:?}", r.notes);
        assert!((e.cash() - (100_000.0 - 2.0 * 100.0 * t.price)).abs() < 1e-6, "cash pays 100 shares per contract");
        let logged = e.logs()[0].clone();
        let value: f64 = logged.rsplit(' ').next().unwrap().parse().unwrap();
        assert!((value - 2.0 * 100.0 * t.price).abs() < 1e-6, "{logged}");
        let p = &e.positions()[0];
        assert_eq!((p.symbol.as_str(), p.shares), ("TEST240202C00100000", 2.0));
        assert!((p.value - 200.0 * t.price).abs() < 1e-6);
        let c = p.contract.as_ref().expect("an option position says which contract it is");
        assert_eq!((c.underlying.as_str(), c.right, c.strike, c.expiry.as_str(), c.contract_size), ("TEST", options::Right::Call, 100.0, "2024-02-02", 100.0));
        assert!(c.days_left >= 30.0 && c.days_left < 38.0, "the first expiry 30 days or more out: {}", c.days_left);
        assert_eq!(c.underlying_price, Some(100.0));
        // The underlying rallies: the call gains, and selling it books the profit ×100.
        e.step(&bar_of(110.0, 1)).unwrap();
        let ts = e.flatten().unwrap();
        assert_eq!((ts[0].side, ts[0].shares), ("sell", 2.0));
        assert!(ts[0].price > 10.0, "{}", ts[0].price);
        let pnl = ts[0].pnl.unwrap();
        assert!((pnl - (ts[0].price - t.price) * 200.0).abs() < 1e-6);
        assert!(e.positions().is_empty());
        assert!((e.stats().final_equity - (100_000.0 + pnl)).abs() < 1e-6);
    }

    #[test]
    fn single_options_are_never_sold_short() {
        let src = strategy(r#"state A: goto B { c = account.call_option(sym, 100, 30 days); pos = account.sell(c, 1); } state B: goto B on false;"#);
        let b = run(&src, &[100.0, 100.0], &fixed_vol());
        assert!(b.trades.is_empty(), "{:?}", b.trades);
    }

    #[test]
    fn a_held_option_that_expires_is_settled_at_its_intrinsic_value() {
        let src = strategy(r#"state A: goto B { c = account.call_option(sym, 90, 0); pos = account.buy(c, 1); } state B: goto B on false;"#);
        // Monday to Friday, then the next Monday: the Friday contract settles against Friday's close.
        let b = run(&src, &[100.0, 100.0, 100.0, 100.0, 103.0, 120.0], &fixed_vol());
        assert_eq!(b.trades.len(), 2, "{:?}", b.trades);
        let (buy, settle) = (&b.trades[0], &b.trades[1]);
        assert_eq!((settle.bar, settle.side, settle.process.as_str()), (5, "sell", "expiry"));
        assert!((settle.price - 13.0).abs() < 1e-9, "103 - 90, not 120 - 90: {}", settle.price);
        assert!((settle.pnl.unwrap() - (13.0 - buy.price) * 100.0).abs() < 1e-6);
        assert!((b.stats.final_equity - (100_000.0 + settle.pnl.unwrap())).abs() < 1e-6, "the account agrees");
        assert_eq!(b.stats.exposure_pct, 5.0 / 6.0 * 100.0);
    }

    #[test]
    fn spreads_fill_both_legs_and_close_together() {
        let src = strategy(
            r#"state A: goto B {
                c = account.call_option(sym, 100, 30 days);
                d = account.call_option(sym, 110, 30 days);
                o = account.buy_spread(c, d, 3, account.ask(c) - account.bid(d) + 0.01);
            }
            state B: goto C on o.is_filled() {
                printf("%s %s %s", account.position(c), account.position(d), o.price());
            }
            state C: goto D on Tickers[sym] > 105;
            state D: goto E { o = account.sell_spread(c, d, 3, 0.01); }
            state E: goto E on false;"#,
        );
        let mut e = engine(&src, &fixed_vol());
        let r = e.step(&bar_of(100.0, 0)).unwrap();
        assert_eq!(r.trades.len(), 2, "{:?} {:?}", r.trades, r.notes);
        assert_eq!((r.trades[0].side, r.trades[0].shares, r.trades[1].side, r.trades[1].shares), ("buy", 3.0, "sell", 3.0));
        let debit = r.trades[0].price - r.trades[1].price;
        assert!(debit > 0.0);
        assert!((e.cash() - (100_000.0 - debit * 300.0)).abs() < 1e-6);
        let pos: BTreeMap<String, f64> = e.positions().into_iter().map(|p| (p.symbol, p.shares)).collect();
        assert_eq!(pos, BTreeMap::from([("TEST240202C00100000".into(), 3.0), ("TEST240202C00110000".into(), -3.0)]));
        e.step(&bar_of(100.0, 1)).unwrap();
        assert_eq!(e.logs()[0], format!("bar 1: 3 TEST240202C00100000 -3 TEST240202C00110000 {}", e.recent_orders(1)[0].avg_price));
        e.step(&bar_of(108.0, 2)).unwrap();
        let r = e.step(&bar_of(108.0, 3)).unwrap();
        assert_eq!(r.trades.len(), 2, "{:?} {:?}", r.trades, r.notes);
        assert_eq!((r.trades[0].side, r.trades[1].side), ("sell", "buy"));
        assert!(e.positions().is_empty());
        let pnl: f64 = r.trades.iter().map(|t| t.pnl.unwrap()).sum();
        assert!(pnl > 0.0, "the spread gained on the rally");
        assert!((e.cash() - (100_000.0 + pnl)).abs() < 1e-6);
    }

    #[test]
    fn flatten_buys_back_short_legs_first() {
        let src = strategy(
            r#"state A: goto B {
                c = account.call_option(sym, 100, 30 days);
                d = account.call_option(sym, 110, 30 days);
                o = account.buy_spread(c, d, 1, 100);
            }
            state B: goto B on false;"#,
        );
        let mut e = engine(&src, &fixed_vol());
        e.step(&bar_of(100.0, 0)).unwrap();
        let ts = e.flatten().unwrap();
        assert_eq!(ts.iter().map(|t| (t.symbol.as_str(), t.side)).collect::<Vec<_>>(), [("TEST240202C00110000", "buy"), ("TEST240202C00100000", "sell")]);
        assert!(e.positions().is_empty());
    }

    #[test]
    fn a_spread_the_account_cannot_cover_is_a_rejected_order() {
        let src = strategy(
            r#"state A: goto B {
                c = account.call_option(sym, 100, 30 days);
                d = account.call_option(sym, 110, 30 days);
                o = account.sell_spread(c, d, 1, 0);
                printf("%s", o.status());
            }
            state B: goto B on false;"#,
        );
        let b = run(&src, &[100.0], &fixed_vol());
        assert!(b.trades.is_empty());
        assert_eq!(b.logs[0], "bar 0: rejected", "selling a call not held to open is a naked short");
    }

    #[test]
    fn a_broker_without_options_stops_the_run_with_its_reason() {
        struct NoOptions(bk::PaperBroker);
        impl Broker for NoOptions {
            fn name(&self) -> &str { "stocks-only" }
            fn environment(&self) -> bk::Environment { bk::Environment::Paper }
            fn account(&mut self) -> bk::Result<bk::Account> { self.0.account() }
            fn positions(&mut self) -> bk::Result<Vec<bk::Position>> { self.0.positions() }
            fn quote(&mut self, s: &str) -> bk::Result<bk::Quote> { self.0.quote(s) }
            fn place_order(&mut self, r: &bk::OrderRequest) -> bk::Result<bk::Order> { self.0.place_order(r) }
            fn cancel_order(&mut self, id: &str) -> bk::Result<bk::Order> { self.0.cancel_order(id) }
            fn order(&mut self, id: &str) -> bk::Result<bk::Order> { self.0.order(id) }
            fn open_orders(&mut self) -> bk::Result<Vec<bk::Order>> { self.0.open_orders() }
            fn on_bar(&mut self, c: &BTreeMap<String, bk::Candle>) { self.0.on_bar(c) }
        }
        let src = strategy(r#"state A: goto B { c = account.call_option(sym, 100, 30 days); } state B: goto B on false;"#);
        let broker = Box::new(NoOptions(bk::PaperBroker::new(10_000.0, 0.0)));
        let mut e = Engine::with_broker(Arc::new(parse(&src).unwrap()), &["TEST".to_string()], 86_400.0, &Config::default(), broker).unwrap();
        let err = e.step(&bar_of(100.0, 0)).unwrap_err();
        assert!(err.message.contains("stocks-only does not list options"), "{err}");
        assert_eq!(err.line, Some(12), "the line of the call");
    }

    #[test]
    fn the_position_cap_counts_a_contract_as_a_hundred_shares() {
        let src = strategy(r#"state A: goto B { c = account.call_option(sym, 100, 30 days); pos = account.buy(c, 10); } state B: goto B on false;"#);
        let cfg = Config { risk: Risk { max_position_value: Some(1_500.0) }, ..fixed_vol() };
        let b = run(&src, &[100.0], &cfg);
        let t = &b.trades[0];
        assert_eq!(t.shares, (1_500.0 / (t.price * 100.0)).floor());
    }

    #[test]
    fn the_shipped_options_examples_trade_calls_and_spreads() {
        let rally: Vec<f64> = (0..30).map(|i| 100.0 + i as f64).collect();
        for machine in ["CallMomentum", "CallSpread"] {
            let cfg = Config { machine: Some(machine.into()), ..fixed_vol() };
            let b = run(EXAMPLE, &rally, &cfg);
            assert!(b.trades.iter().all(|t| options::is_option(&t.symbol)), "{machine}: {:?}", b.trades);
            assert!(b.trades.iter().filter(|t| t.pnl.is_some()).count() >= 2, "{machine}: {:?}", b.trades);
            assert!(b.stats.realized_pnl > 0.0, "{machine} gains on a rally");
        }
        let results = testing::run_tests(&parse(EXAMPLE).unwrap(), &testing::parse_tests(include_str!("../../../examples/options.test.json")).unwrap());
        for r in &results {
            assert!(r.passed, "{}: {:?} {:?}", r.name, r.failures, r.error);
        }
    }
}

#[cfg(test)]
mod wall_clock_tests {
    use super::*;
    use crate::model::parse;

    fn engine(src: &str) -> Engine {
        let mut e = Engine::new(Arc::new(parse(src).unwrap()), &["TEST".to_string()], 1.0, &Config::default()).unwrap();
        e.set_clock(Clock::Wall);
        e
    }

    fn at(t: i64, price: f64) -> BTreeMap<String, Bar> {
        let label = market::iso_timestamp_ms(1_765_263_600_000 + t);
        BTreeMap::from([("TEST".to_string(), Bar { label, open: price, high: price, low: price, close: price, volume: 0.0 })])
    }

    fn woke(e: &Engine) -> Vec<usize> {
        e.trades().iter().map(|t| t.bar).collect()
    }

    const TIMED: &str = "machine M { param sym: Symbol; param account: Account = SandBox; init { launch (p, A); }
        process p every 100 ms { state A: goto A { account.buy(sym, 1); } } }";
    const LISTENS: &str = "machine M { param sym: Symbol; param account: Account = SandBox; init { launch (p, A); }
        process p { listen Tickers[sym]; state A: goto A { account.buy(sym, 1); } } }";

    #[test]
    fn a_timed_process_wakes_on_its_own_cadence_in_milliseconds() {
        let mut e = engine(TIMED);
        let base = 1_765_263_600_000;
        for t in [0, 30, 60, 100, 130, 250, 260, 400] {
            e.step_at(&at(t, 10.0), base + t, true).unwrap();
            if t == 0 {
                assert_eq!(e.next_due_ms(), Some(base + 100));
            }
        }
        // 0 and 100 on time; 250 is late for 200, so the next is 300 (not a burst); 400 is on time
        assert_eq!(woke(&e), [0, 3, 5, 7]);
        assert_eq!(e.next_due_ms(), Some(base + 500));
    }

    #[test]
    fn a_listening_process_wakes_on_each_new_price_only() {
        let mut e = engine(LISTENS);
        for (i, fresh) in [true, false, true, true, false].into_iter().enumerate() {
            e.step_at(&at(i as i64, 10.0), 1_765_263_600_000 + i as i64, fresh).unwrap();
        }
        assert_eq!(woke(&e), [0, 2, 3]);
        assert_eq!(e.next_due_ms(), None, "nothing is timed");
    }

    #[test]
    fn replaying_the_same_steps_gives_the_same_run() {
        let steps: Vec<(i64, bool, f64)> = (0..300).map(|i| (i * 7 + (i % 5) * 3, i % 3 != 0, 10.0 + ((i * 13) % 17) as f64 / 10.0)).collect();
        let run = || {
            let mut e = engine(TIMED);
            for &(t, fresh, p) in &steps {
                e.step_at(&at(t, p), 1_765_263_600_000 + t, fresh).unwrap();
            }
            (woke(&e), e.cash(), e.timelines()[0].series.clone())
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn the_bar_clock_is_unchanged() {
        let mut e = Engine::new(Arc::new(parse(TIMED).unwrap()), &["TEST".to_string()], 1.0, &Config::default()).unwrap();
        for i in 0..3 {
            e.step(&at(i * 1000, 10.0)).unwrap();
        }
        // 100 ms rounds up to one bar: every bar
        assert_eq!(woke(&e), [0, 1, 2]);
        assert_eq!(e.next_due_ms(), None);
    }
}
