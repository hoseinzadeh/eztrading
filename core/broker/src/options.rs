//! Listed options: OCC symbols, contract size and multi-leg orders.
//!
//! An option is traded under its OCC symbol, for example `AAPL250117C00150000`:
//! the root (`AAPL`), the expiry as `YYMMDD`, `C` or `P`, and the strike times
//! 1000 in eight digits. Every other symbol is treated as a share.
//!
//! A single option is ordered like a share ([`OrderRequest`] with the OCC symbol;
//! the adapter works out whether the order opens or closes a position). Spreads
//! go through [`Broker::place_multileg`] so all legs are filled together or not at all.

use crate::*;
use serde::{Deserialize, Serialize};

/// Shares per standard US equity option contract: the default of
/// [`SimulatedOptions::contract_size`], and what brokerage adapters assume until
/// the brokerage reports a contract's own size.
pub const CONTRACT_SIZE: f64 = 100.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Right {
    Call,
    Put,
}

/// A parsed OCC option symbol.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionSymbol {
    /// The underlying's root, e.g. `AAPL` or `SPXW`.
    pub root: String,
    /// `YYYY-MM-DD`.
    pub expiry: String,
    pub right: Right,
    pub strike: f64,
}

impl OptionSymbol {
    /// The OCC symbol: root, `YYMMDD`, `C`/`P`, strike × 1000 in eight digits.
    pub fn occ(&self) -> String {
        let (y, m, d) = (&self.expiry[2..4], &self.expiry[5..7], &self.expiry[8..10]);
        let cp = if self.right == Right::Call { 'C' } else { 'P' };
        format!("{}{y}{m}{d}{cp}{:08}", self.root, (self.strike * 1000.0).round() as u64)
    }

    /// When the contract stops trading, in days since 1970-01-01 (UTC): the
    /// expiry date's 4 pm New York close, taken as 21:00 UTC.
    pub fn expires_at(&self) -> f64 {
        day_of(&self.expiry).map_or(0.0, |d| d as f64 + EXPIRY_HOUR_UTC / 24.0)
    }

    /// What the contract is worth at expiry with the underlying at `spot`.
    pub fn intrinsic(&self, spot: f64) -> f64 {
        match self.right {
            Right::Call => (spot - self.strike).max(0.0),
            Right::Put => (self.strike - spot).max(0.0),
        }
    }

    /// Parses `ROOT` + `YYMMDD` + `C|P` + 8-digit strike (x1000). Spaces padding the
    /// root (the 21-character OSI form) are accepted.
    pub fn parse(s: &str) -> Option<OptionSymbol> {
        let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.len() < 16 || !compact.is_ascii() {
            return None;
        }
        let (root, tail) = compact.split_at(compact.len() - 15);
        if root.is_empty() || root.len() > 6 || !root.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) || !root.starts_with(|c: char| c.is_ascii_uppercase()) {
            return None;
        }
        let (date, rest) = tail.split_at(6);
        let (cp, strike) = rest.split_at(1);
        if !date.chars().all(|c| c.is_ascii_digit()) || !strike.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let (yy, mm, dd): (u32, u32, u32) = (date[0..2].parse().ok()?, date[2..4].parse().ok()?, date[4..6].parse().ok()?);
        if !(1..=12).contains(&mm) || !(1..=31).contains(&dd) {
            return None;
        }
        let right = match cp {
            "C" => Right::Call,
            "P" => Right::Put,
            _ => return None,
        };
        let strike = strike.parse::<u64>().ok()? as f64 / 1000.0;
        Some(OptionSymbol { root: root.to_owned(), expiry: format!("20{yy:02}-{mm:02}-{dd:02}"), right, strike })
    }
}

pub fn is_option(symbol: &str) -> bool {
    OptionSymbol::parse(symbol).is_some()
}

/// How many units of the underlying one unit of `symbol` stands for (100 for an option).
pub fn multiplier(symbol: &str) -> f64 {
    if is_option(symbol) {
        CONTRACT_SIZE
    } else {
        1.0
    }
}

/// The underlying of an option, or the symbol itself for a share.
pub fn underlying(symbol: &str) -> String {
    OptionSymbol::parse(symbol).map_or_else(|| symbol.to_owned(), |o| o.root)
}

/// One leg of a multi-leg option order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Leg {
    /// OCC option symbol.
    pub symbol: String,
    pub side: Side,
    /// Contracts (whole numbers), per spread.
    pub qty: f64,
    /// Average fill price of this leg, per share, when the brokerage reports it (0 otherwise).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub price: f64,
}

impl Leg {
    pub fn new(symbol: impl Into<String>, side: Side, qty: f64) -> Leg {
        Leg { symbol: symbol.into(), side, qty, price: 0.0 }
    }
}

fn is_zero(x: &f64) -> bool {
    *x == 0.0
}

/// The net price of a multi-leg order.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum NetPrice {
    Market,
    /// Pay at most `price` per spread.
    Debit { price: f64 },
    /// Receive at least `price` per spread.
    Credit { price: f64 },
    /// Done for a net price of zero.
    Even,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultiLegRequest {
    /// The legs' common underlying, e.g. `SPY`.
    pub underlying: String,
    pub legs: Vec<Leg>,
    pub price: NetPrice,
    #[serde(default)]
    pub tif: Tif,
    /// Chosen by the caller; a broker must treat a repeated id as the same order.
    pub client_id: String,
}

impl MultiLegRequest {
    /// Shape checks every broker shares: 2 to 4 option legs on one underlying, whole positive quantities, a sane price.
    pub fn validate(&self) -> Result<()> {
        if !(2..=4).contains(&self.legs.len()) {
            return Err(BrokerError::rejected(format!("a multi-leg order needs 2 to 4 legs, not {}", self.legs.len())));
        }
        for leg in &self.legs {
            let Some(o) = OptionSymbol::parse(&leg.symbol) else {
                return Err(BrokerError::rejected(format!("`{}` is not an option symbol (OCC format, e.g. SPY250117C00500000)", leg.symbol)));
            };
            if !same_underlying(&o.root, &self.underlying) {
                return Err(BrokerError::rejected(format!("leg `{}` is not on `{}`", leg.symbol, self.underlying)));
            }
            if !(leg.qty.is_finite() && leg.qty >= 1.0 && leg.qty.fract() == 0.0) {
                return Err(BrokerError::rejected(format!("leg `{}` needs a whole number of contracts, not {}", leg.symbol, leg.qty)));
            }
        }
        for (i, a) in self.legs.iter().enumerate() {
            if self.legs[i + 1..].iter().any(|b| b.symbol == a.symbol) {
                return Err(BrokerError::rejected(format!("`{}` appears in two legs", a.symbol)));
            }
        }
        match self.price {
            NetPrice::Debit { price } | NetPrice::Credit { price } if !(price.is_finite() && price > 0.0) => {
                Err(BrokerError::rejected(format!("invalid net price {price}")))
            }
            _ => Ok(()),
        }
    }
}

/// Weekly and other non-standard roots (`SPXW` for `SPX`) still belong to their underlying.
fn same_underlying(root: &str, underlying: &str) -> bool {
    root == underlying || (root.len() == underlying.len() + 1 && root.starts_with(underlying) && root.ends_with('W'))
}

// ---- dates -------------------------------------------------------------------

/// Expiring US equity options stop trading at 4 pm New York time, taken as 21:00 UTC
/// (the default of [`SimulatedOptions::expiry_hour_utc`]).
pub const EXPIRY_HOUR_UTC: f64 = 21.0;

/// Days since 1970-01-01 of a civil date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day number (days since 1970-01-01).
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `YYYY-MM-DD` of a day number.
pub fn date_of(day: i64) -> String {
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The day number of `YYYY-MM-DD` (anything after the date is ignored).
pub fn day_of(date: &str) -> Option<i64> {
    let b = date.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, m, d): (i64, i64, i64) = (date[0..4].parse().ok()?, date[5..7].parse().ok()?, date[8..10].parse().ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

/// A point in time from a bar label such as `2024-03-15`, `2024-03-15T14:30:00Z` or
/// `2024-03-15 14:30`, in days since 1970-01-01 (UTC). `None` if it is not a date.
pub fn time_of(label: &str) -> Option<f64> {
    let day = day_of(label)? as f64;
    let rest = label[10..].trim_start_matches(['T', ' ']);
    let mut parts = rest.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty());
    let hh: f64 = parts.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
    let mm: f64 = parts.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
    let ss: f64 = parts.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
    Some(day + (hh * 3600.0 + mm * 60.0 + ss) / 86_400.0)
}

/// `YYYY-MM-DDTHH:MM:SSZ` of a time in days since 1970-01-01 (UTC).
pub fn date_time_of(t: f64) -> String {
    let day = t.floor();
    let secs = ((t - day) * 86_400.0).round() as i64;
    let (day, secs) = if secs >= 86_400 { (day as i64 + 1, 0) } else { (day as i64, secs) };
    format!("{}T{:02}:{:02}:{:02}Z", date_of(day), secs / 3600, secs % 3600 / 60, secs % 60)
}

/// When a contract stops trading, from what a brokerage reports: a date and time
/// (`2025-01-17T21:00:00Z`, `2025-01-17 16:00:00-05:00`...), in days since 1970-01-01
/// (UTC). `None` for a bare date, which does not say the time, or for anything else.
pub fn expiry_time(reported: &str) -> Option<f64> {
    let s = reported.trim();
    if s.len() < 16 || day_of(s).is_none() {
        return None;
    }
    let rest = &s[10..];
    if !rest.starts_with(['T', ' ']) {
        return None;
    }
    let rest = &rest[1..];
    // Split off a `Z` or `+HH:MM` / `-HH:MM` offset.
    let (clock, offset_min) = if let Some(c) = rest.strip_suffix(['Z', 'z']) {
        (c, 0.0)
    } else if let Some(i) = rest.rfind(['+', '-']).filter(|i| *i >= 5) {
        let (c, off) = rest.split_at(i);
        let sign = if off.starts_with('-') { -1.0 } else { 1.0 };
        let digits: String = off[1..].chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.len() != 4 {
            return None;
        }
        let (h, m): (f64, f64) = (digits[..2].parse().ok()?, digits[2..].parse().ok()?);
        (c, sign * (h * 60.0 + m))
    } else {
        (rest, 0.0)
    };
    let mut parts = clock.split([':', '.']);
    let hh: f64 = parts.next()?.parse().ok()?;
    let mm: f64 = parts.next()?.parse().ok()?;
    let ss: f64 = parts.next().map_or(Some(0.0), |x| x.parse().ok())?;
    if !(0.0..24.0).contains(&hh) || !(0.0..60.0).contains(&mm) || !(0.0..61.0).contains(&ss) {
        return None;
    }
    Some(day_of(s)? as f64 + (hh * 3600.0 + mm * 60.0 + ss - offset_min * 60.0) / 86_400.0)
}

// ---- choosing a contract ---------------------------------------------------------

/// Picks a listed contract: the first expiry on or after `target_day` (the last one
/// if all are earlier) and, among `strikes`, the one nearest `strike` (the lower on a tie).
pub fn choose(root: &str, right: Right, strike: f64, target_day: i64, expirations: &[String], strikes_of: &mut dyn FnMut(&str) -> Result<Vec<f64>>) -> Result<OptionSymbol> {
    let mut dated: Vec<(i64, &String)> = expirations.iter().filter_map(|e| day_of(e).map(|d| (d, e))).collect();
    dated.sort();
    let Some(&(_, expiry)) = dated.iter().find(|(d, _)| *d >= target_day).or(dated.last()) else {
        return Err(BrokerError::rejected(format!("no option expirations are listed for `{root}`")));
    };
    let mut listed = strikes_of(expiry)?;
    listed.retain(|k| k.is_finite() && *k > 0.0);
    listed.sort_by(f64::total_cmp);
    let Some(best) = listed.iter().copied().min_by(|a, b| (a - strike).abs().total_cmp(&(b - strike).abs())) else {
        return Err(BrokerError::rejected(format!("no strikes are listed for `{root}` expiring {expiry}")));
    };
    Ok(OptionSymbol { root: root.to_owned(), expiry: expiry.clone(), right, strike: best })
}

// ---- simulated listings and prices ------------------------------------------------

/// How a simulated account lists, prices and settles options. Nothing here is fixed:
/// every field has a default (US equity options) and a backtest's or deployment's
/// config can change any of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SimulatedOptions {
    /// Shares one contract stands for.
    pub contract_size: f64,
    /// Hour (UTC, may be fractional) on the expiry date when contracts stop trading and settle.
    pub expiry_hour_utc: f64,
    /// Weekdays that have an expiry: 1 = Monday ... 7 = Sunday.
    pub expiry_weekdays: Vec<u8>,
    /// How many days ahead expiries are listed.
    pub listing_days: i64,
    /// Strikes are listed from `strike_range[0]` to `strike_range[1]` times the underlying's price.
    pub strike_range: [f64; 2],
    /// Strike spacing by price: `[up_to_price, step]` pairs in rising order; prices above the
    /// last bound use the last step.
    pub strike_steps: Vec<[f64; 2]>,
    /// A fixed yearly volatility (0.3 = 30%). Unset: measured from the underlying's recent closes.
    pub volatility: Option<f64>,
    /// Volatility used until enough closes have been seen to measure one.
    pub default_volatility: f64,
    /// How many recent closes the measured volatility uses.
    pub volatility_window: usize,
    /// The fewest returns needed before the measured volatility is used.
    pub min_returns: usize,
    /// Yearly risk-free interest rate used in pricing.
    pub rate: f64,
}

impl Default for SimulatedOptions {
    fn default() -> Self {
        Self {
            contract_size: CONTRACT_SIZE,
            expiry_hour_utc: EXPIRY_HOUR_UTC,
            expiry_weekdays: vec![5],
            listing_days: 730,
            strike_range: [0.5, 2.0],
            strike_steps: vec![[25.0, 0.5], [200.0, 1.0], [1000.0, 5.0], [1_000_000.0, 10.0]],
            volatility: None,
            default_volatility: 0.30,
            volatility_window: 30,
            min_returns: 10,
            rate: 0.04,
        }
    }
}

impl SimulatedOptions {
    /// Checks the settings, naming the first one that cannot work.
    pub fn validate(&self) -> std::result::Result<(), String> {
        let ok = |c: bool, what: &str| if c { Ok(()) } else { Err(what.to_owned()) };
        ok(self.contract_size.is_finite() && self.contract_size > 0.0, "options.contract_size must be positive")?;
        ok((0.0..=24.0).contains(&self.expiry_hour_utc), "options.expiry_hour_utc must be between 0 and 24")?;
        ok(!self.expiry_weekdays.is_empty() && self.expiry_weekdays.iter().all(|d| (1..=7).contains(d)), "options.expiry_weekdays must list days from 1 (Monday) to 7 (Sunday)")?;
        ok((1..=3650).contains(&self.listing_days), "options.listing_days must be between 1 and 3650")?;
        let [lo, hi] = self.strike_range;
        ok(lo.is_finite() && hi.is_finite() && lo > 0.0 && hi >= 1.0 && lo <= 1.0, "options.strike_range must be [low, high] with 0 < low <= 1 <= high")?;
        ok(
            !self.strike_steps.is_empty()
                && self.strike_steps.iter().all(|[b, s]| b.is_finite() && s.is_finite() && *b > 0.0 && *s > 0.0)
                && self.strike_steps.windows(2).all(|w| w[0][0] < w[1][0]),
            "options.strike_steps must be [price, step] pairs with positive values and rising prices",
        )?;
        ok(self.volatility.map_or(true, |v| v.is_finite() && v > 0.0 && v <= 5.0), "options.volatility must be above 0 and at most 5")?;
        ok(self.default_volatility.is_finite() && self.default_volatility > 0.0 && self.default_volatility <= 5.0, "options.default_volatility must be above 0 and at most 5")?;
        ok(self.min_returns >= 2 && self.volatility_window > self.min_returns, "options.volatility_window must be larger than options.min_returns, which must be at least 2")?;
        ok(self.rate.is_finite() && self.rate.abs() <= 1.0, "options.rate must be between -1 and 1")?;
        Ok(())
    }

    /// Shares per unit of `symbol`: the contract size for an option, 1 for anything else.
    pub fn multiplier(&self, symbol: &str) -> f64 {
        if is_option(symbol) {
            self.contract_size
        } else {
            1.0
        }
    }

    /// When `o` stops trading and settles, in days since 1970-01-01 (UTC).
    pub fn expires_at(&self, o: &OptionSymbol) -> f64 {
        day_of(&o.expiry).map_or(0.0, |d| d as f64 + self.expiry_hour_utc / 24.0)
    }

    /// Expiries listed at time `now`: every expiry weekday from today (until its own
    /// close) for `listing_days`.
    pub fn expirations(&self, now: f64) -> Vec<String> {
        let today = (now - self.expiry_hour_utc / 24.0).ceil() as i64;
        // 1970-01-01 was a Thursday (weekday 4).
        let weekday = |d: i64| ((d + 3).rem_euclid(7) + 1) as u8;
        (today..=today + self.listing_days).filter(|d| self.expiry_weekdays.contains(&weekday(*d))).map(date_of).collect()
    }

    /// Strike spacing for an underlying trading at `spot`.
    pub fn strike_step(&self, spot: f64) -> f64 {
        self.strike_steps.iter().find(|[bound, _]| spot < *bound).or(self.strike_steps.last()).map_or(1.0, |p| p[1])
    }

    /// Strikes listed for an underlying trading at `spot`.
    pub fn strikes(&self, spot: f64) -> Vec<f64> {
        if !(spot.is_finite() && spot > 0.0) {
            return Vec::new();
        }
        let step = self.strike_step(spot);
        let lo = ((spot * self.strike_range[0]) / step).ceil().max(1.0) as i64;
        let hi = ((spot * self.strike_range[1]) / step).floor() as i64;
        (lo..=hi).map(|i| (i as f64 * step * 1000.0).round() / 1000.0).collect()
    }
}

/// Standard normal cumulative distribution (Abramowitz & Stegun 26.2.17, error < 7.5e-8).
fn norm_cdf(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.231_641_9 * x.abs());
    let poly = t * (0.319_381_530 + t * (-0.356_563_782 + t * (1.781_477_937 + t * (-1.821_255_978 + t * 1.330_274_429))));
    let tail = (-x * x / 2.0).exp() / (2.0 * std::f64::consts::PI).sqrt() * poly;
    if x >= 0.0 {
        1.0 - tail
    } else {
        tail
    }
}

/// Black–Scholes value of a European option, per share. `years` to expiry,
/// annual `vol` and `rate`. At or past expiry it is the intrinsic value.
/// Simulated accounts use it; it ignores dividends and early exercise.
pub fn model_price(right: Right, spot: f64, strike: f64, years: f64, vol: f64, rate: f64) -> f64 {
    let intrinsic = match right {
        Right::Call => (spot - strike).max(0.0),
        Right::Put => (strike - spot).max(0.0),
    };
    if !(years > 0.0 && vol > 0.0 && spot > 0.0 && strike > 0.0) {
        return intrinsic;
    }
    let sd = vol * years.sqrt();
    let d1 = ((spot / strike).ln() + (rate + vol * vol / 2.0) * years) / sd;
    let d2 = d1 - sd;
    let disc = strike * (-rate * years).exp();
    let v = match right {
        Right::Call => spot * norm_cdf(d1) - disc * norm_cdf(d2),
        Right::Put => disc * norm_cdf(-d2) - spot * norm_cdf(-d1),
    };
    v.max(0.0)
}

/// Standard normal density.
fn norm_pdf(x: f64) -> f64 {
    (-x * x / 2.0).exp() / (2.0 * std::f64::consts::PI).sqrt()
}

/// How an option's model value moves, per share: `delta` per 1 of the underlying,
/// `gamma` per 1 of the underlying squared, `theta` per calendar day and `vega` per
/// one point (0.01) of yearly volatility. The same units brokerages usually report.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Greeks {
    pub delta: f64,
    pub gamma: f64,
    pub theta: f64,
    pub vega: f64,
}

/// Black–Scholes greeks of a European option (see [`model_price`] for the inputs).
/// `None` at or past expiry, or when an input is not positive.
pub fn model_greeks(right: Right, spot: f64, strike: f64, years: f64, vol: f64, rate: f64) -> Option<Greeks> {
    if !(years > 0.0 && vol > 0.0 && spot > 0.0 && strike > 0.0) {
        return None;
    }
    let sd = vol * years.sqrt();
    let d1 = ((spot / strike).ln() + (rate + vol * vol / 2.0) * years) / sd;
    let d2 = d1 - sd;
    let disc = strike * (-rate * years).exp();
    let decay = -spot * norm_pdf(d1) * vol / (2.0 * years.sqrt());
    let (delta, theta_year) = match right {
        Right::Call => (norm_cdf(d1), decay - rate * disc * norm_cdf(d2)),
        Right::Put => (norm_cdf(d1) - 1.0, decay + rate * disc * norm_cdf(-d2)),
    };
    Some(Greeks { delta, gamma: norm_pdf(d1) / (spot * sd), theta: theta_year / 365.0, vega: spot * norm_pdf(d1) * years.sqrt() / 100.0 })
}

/// The yearly volatility at which [`model_price`] equals `price` (per share), found by
/// bisection between 0.1% and 500%. `None` when no volatility gives that price: at or
/// past expiry, or a price below the option's discounted intrinsic value or above its ceiling.
pub fn implied_vol(right: Right, price: f64, spot: f64, strike: f64, years: f64, rate: f64) -> Option<f64> {
    if !(price > 0.0 && years > 0.0 && spot > 0.0 && strike > 0.0) {
        return None;
    }
    let (mut lo, mut hi) = (0.001, 5.0);
    let (at_lo, at_hi) = (model_price(right, spot, strike, years, lo, rate), model_price(right, spot, strike, years, hi, rate));
    if price < at_lo - 1e-9 || price > at_hi + 1e-9 {
        return None;
    }
    for _ in 0..100 {
        let mid = (lo + hi) / 2.0;
        if model_price(right, spot, strike, years, mid, rate) < price {
            lo = mid;
        } else {
            hi = mid;
        }
        if hi - lo < 1e-6 {
            break;
        }
    }
    Some((lo + hi) / 2.0)
}

/// One contract in an option chain, as a brokerage (or the simulated account) quotes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionQuote {
    /// OCC symbol, the one the order calls take.
    pub symbol: String,
    pub underlying: String,
    /// `YYYY-MM-DD`.
    pub expiry: String,
    pub right: Right,
    pub strike: f64,
    /// Per share; 0 when there is none.
    pub bid: f64,
    pub ask: f64,
    pub last: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_interest: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_size: Option<f64>,
    /// Implied yearly volatility (0.25 = 25%).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iv: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub greeks: Option<Greeks>,
    /// Where `iv` and `greeks` come from: `broker` (the brokerage reported them) or
    /// `model` (worked out here with Black–Scholes); empty when there are none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub greeks_source: String,
}

impl OptionQuote {
    /// A chain row from a contract and an ordinary quote (no volume, volatility or greeks).
    pub fn from_quote(o: &OptionSymbol, q: &Quote) -> OptionQuote {
        OptionQuote {
            symbol: o.occ(),
            underlying: o.root.clone(),
            expiry: o.expiry.clone(),
            right: o.right,
            strike: o.strike,
            bid: q.bid,
            ask: q.ask,
            last: q.last,
            volume: None,
            open_interest: None,
            contract_size: q.contract_size,
            iv: None,
            greeks: None,
            greeks_source: String::new(),
        }
    }

    /// The middle of bid and ask when both are there, else the last trade.
    pub fn mid(&self) -> f64 {
        if self.bid > 0.0 && self.ask >= self.bid {
            (self.bid + self.ask) / 2.0
        } else {
            self.last
        }
    }

    /// Fills in what the brokerage left out: the implied volatility from the mid price,
    /// then the greeks at that volatility (marked `model`). `spot` is the underlying's
    /// price, `now` the time in days since 1970-01-01 (UTC). Anything the brokerage
    /// reported is kept.
    pub fn fill_model(&mut self, spot: f64, now: f64, expiry_hour_utc: f64, rate: f64) {
        if self.iv.is_some() && self.greeks.is_some() {
            return;
        }
        let Some(day) = day_of(&self.expiry) else { return };
        let years = (day as f64 + expiry_hour_utc / 24.0 - now) / 365.25;
        let iv = self.iv.or_else(|| implied_vol(self.right, self.mid(), spot, self.strike, years, rate));
        let greeks = self.greeks.or_else(|| iv.and_then(|v| model_greeks(self.right, spot, self.strike, years, v, rate)));
        if (iv.is_some() && self.iv.is_none()) || (greeks.is_some() && self.greeks.is_none()) {
            self.greeks_source = "model".into();
        }
        self.iv = iv;
        self.greeks = greeks;
    }
}

/// An option chain built one contract at a time: the listed strikes, then a quote for
/// the call and the put at each. For brokerages with no chain request of their own.
/// Contracts the brokerage has no quote for are left out.
pub fn chain_from_quotes<B: Broker + ?Sized>(b: &mut B, underlying: &str, expiry: &str) -> Result<Vec<OptionQuote>> {
    let strikes = b.option_strikes(underlying, expiry)?;
    let mut out = Vec::with_capacity(strikes.len() * 2);
    for strike in strikes {
        for right in [Right::Call, Right::Put] {
            let o = OptionSymbol { root: underlying.to_owned(), expiry: expiry[..10.min(expiry.len())].to_owned(), right, strike };
            match b.quote(&o.occ()) {
                Ok(q) => out.push(OptionQuote::from_quote(&o, &q)),
                Err(e) if e.kind == ErrorKind::Rejected => continue,
                // A contract nobody is bidding, offering or trading has no price: leave it out
                // rather than fail the whole chain. Outages and refusals still fail it.
                Err(e) if e.kind == ErrorKind::Unavailable && e.message.contains("no price for") => continue,
                Err(e) => return Err(e),
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {

    #[test]
    fn greeks_and_implied_volatility_agree_with_the_model() {
        let (s, k, t, v, r) = (100.0, 105.0, 0.25, 0.3, 0.04);
        let price = model_price(Right::Call, s, k, t, v, r);
        let iv = implied_vol(Right::Call, price, s, k, t, r).unwrap();
        assert!((iv - v).abs() < 1e-4, "{iv}");
        let g = model_greeks(Right::Call, s, k, t, v, r).unwrap();
        // Delta and vega against finite differences of the price.
        let h = 0.01;
        let fd_delta = (model_price(Right::Call, s + h, k, t, v, r) - model_price(Right::Call, s - h, k, t, v, r)) / (2.0 * h);
        assert!((g.delta - fd_delta).abs() < 1e-4, "{} {fd_delta}", g.delta);
        let fd_vega = model_price(Right::Call, s, k, t, v + 0.005, r) - model_price(Right::Call, s, k, t, v - 0.005, r);
        assert!((g.vega - fd_vega).abs() < 1e-4, "{} {fd_vega}", g.vega);
        let fd_theta = model_price(Right::Call, s, k, t - 1.0 / 365.0, v, r) - price;
        assert!((g.theta - fd_theta).abs() < 2e-3, "{} {fd_theta}", g.theta);
        let p = model_greeks(Right::Put, s, k, t, v, r).unwrap();
        assert!((g.delta - p.delta - 1.0).abs() < 1e-9 && (g.gamma - p.gamma).abs() < 1e-12);
        assert!(model_greeks(Right::Call, s, k, 0.0, v, r).is_none());
        // A price under the intrinsic value has no volatility.
        assert!(implied_vol(Right::Put, 1.0, 90.0, 100.0, 0.1, r).is_none());
    }

    #[test]
    fn chain_rows_get_model_greeks_only_where_the_brokerage_gave_none() {
        let o = OptionSymbol::parse("ACME240119C00100000").unwrap();
        let now = day_of("2023-12-20").unwrap() as f64;
        let years = (o.expires_at() - now) / 365.25;
        let p = model_price(Right::Call, 100.0, 100.0, years, 0.4, 0.04);
        let mut q = OptionQuote::from_quote(&o, &Quote::new(o.occ(), p - 0.05, p + 0.05, p));
        q.fill_model(100.0, now, EXPIRY_HOUR_UTC, 0.04);
        assert_eq!(q.greeks_source, "model");
        assert!((q.iv.unwrap() - 0.4).abs() < 1e-3);
        assert!((q.greeks.unwrap().delta - 0.53).abs() < 0.05);
        let mut reported = OptionQuote { iv: Some(0.2), greeks: Some(Greeks { delta: 0.5, ..Default::default() }), greeks_source: "broker".into(), ..q.clone() };
        reported.fill_model(100.0, now, EXPIRY_HOUR_UTC, 0.04);
        assert_eq!((reported.iv, reported.greeks_source.as_str()), (Some(0.2), "broker"));
    }

    #[test]
    fn reported_expiry_times_need_a_time_and_honour_offsets() {
        let d = days_from_civil(2025, 1, 17) as f64;
        assert_eq!(expiry_time("2025-01-17"), None, "a bare date does not say the time");
        assert_eq!(expiry_time("2025-01-17T21:00:00Z"), Some(d + 21.0 / 24.0));
        assert_eq!(expiry_time("2025-01-17 16:00:00-05:00"), Some(d + 21.0 / 24.0));
        assert_eq!(expiry_time("2025-01-17T09:30+0000"), Some(d + 9.5 / 24.0));
        assert_eq!(expiry_time("2025-01-17T25:00:00Z"), None);
        assert_eq!(expiry_time("soon"), None);
        assert_eq!(date_time_of(d + 21.0 / 24.0), "2025-01-17T21:00:00Z");
        assert!((expiry_time(&date_time_of(d + 0.3)).unwrap() - (d + 0.3)).abs() < 1e-6);
    }

    use super::*;

    #[test]
    fn occ_symbols_parse_and_everything_else_is_a_share() {
        let o = OptionSymbol::parse("AAPL250117C00150000").unwrap();
        assert_eq!((o.root.as_str(), o.expiry.as_str(), o.right, o.strike), ("AAPL", "2025-01-17", Right::Call, 150.0));
        let p = OptionSymbol::parse("SPY   251219P00412500").unwrap();
        assert_eq!((p.root.as_str(), p.right, p.strike), ("SPY", Right::Put, 412.5));
        for share in ["AAPL", "BRK.B", "", "AAPL250117X00150000", "AAPL251317C00150000", "aapl250117C00150000"] {
            assert!(!is_option(share), "{share}");
        }
        assert_eq!(multiplier("AAPL250117C00150000"), 100.0);
        assert_eq!(multiplier("AAPL"), 1.0);
        assert_eq!(underlying("SPXW250117P05000000"), "SPXW");
    }

    fn spread() -> MultiLegRequest {
        MultiLegRequest {
            underlying: "SPY".into(),
            legs: vec![
                Leg::new("SPY250117C00500000", Side::Buy, 1.0),
                Leg::new("SPY250117C00510000", Side::Sell, 1.0),
            ],
            price: NetPrice::Debit { price: 2.5 },
            tif: Tif::Day,
            client_id: "d-1".into(),
        }
    }

    #[test]
    fn multileg_requests_are_checked() {
        assert!(spread().validate().is_ok());
        let mut r = spread();
        r.legs.truncate(1);
        assert!(r.validate().is_err());
        let mut r = spread();
        r.legs[1].symbol = "QQQ250117C00510000".into();
        assert!(r.validate().unwrap_err().message.contains("not on"));
        let mut r = spread();
        r.legs[0].qty = 1.5;
        assert!(r.validate().is_err());
        let mut r = spread();
        r.legs[1].symbol = r.legs[0].symbol.clone();
        assert!(r.validate().is_err());
        let mut r = spread();
        r.price = NetPrice::Credit { price: 0.0 };
        assert!(r.validate().is_err());
        let mut r = spread();
        r.underlying = "SPX".into();
        r.legs[0].symbol = "SPXW250117C05000000".into();
        r.legs[1].symbol = "SPXW250117C05010000".into();
        assert!(r.validate().is_ok());
    }

    #[test]
    fn dates_and_symbols_round_trip() {
        assert_eq!(day_of("1970-01-01"), Some(0));
        assert_eq!(date_of(days_from_civil(2025, 1, 17)), "2025-01-17");
        assert_eq!(time_of("2024-01-02T12:00:00Z"), Some(days_from_civil(2024, 1, 2) as f64 + 0.5));
        assert_eq!(time_of("2024-01-02 06:00"), Some(days_from_civil(2024, 1, 2) as f64 + 0.25));
        assert_eq!(time_of("t+3"), None);
        let o = OptionSymbol::parse("SPY251219P00412500").unwrap();
        assert_eq!(o.occ(), "SPY251219P00412500");
        assert_eq!(o.intrinsic(400.0), 12.5);
        assert_eq!(o.intrinsic(420.0), 0.0);
        assert!((o.expires_at() - (days_from_civil(2025, 12, 19) as f64 + 0.875)).abs() < 1e-9);
    }

    #[test]
    fn simulated_listings_follow_their_settings() {
        let us = SimulatedOptions::default();
        let monday = days_from_civil(2024, 1, 1) as f64;
        assert_eq!(us.expirations(monday)[..4], ["2024-01-05", "2024-01-12", "2024-01-19", "2024-01-26"]);
        let friday = days_from_civil(2024, 1, 5) as f64;
        assert_eq!(us.expirations(friday)[0], "2024-01-05", "a Friday lists itself until its close");
        assert_eq!(us.expirations(friday + 0.9)[0], "2024-01-12", "and not after it");
        let k = us.strikes(100.0);
        assert_eq!((k[0], *k.last().unwrap(), k.len()), (50.0, 200.0, 151));
        assert_eq!(us.strikes(400.0)[1] - us.strikes(400.0)[0], 5.0);
        assert_eq!((us.multiplier("AAPL250117C00150000"), us.multiplier("AAPL")), (100.0, 1.0));

        let other = SimulatedOptions {
            contract_size: 10.0,
            expiry_hour_utc: 12.0,
            expiry_weekdays: vec![1, 3, 5],
            listing_days: 7,
            strike_range: [0.9, 1.1],
            strike_steps: vec![[1_000.0, 2.0]],
            ..Default::default()
        };
        other.validate().unwrap();
        assert_eq!(other.expirations(monday), ["2024-01-01", "2024-01-03", "2024-01-05", "2024-01-08"]);
        assert_eq!(other.strikes(100.0), [90.0, 92.0, 94.0, 96.0, 98.0, 100.0, 102.0, 104.0, 106.0, 108.0, 110.0]);
        assert_eq!(other.multiplier("AAPL250117C00150000"), 10.0);
        let o = OptionSymbol::parse("AAPL240105C00150000").unwrap();
        assert_eq!(other.expires_at(&o), friday + 0.5);
        let bad = SimulatedOptions { expiry_weekdays: vec![8], ..Default::default() };
        assert!(bad.validate().unwrap_err().contains("expiry_weekdays"));
        let parsed: SimulatedOptions = serde_json::from_str(r#"{"contract_size": 10, "volatility": 0.2}"#).unwrap();
        assert_eq!((parsed.contract_size, parsed.volatility, parsed.listing_days), (10.0, Some(0.2), 730));
    }

    #[test]
    fn contracts_are_chosen_by_expiry_then_nearest_strike() {
        let exp = vec!["2024-02-16".to_owned(), "2024-01-19".to_owned(), "2024-03-15".to_owned()];
        let mut strikes = |_: &str| Ok(vec![95.0, 100.0, 105.0]);
        let o = choose("ACME", Right::Call, 103.0, days_from_civil(2024, 1, 20), &exp, &mut strikes).unwrap();
        assert_eq!((o.expiry.as_str(), o.strike), ("2024-02-16", 105.0));
        let o = choose("ACME", Right::Put, 97.5, days_from_civil(2025, 1, 1), &exp, &mut strikes).unwrap();
        assert_eq!((o.expiry.as_str(), o.strike, o.occ().as_str()), ("2024-03-15", 95.0, "ACME240315P00095000"), "tie goes to the lower strike; past the last expiry, the last");
        assert!(choose("ACME", Right::Call, 1.0, 0, &[], &mut strikes).is_err());
    }

    #[test]
    fn model_prices_behave() {
        let c = model_price(Right::Call, 100.0, 100.0, 1.0, 0.2, 0.05);
        let p = model_price(Right::Put, 100.0, 100.0, 1.0, 0.2, 0.05);
        assert!((c - 10.4506).abs() < 1e-3, "{c}");
        assert!((p - 5.5735).abs() < 1e-3, "{p}");
        assert!((c - p - (100.0 - 100.0 * (-0.05f64).exp())).abs() < 1e-6, "put-call parity");
        assert_eq!(model_price(Right::Call, 110.0, 100.0, 0.0, 0.2, 0.05), 10.0);
        assert_eq!(model_price(Right::Put, 110.0, 100.0, -1.0, 0.2, 0.05), 0.0);
    }
}
