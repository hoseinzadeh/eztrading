//! Strategies that come with Studio, for comparing against your own.

use serde::Serialize;

#[derive(Serialize, Clone, Copy)]
pub struct Builtin {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub source: &'static str,
}

macro_rules! builtin {
    ($id:literal, $name:literal, $description:literal) => {
        Builtin { id: $id, name: $name, description: $description, source: include_str!(concat!("../assets/strategies/", $id, ".sm")) }
    };
}

pub const BUILTINS: &[Builtin] = &[
    builtin!("buy_and_hold", "Buy and hold", "Buy on the first day and never sell."),
    builtin!("monthly_investing", "Monthly investing", "Put the money in over 12 months, never sell."),
    builtin!("rebalance", "Equal weight, rebalanced", "Every 3 months, bring all stocks back to equal amounts."),
    builtin!("trailing_stop", "20% trailing stop", "Sell 20% below the high, buy back after a 10% bounce."),
    builtin!("long_average", "200-day average", "Hold while the price is above its 200-day average."),
    builtin!("golden_cross", "50/200 crossover", "Hold while the 50-day average is above the 200-day."),
    builtin!("buy_the_dip", "Buy the dip (RSI)", "Buy after a sharp fall, sell on recovery."),
    builtin!("momentum_rotation", "Momentum rotation", "Each month, hold the 3 strongest stocks."),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market::{Generator, Market};
    use crate::sim::{backtest, Config};

    /// Every built-in runs on several stocks without an error or warning, and trades.
    #[test]
    fn every_builtin_runs_and_trades() {
        let series = ["AAA", "BBB", "CCC", "DDD"]
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let g: Generator = serde_json::from_value(serde_json::json!({ "kind": "random_walk", "bars": 900, "seed": 11 + i as u64, "start": 100.0, "vol": 0.02, "period": 60 })).unwrap();
                (s.to_string(), crate::market::generate(&g, 86_400.0).unwrap())
            })
            .collect();
        let market = Market::aligned(series, 86_400.0).unwrap().0;
        for b in BUILTINS {
            let strategy = crate::model::parse(b.source).unwrap_or_else(|e| panic!("{}: {e:?}", b.id));
            let out = backtest(&strategy, &market, &Config::default()).unwrap_or_else(|e| panic!("{}: {e:?}", b.id));
            assert!(!out.trades.is_empty(), "{} never traded", b.id);
            assert!(out.warnings.is_empty(), "{}: {:?}", b.id, out.warnings);
            assert!(out.equity.iter().all(|e| e.is_finite() && *e > 0.0), "{}", b.id);
        }
    }
}
