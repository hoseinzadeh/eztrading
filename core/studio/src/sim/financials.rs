//! `financials(sym, "profit_margin", fallback)`: a figure from the company's latest
//! annual report that had been filed before the current bar. Without one (no data,
//! a fund, a report older than 18 months) the fallback is returned.

use super::{Interp, Value, R};
use std::collections::BTreeMap;

/// Yearly reports of each symbol, oldest first.
pub type Financials = BTreeMap<String, Vec<ezt_data::financials::Report>>;

const METRICS: &str = "revenue, net_income, revenue_growth, profit_margin or debt_to_equity";
const STALE_DAYS: i64 = 550;

fn day(label: &str) -> Option<i64> {
    ezt_data::time::parse(&serde_json::Value::String(label.to_owned()), None, ezt_data::time::Tz::UTC).map(|t| t.div_euclid(86_400))
}

impl<'a> Interp<'a> {
    pub(super) fn financials_builtin(&mut self, args: &[Value]) -> R<Value> {
        let [Value::Str(sym), Value::Str(metric), fallback] = args else {
            return self.err(format!("use financials(symbol, \"profit_margin\", fallback); the figures are {METRICS}"));
        };
        if !["revenue", "net_income", "revenue_growth", "profit_margin", "debt_to_equity"].contains(&metric.as_str()) {
            return self.err(format!("`{metric}` is not a figure; choose {METRICS}"));
        }
        let Some(all) = self.st.financials.clone() else {
            self.warn_once("this run has no company financials, so financials() gives its fallback");
            return Ok(fallback.clone());
        };
        let Some(today) = self.market.series.get(sym).and_then(|s| s.get(self.st.bar)).and_then(|b| day(&b.label)) else {
            self.warn_once("company financials need price data with real dates, so financials() gives its fallback");
            return Ok(fallback.clone());
        };
        // Filed on an earlier day: a report filed today may have come out after this price.
        let report = all.get(sym).and_then(|list| list.iter().rev().find(|r| day(&r.filed).is_some_and(|f| f < today && today - f <= STALE_DAYS)));
        let value = report.and_then(|r| match metric.as_str() {
            "revenue" => Some(r.revenue),
            "net_income" => Some(r.net_income),
            "revenue_growth" => r.revenue_growth,
            "profit_margin" => r.profit_margin,
            _ => r.debt_to_equity,
        });
        Ok(value.map(Value::Num).unwrap_or_else(|| fallback.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{backtest, market_from_closes, Config};
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_report_is_seen_only_after_the_day_it_was_filed() {
        let source = r#"machine M { param equities: Vec<Symbol>; init { launch (p(s), A) for s in equities; }
            process p(s: Symbol) { state A { printf("%.2f", financials(s, "profit_margin", 0 - 1)); } } }"#;
        let strategy = crate::model::parse(source).expect("parses");
        let mut market = market_from_closes("AAA", &[10.0, 10.0, 10.0], 86_400.0);
        for (bar, date) in market.series.get_mut("AAA").unwrap().iter_mut().zip(["2024-02-01", "2024-02-02", "2024-02-05"]) {
            bar.label = date.into();
        }
        let report = ezt_data::financials::Report { period_end: "2023-12-31".into(), filed: "2024-02-02".into(), revenue: 100.0, net_income: 25.0, revenue_growth: None, profit_margin: Some(0.25), debt_to_equity: None };
        let cfg = Config { financials: Some(Arc::new(Financials::from([("AAA".to_string(), vec![report])]))), ..Default::default() };
        let out = backtest(&strategy, &market, &cfg).expect("runs");
        let seen: Vec<&str> = out.logs.iter().map(|l| l.rsplit(' ').next().unwrap()).collect();
        assert_eq!(seen, ["-1.00", "-1.00", "0.25"]);
    }
}
