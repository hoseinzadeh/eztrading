//! The Options view: option chains and the option positions held, from any source.
//!
//! A chain comes either from a brokerage connection (through the generic adapter:
//! the mapping's `option_chain` request, or its strikes and one quote per contract)
//! or from the simulated account, which lists and prices contracts the way backtests
//! do (Black–Scholes; see `docs/brokers.md`). Nothing here is tied to one brokerage
//! or data provider, and nothing here places an order.
//!
//! Where the brokerage reports implied volatility and greeks they are shown as given
//! (`greeks_source: "broker"`); where it does not, they are worked out from the mid
//! price and the underlying's price (`"model"`), and the view says so.

use crate::brokers::Brokers;
use crate::live::{Cursor, Manager};
use crate::sim::PositionInfo;
use ezt_broker::options::{self, OptionQuote, OptionSymbol, Right, SimulatedOptions};
use ezt_broker::{Broker, PaperBroker};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The source name of the simulated account.
pub const SIMULATED: &str = "simulated";

/// Strikes shown on each side of the underlying's price by default.
pub const DEFAULT_STRIKES_AROUND: usize = 15;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChainRequest {
    /// `simulated`, or the name of a brokerage connection.
    #[serde(default)]
    pub source: String,
    pub symbol: String,
    /// `YYYY-MM-DD`; default: the first expiry at least a week away.
    #[serde(default)]
    pub expiry: Option<String>,
    /// The underlying's price. Default: the brokerage's quote, else the latest close from `provider`.
    #[serde(default)]
    pub spot: Option<f64>,
    /// Simulated only: the yearly volatility to price with. Default: measured from `provider`'s
    /// recent daily closes, else the simulated account's default.
    #[serde(default)]
    pub volatility: Option<f64>,
    /// A market-data provider to read the underlying's recent daily closes from.
    #[serde(default)]
    pub provider: Option<String>,
    /// Yearly interest rate for the model (default: the simulated account's).
    #[serde(default)]
    pub rate: Option<f64>,
    /// Strikes to show on each side of the price (default 15; 0 shows all).
    #[serde(default)]
    pub strikes_around: Option<usize>,
}

/// One strike of the chain: its call and its put.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub strike: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<OptionQuote>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub put: Option<OptionQuote>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Chain {
    pub source: String,
    pub symbol: String,
    pub expirations: Vec<String>,
    pub expiry: String,
    /// Days until the chosen expiry stops trading.
    pub days_left: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spot: Option<f64>,
    /// Where the spot price came from.
    pub spot_source: String,
    /// Simulated only: the volatility every contract is priced at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volatility: Option<f64>,
    pub rows: Vec<Row>,
    /// Strikes listed in all (rows may show fewer).
    pub strikes_total: usize,
    pub notes: Vec<String>,
}

fn now_days(unix: i64) -> f64 {
    unix as f64 / 86_400.0
}

/// Yearly volatility of daily closes (log returns, 252 trading days).
pub fn yearly_volatility(closes: &[f64]) -> Option<f64> {
    let rets: Vec<f64> = closes.windows(2).filter(|w| w[0] > 0.0 && w[1] > 0.0).map(|w| (w[1] / w[0]).ln()).collect();
    if rets.len() < 10 {
        return None;
    }
    let n = rets.len() as f64;
    let mean = rets.iter().sum::<f64>() / n;
    let var = rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0);
    Some((var * 252.0).sqrt()).filter(|v| v.is_finite() && *v > 0.0)
}

/// The underlying's recent daily closes from a data provider (the last ~3 months).
fn closes_from(data: &ezt_data::Registry, provider: &str, symbol: &str, now: i64) -> Result<Vec<f64>, String> {
    let size: ezt_data::BarSize = "1day".parse()?;
    let loaded = data.last_bars_cached(provider, symbol, &size, 64, now, false).map_err(|e| format!("{symbol} from {provider}: {}", e.message))?;
    Ok(loaded.bars.iter().map(|b| b.close).filter(|c| c.is_finite() && *c > 0.0).collect())
}

fn check(req: &ChainRequest) -> Result<(), String> {
    if !crate::feed::valid_symbol(&req.symbol) || options::is_option(&req.symbol) {
        return Err("give the underlying's symbol, e.g. SPY".into());
    }
    if let Some(e) = &req.expiry {
        if options::day_of(e).is_none() {
            return Err(format!("`{e}` is not a date (YYYY-MM-DD)"));
        }
    }
    if req.spot.is_some_and(|s| !(s.is_finite() && s > 0.0)) {
        return Err("the price must be above 0".into());
    }
    if req.volatility.is_some_and(|v| !(v.is_finite() && v > 0.0 && v <= 5.0)) {
        return Err("volatility is a yearly fraction between 0 and 5 (0.3 = 30%)".into());
    }
    if req.rate.is_some_and(|r| !(r.is_finite() && r.abs() < 1.0)) {
        return Err("the rate is a yearly fraction (0.04 = 4%)".into());
    }
    Ok(())
}

/// The first expiry at least a week away (or the last one listed), unless one was asked for.
fn pick_expiry(listed: &[String], asked: Option<&str>, now: f64) -> Result<String, String> {
    if let Some(a) = asked {
        let a = &a[..10];
        return listed.iter().find(|e| e.as_str() == a).cloned().ok_or_else(|| format!("no options expire on {a}"));
    }
    let after = |e: &&String| options::day_of(e).is_some_and(|d| d as f64 >= now + 7.0);
    listed.iter().find(after).or(listed.last()).cloned().ok_or_else(|| "no option expiries are listed".into())
}

/// Groups contracts by strike and keeps `around` strikes on each side of `spot`.
fn rows(chain: Vec<OptionQuote>, spot: Option<f64>, around: usize) -> (Vec<Row>, usize) {
    let mut rows: Vec<Row> = Vec::new();
    for q in chain {
        let i = match rows.iter().position(|r| (r.strike - q.strike).abs() < 1e-9) {
            Some(i) => i,
            None => {
                rows.push(Row { strike: q.strike, call: None, put: None });
                rows.len() - 1
            }
        };
        match q.right {
            Right::Call => rows[i].call = Some(q),
            Right::Put => rows[i].put = Some(q),
        }
    }
    rows.sort_by(|a, b| a.strike.total_cmp(&b.strike));
    let total = rows.len();
    if let (Some(spot), true) = (spot, around > 0 && total > 2 * around) {
        let at = rows.iter().position(|r| r.strike >= spot).unwrap_or(total);
        let lo = at.saturating_sub(around);
        let hi = (lo + 2 * around).min(total);
        let lo = hi.saturating_sub(2 * around);
        rows = rows[lo..hi].to_vec();
    }
    (rows, total)
}

/// Builds the chain the request asks for (blocking: it may call a brokerage or a data provider).
pub fn chain(brokers: &Brokers, data: &ezt_data::Registry, req: &ChainRequest, now_unix: i64) -> Result<Chain, String> {
    check(req)?;
    let symbol = req.symbol.trim().to_uppercase();
    let now = now_days(now_unix);
    let source = if req.source.trim().is_empty() { SIMULATED.to_owned() } else { req.source.trim().to_owned() };
    let provider = req.provider.as_deref().map(str::trim).filter(|p| !p.is_empty());
    let mut notes = Vec::new();
    let around = req.strikes_around.unwrap_or(DEFAULT_STRIKES_AROUND);
    let defaults = SimulatedOptions::default();
    let rate = req.rate.unwrap_or(defaults.rate);

    if source == SIMULATED {
        let closes = match provider {
            Some(p) if req.spot.is_none() || req.volatility.is_none() => closes_from(data, p, &symbol, now_unix)?,
            _ => Vec::new(),
        };
        let (spot, spot_source) = match (req.spot, closes.last()) {
            (Some(s), _) => (s, "entered".to_owned()),
            (None, Some(&c)) => (c, format!("latest daily close from {}", provider.unwrap_or_default())),
            (None, None) => return Err("give the underlying's price, or a data provider to read it from".into()),
        };
        let volatility = match (req.volatility, yearly_volatility(&closes)) {
            (Some(v), _) => v,
            (None, Some(v)) => {
                notes.push(format!("volatility {:.1}% measured from the last {} daily closes", v * 100.0, closes.len()));
                v
            }
            (None, None) => {
                notes.push(format!("volatility {:.0}% is the simulated account's default; enter one or pick a data provider to measure it", defaults.default_volatility * 100.0));
                defaults.default_volatility
            }
        };
        let mut b = PaperBroker::new(0.0, 0.0).with_options(SimulatedOptions { volatility: Some(volatility), rate, ..defaults.clone() });
        b.set_price(&symbol, spot);
        b.on_clock(now);
        let expirations = b.option_expirations(&symbol).map_err(|e| e.message)?;
        let expiry = pick_expiry(&expirations, req.expiry.as_deref(), now)?;
        let chain = b.option_chain(&symbol, &expiry).map_err(|e| e.message)?;
        notes.push("simulated listings: model prices (Black–Scholes), no bid/ask spread, no volume; the same prices a backtest trades at".into());
        let days_left = days_left(&expiry, defaults.expiry_hour_utc, now);
        let (rows, strikes_total) = rows(chain, Some(spot), around);
        return Ok(Chain { source, symbol, expirations, expiry, days_left, spot: Some(spot), spot_source, volatility: Some(volatility), rows, strikes_total, notes });
    }

    let mut b = brokers.connect(&source)?;
    let mut expirations = b.option_expirations(&symbol).map_err(|e| e.message)?;
    expirations.sort();
    expirations.dedup();
    let expiry = pick_expiry(&expirations, req.expiry.as_deref(), now)?;
    let (spot, spot_source) = match req.spot {
        Some(s) => (Some(s), "entered".to_owned()),
        None => match b.quote(&symbol) {
            Ok(q) if q.last > 0.0 => (Some(q.last), format!("{source} quote")),
            _ => match provider {
                Some(p) => match closes_from(data, p, &symbol, now_unix) {
                    Ok(c) if !c.is_empty() => (c.last().copied(), format!("latest daily close from {p}")),
                    _ => (None, String::new()),
                },
                None => (None, String::new()),
            },
        },
    };
    let mut chain = b.option_chain(&symbol, &expiry).map_err(|e| e.message)?;
    let reported = chain.iter().filter(|q| q.greeks_source == "broker").count();
    match spot {
        Some(s) => {
            for q in &mut chain {
                q.fill_model(s, now, defaults.expiry_hour_utc, rate);
            }
            if reported < chain.len() {
                notes.push(format!("{source} gave no implied volatility or greeks for {} of {} contracts: those are worked out here from the mid price (marked model)", chain.len() - reported, chain.len()));
            }
        }
        None if reported < chain.len() => notes.push("no price for the underlying, so greeks the brokerage did not give are left out".into()),
        None => {}
    }
    let days_left = days_left(&expiry, defaults.expiry_hour_utc, now);
    let (rows, strikes_total) = rows(chain, spot, around);
    Ok(Chain { source, symbol, expirations, expiry, days_left, spot, spot_source, volatility: None, rows, strikes_total, notes })
}

fn days_left(expiry: &str, hour: f64, now: f64) -> f64 {
    options::day_of(expiry).map_or(0.0, |d| (d as f64 + hour / 24.0 - now).max(0.0))
}

/// One option position, from a deployment or a brokerage account.
#[derive(Debug, Clone, Serialize)]
pub struct OptionPosition {
    pub symbol: String,
    pub underlying: String,
    pub right: Right,
    pub strike: f64,
    pub expiry: String,
    pub days_left: f64,
    /// Contracts (negative: sold).
    pub contracts: f64,
    pub contract_size: f64,
    /// Per share.
    pub avg_cost: f64,
    pub last_price: f64,
    pub value: f64,
    pub unrealized_pnl: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_price: Option<f64>,
}

fn from_engine(p: &PositionInfo) -> Option<OptionPosition> {
    let c = p.contract.as_ref()?;
    Some(OptionPosition {
        symbol: p.symbol.clone(),
        underlying: c.underlying.clone(),
        right: c.right,
        strike: c.strike,
        expiry: c.expiry.clone(),
        days_left: c.days_left,
        contracts: p.shares,
        contract_size: c.contract_size,
        avg_cost: p.avg_cost,
        last_price: p.last_price,
        value: p.value,
        unrealized_pnl: p.unrealized_pnl,
        underlying_price: c.underlying_price,
    })
}

/// Option positions held by every deployment, and by the brokerage connection `source` when one is named.
pub fn positions(live: &Manager, brokers: &Brokers, source: Option<&str>, now_unix: i64) -> Value {
    let mut deployments = Vec::new();
    for s in live.list() {
        let Ok(dep) = live.get(&s.id) else { continue };
        let detail = dep.detail(&Cursor { tail: Some(1), trades_from: Some(usize::MAX), ..Cursor::default() });
        let held: Vec<OptionPosition> = detail.positions.iter().filter_map(from_engine).collect();
        if held.is_empty() {
            continue;
        }
        deployments.push(json!({ "id": s.id, "name": s.name, "status": s.status, "execution": s.execution, "positions": held }));
    }
    let account = source.filter(|s| !s.is_empty() && *s != SIMULATED).map(|name| match account_positions(brokers, name, now_unix) {
        Ok(p) => json!({ "name": name, "positions": p }),
        Err(e) => json!({ "name": name, "error": e }),
    });
    json!({ "deployments": deployments, "account": account })
}

/// The option positions in a brokerage account, valued at the brokerage's quotes.
fn account_positions(brokers: &Brokers, name: &str, now_unix: i64) -> Result<Vec<OptionPosition>, String> {
    let mut b = brokers.connect(name)?;
    let now = now_days(now_unix);
    let hour = SimulatedOptions::default().expiry_hour_utc;
    let mut out = Vec::new();
    for p in b.positions().map_err(|e| e.message)? {
        let Some(o) = OptionSymbol::parse(&p.symbol) else { continue };
        let quote = b.quote(&p.symbol).ok();
        let size = quote.as_ref().map_or(options::CONTRACT_SIZE, |q| q.multiplier());
        let last = quote.as_ref().map(|q| if q.bid > 0.0 && q.ask >= q.bid { (q.bid + q.ask) / 2.0 } else { q.last }).unwrap_or(p.avg_cost);
        let underlying_price = b.quote(&o.root).ok().map(|q| q.last).filter(|x| *x > 0.0);
        out.push(OptionPosition {
            symbol: p.symbol.clone(),
            days_left: days_left(&o.expiry, hour, now),
            underlying: o.root,
            right: o.right,
            strike: o.strike,
            expiry: o.expiry,
            contracts: p.qty,
            contract_size: size,
            avg_cost: p.avg_cost,
            last_price: last,
            value: p.qty * last * size,
            unrealized_pnl: (last - p.avg_cost) * p.qty * size,
            underlying_price,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unix(date: &str) -> i64 {
        options::day_of(date).unwrap() * 86_400 + 15 * 3600
    }

    fn brokers() -> Brokers {
        let dir = std::env::temp_dir().join(format!("ezt-options-view-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = crate::settings::Settings::open(&dir, std::sync::Arc::new(|_: &str| None)).unwrap();
        Brokers::from_process_env(&dir, settings, false)
    }

    fn no_data() -> ezt_data::Registry {
        ezt_data::Registry::new(ezt_data::MemoryConfig::new(), ezt_data::Keys::new(std::sync::Arc::new(|_| None)))
    }

    #[test]
    fn a_simulated_chain_is_priced_around_the_price_with_greeks() {
        let req = ChainRequest { symbol: "acme".into(), spot: Some(100.0), volatility: Some(0.25), ..Default::default() };
        let data = no_data();
        let c = chain(&brokers(), &data, &req, unix("2024-03-04")).unwrap();
        assert_eq!((c.symbol.as_str(), c.source.as_str(), c.volatility), ("ACME", SIMULATED, Some(0.25)));
        assert!(c.days_left >= 7.0, "the default expiry is at least a week away: {}", c.days_left);
        assert_eq!(c.rows.len(), 2 * DEFAULT_STRIKES_AROUND);
        assert!(c.strikes_total > c.rows.len());
        assert!(c.rows.first().unwrap().strike < 100.0 && c.rows.last().unwrap().strike > 100.0);
        let atm = c.rows.iter().find(|r| r.strike == 100.0).unwrap();
        let (call, put) = (atm.call.as_ref().unwrap(), atm.put.as_ref().unwrap());
        assert_eq!((call.iv, call.greeks_source.as_str()), (Some(0.25), "model"));
        assert!(call.greeks.unwrap().delta > 0.45 && put.greeks.unwrap().delta < -0.4);
        // A later expiry asked for by date; one that is not listed is refused.
        let later = c.expirations[c.expirations.len() / 2].clone();
        let c2 = chain(&brokers(), &data, &ChainRequest { expiry: Some(later.clone()), ..req.clone() }, unix("2024-03-04")).unwrap();
        assert_eq!(c2.expiry, later);
        assert!(chain(&brokers(), &data, &ChainRequest { expiry: Some("2024-03-05".into()), ..req.clone() }, unix("2024-03-04")).is_err());
        // Without a price there is nothing to price.
        assert!(chain(&brokers(), &data, &ChainRequest { spot: None, ..req.clone() }, unix("2024-03-04")).unwrap_err().contains("price"));
        assert!(chain(&brokers(), &data, &ChainRequest { symbol: "ACME240119C00100000".into(), ..req }, unix("2024-03-04")).is_err());
    }

    #[test]
    fn rows_keep_the_strikes_nearest_the_price() {
        let mk = |strike: f64, right| OptionQuote::from_quote(&OptionSymbol { root: "X".into(), expiry: "2024-01-19".into(), right, strike }, &ezt_broker::Quote::new("X", 1.0, 1.0, 1.0));
        let chain: Vec<OptionQuote> = (1..=20).flat_map(|k| [mk(k as f64, Right::Call), mk(k as f64, Right::Put)]).collect();
        let (r, total) = rows(chain.clone(), Some(10.5), 3);
        assert_eq!(total, 20);
        assert_eq!(r.iter().map(|r| r.strike).collect::<Vec<_>>(), [8.0, 9.0, 10.0, 11.0, 12.0, 13.0]);
        assert!(r.iter().all(|r| r.call.is_some() && r.put.is_some()));
        let (edge, _) = rows(chain.clone(), Some(1.0), 3);
        assert_eq!(edge.first().unwrap().strike, 1.0);
        assert_eq!(edge.len(), 6);
        assert_eq!(rows(chain, None, 3).0.len(), 20, "no price: every strike");
    }

    #[test]
    fn volatility_is_measured_from_daily_closes() {
        assert!(yearly_volatility(&[100.0, 101.0]).is_none());
        let closes: Vec<f64> = (0..40).map(|i| 100.0 * if i % 2 == 0 { 1.0 } else { 1.01 }).collect();
        let v = yearly_volatility(&closes).unwrap();
        assert!((v - 0.01 * 252f64.sqrt()).abs() < 0.01, "{v}");
    }
}
