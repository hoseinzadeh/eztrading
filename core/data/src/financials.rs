//! Company financials from the SEC's free filings data (US companies, no API key).
//!
//! Only annual reports (10-K) are read, and each figure keeps the day it was filed,
//! so a backtest sees a number only after it was public. Figures are the ones first
//! reported, not later restatements.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;

/// One fiscal year of a company.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// Day the fiscal year ended (`YYYY-MM-DD`).
    pub period_end: String,
    /// Day the figures were filed (`YYYY-MM-DD`).
    pub filed: String,
    pub revenue: f64,
    pub net_income: f64,
    /// Revenue against the year before (0.10 = 10% more).
    pub revenue_growth: Option<f64>,
    /// Net income divided by revenue.
    pub profit_margin: Option<f64>,
    /// Long-term debt divided by shareholders' equity (none if equity is not positive).
    pub debt_to_equity: Option<f64>,
}

/// The SEC's company number of the large US companies known here.
pub const COMPANIES: &[(&str, u32)] = &[
    ("AAPL", 320193), ("MSFT", 789019), ("GOOGL", 1652044), ("AMZN", 1018724), ("META", 1326801),
    ("NVDA", 1045810), ("AVGO", 1730168), ("ORCL", 1341439), ("CRM", 1108524), ("ADBE", 796343),
    ("AMD", 2488), ("CSCO", 858877), ("QCOM", 804328), ("TXN", 97476), ("INTU", 896878),
    ("NOW", 1373715), ("ACN", 1467373), ("IBM", 51143), ("PLTR", 1321655), ("TSLA", 1318605),
    ("V", 1403161), ("MA", 1141391), ("JPM", 19617), ("BAC", 70858), ("SPGI", 64040),
    ("LLY", 59478), ("UNH", 731766), ("JNJ", 200406), ("MRK", 310158), ("ABBV", 1551152),
    ("TMO", 97745), ("ISRG", 1035267), ("VRTX", 875320), ("ABT", 1800), ("AMGN", 318154),
    ("REGN", 872589), ("COST", 909832), ("WMT", 104169), ("PG", 80424), ("KO", 21344),
    ("PEP", 77476), ("HD", 354950), ("MCD", 63908), ("NKE", 320187), ("SBUX", 829224),
    ("BKNG", 1075531), ("TJX", 109198), ("CMG", 1058090), ("NFLX", 1065280), ("DIS", 1744489),
    ("XOM", 34088), ("CVX", 93410), ("COP", 1163165), ("CAT", 18230), ("DE", 315189),
    ("HON", 773840), ("UNP", 100885), ("GE", 40545), ("LMT", 936468), ("ETN", 1551182),
    ("NEE", 753308), ("LIN", 1707925),
];

const REVENUE: &[&str] = &["Revenues", "RevenueFromContractWithCustomerExcludingAssessedTax", "RevenueFromContractWithCustomerIncludingAssessedTax", "SalesRevenueNet", "RevenuesNetOfInterestExpense"];
const INCOME: &[&str] = &["NetIncomeLoss", "ProfitLoss"];
const EQUITY: &[&str] = &["StockholdersEquity", "StockholdersEquityIncludingPortionAttributableToNoncontrollingInterest"];
const DEBT: &[&str] = &["LongTermDebtNoncurrent", "LongTermDebtAndCapitalLeaseObligations", "LongTermDebt"];

fn day(s: &str) -> Option<i64> {
    crate::time::parse(&Value::String(s.to_owned()), None, crate::time::Tz::UTC).map(|t| t / 86_400)
}

/// For each fiscal-year end, the first filed value of any of the tags. `yearly` keeps
/// only figures covering a year (revenue, income); otherwise they are balances on a day.
fn series(gaap: &Value, tags: &[&str], yearly: bool) -> BTreeMap<String, (String, f64)> {
    // end -> (filed, tag rank, value)
    let mut best: BTreeMap<String, (String, usize, f64)> = BTreeMap::new();
    for (rank, tag) in tags.iter().enumerate() {
        let Some(list) = gaap[*tag]["units"]["USD"].as_array() else { continue };
        for x in list {
            let (Some(end), Some(filed), Some(val), Some(form)) = (x["end"].as_str(), x["filed"].as_str(), x["val"].as_f64(), x["form"].as_str()) else { continue };
            if !form.starts_with("10-K") {
                continue;
            }
            if yearly {
                let (Some(a), Some(b)) = (x["start"].as_str().and_then(day), day(end)) else { continue };
                if !(330..=400).contains(&(b - a)) {
                    continue;
                }
            }
            let better = match best.get(end) {
                None => true,
                Some((f, r, v)) => {
                    // Earliest filing; within it, revenue takes the total (the largest),
                    // anything else the first tag listed.
                    filed < f.as_str() || (filed == f && if tags == REVENUE { val > *v } else { rank < *r })
                }
            };
            if better {
                best.insert(end.to_owned(), (filed.to_owned(), rank, val));
            }
        }
    }
    best.into_iter().map(|(end, (filed, _, v))| (end, (filed, v))).collect()
}

/// Reads the SEC's "company facts" reply into yearly reports, oldest first.
pub fn parse(facts: &Value) -> Vec<Report> {
    let gaap = &facts["facts"]["us-gaap"];
    let revenue = series(gaap, REVENUE, true);
    let income = series(gaap, INCOME, true);
    let equity = series(gaap, EQUITY, false);
    let debt = series(gaap, DEBT, false);
    let mut out: Vec<Report> = vec![];
    for (end, (filed, rev)) in &revenue {
        let Some((income_filed, net)) = income.get(end) else { continue };
        let before = out.last().filter(|p| matches!((day(&p.period_end), day(end)), (Some(a), Some(b)) if (330..=400).contains(&(b - a))));
        let growth = before.filter(|p| p.revenue > 0.0).map(|p| rev / p.revenue - 1.0);
        let leverage = match (debt.get(end), equity.get(end)) {
            (Some((_, d)), Some((_, e))) if *e > 0.0 => Some(d / e),
            _ => None,
        };
        out.push(Report {
            period_end: end.clone(),
            filed: filed.max(income_filed).clone(),
            revenue: *rev,
            net_income: *net,
            revenue_growth: growth,
            profit_margin: (*rev > 0.0).then(|| net / rev),
            debt_to_equity: leverage,
        });
    }
    out
}

/// Downloads a company's yearly reports from the SEC.
pub fn fetch(symbol: &str) -> Result<Vec<Report>, String> {
    let Some((_, cik)) = COMPANIES.iter().find(|(s, _)| *s == symbol) else {
        return Err(format!("no SEC company number is known for {symbol}"));
    };
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent("eztrading-research/0.1")
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let url = format!("https://data.sec.gov/api/xbrl/companyfacts/CIK{cik:010}.json");
    let reply = client.get(url).send().map_err(|e| format!("could not reach the SEC: {e}"))?;
    if !reply.status().is_success() {
        return Err(format!("the SEC answered {}", reply.status()));
    }
    let text = reply.text().map_err(|e| format!("reading the SEC reply: {e}"))?;
    let facts: Value = serde_json::from_str(&text).map_err(|e| format!("the SEC reply is not JSON: {e}"))?;
    let reports = parse(&facts);
    if reports.is_empty() {
        return Err(format!("no yearly reports found for {symbol}"));
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(start: Option<&str>, end: &str, filed: &str, val: f64, form: &str) -> Value {
        json!({ "start": start, "end": end, "filed": filed, "val": val, "form": form })
    }

    #[test]
    fn yearly_figures_keep_the_first_filing() {
        let y1 = (Some("2022-01-01"), "2022-12-31");
        let y2 = (Some("2023-01-01"), "2023-12-31");
        let facts = json!({ "facts": { "us-gaap": {
            "Revenues": { "units": { "USD": [
                row(y1.0, y1.1, "2023-02-01", 100.0, "10-K"),
                row(y2.0, y2.1, "2024-02-01", 120.0, "10-K"),
                // restated later: ignored
                row(y1.0, y1.1, "2024-02-01", 90.0, "10-K"),
                // a quarter and a quarterly report: ignored
                row(Some("2023-10-01"), y2.1, "2024-02-01", 40.0, "10-K"),
                row(y2.0, y2.1, "2024-01-01", 5.0, "10-Q"),
            ] } },
            "NetIncomeLoss": { "units": { "USD": [
                row(y1.0, y1.1, "2023-02-01", 10.0, "10-K"),
                row(y2.0, y2.1, "2024-02-01", 30.0, "10-K"),
            ] } },
            "StockholdersEquity": { "units": { "USD": [row(None, y2.1, "2024-02-01", 50.0, "10-K")] } },
            "LongTermDebt": { "units": { "USD": [row(None, y2.1, "2024-02-01", 25.0, "10-K")] } },
        } } });
        let r = parse(&facts);
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].revenue, r[0].filed.as_str(), r[0].revenue_growth), (100.0, "2023-02-01", None));
        assert!((r[1].revenue_growth.unwrap() - 0.2).abs() < 1e-9);
        assert_eq!((r[1].profit_margin, r[1].debt_to_equity), (Some(0.25), Some(0.5)));
    }
}
