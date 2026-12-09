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

/// Shares per standard US equity option contract.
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
    /// Contracts (whole numbers).
    pub qty: f64,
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

#[cfg(test)]
mod tests {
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
                Leg { symbol: "SPY250117C00500000".into(), side: Side::Buy, qty: 1.0 },
                Leg { symbol: "SPY250117C00510000".into(), side: Side::Sell, qty: 1.0 },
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
}
