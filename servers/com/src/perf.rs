//! How a bot is doing: its trades, its account value over time and the numbers a backtest
//! reports. One record per run is kept in the database (kind [`KIND`]) for as long as the
//! history is wanted, also after the bot has stopped.

use serde::{Deserialize, Serialize};

/// The configuration-record kind the records are kept under.
pub const KIND: &str = "bot_perf";
/// Most trades and account values kept in one record (older values are thinned out, not dropped).
pub const MAX_POINTS: usize = 4000;
pub const MAX_TRADES: usize = 5000;

/// One fill.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Trade {
    /// When it happened (seconds since 1970).
    pub t: i64,
    pub symbol: String,
    /// Shares bought (negative: sold).
    pub shares: f64,
    pub price: f64,
}

/// The account's value at one moment.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub t: i64,
    /// Cash plus holdings at the latest prices.
    pub equity: f64,
    pub cash: f64,
}

/// A holding, valued at the latest price.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Holding {
    pub symbol: String,
    pub shares: f64,
    /// `None` until the first price arrives.
    pub price: Option<f64>,
}

/// Everything known about one run of a bot.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Perf {
    pub run: u32,
    pub user_id: u32,
    pub plugin: String,
    pub machine: String,
    pub started: i64,
    /// `None` while the bot is running.
    pub ended: Option<i64>,
    /// Why it ended: `stopped` or `restarted`.
    #[serde(default)]
    pub end_reason: Option<String>,
    pub capital: f64,
    pub cash: f64,
    pub holdings: Vec<Holding>,
    pub trades: Vec<Trade>,
    pub equity: Vec<Point>,
}

/// The numbers a backtest report has, for one run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    pub equity: f64,
    pub pnl: f64,
    /// Percent of the starting capital.
    pub return_pct: f64,
    /// Largest fall from a peak, in percent (a positive number).
    pub max_drawdown_pct: f64,
    pub trades: usize,
    /// Positions closed (fully or in part) at a profit, of all closing trades; `None` before any.
    pub win_rate: Option<f64>,
    pub realized: f64,
    pub seconds: i64,
}

/// A line of the list of runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub run: u32,
    pub user_id: u32,
    pub plugin: String,
    pub machine: String,
    pub started: i64,
    pub ended: Option<i64>,
    pub end_reason: Option<String>,
    pub capital: f64,
    pub stats: Stats,
    /// A thin curve for a sparkline (account values, at most 40).
    pub spark: Vec<f64>,
}

impl Perf {
    /// The record's name: unique even when the database hands a stopped bot's number out again.
    pub fn name(&self) -> String {
        format!("{:08}-{}", self.run, self.started)
    }

    pub fn stats(&self) -> Stats {
        let last = self.equity.last().map(|p| p.equity).unwrap_or(self.capital);
        let mut peak = self.capital;
        let mut worst = 0.0f64;
        for p in &self.equity {
            peak = peak.max(p.equity);
            if peak > 0.0 {
                worst = worst.max((peak - p.equity) / peak * 100.0);
            }
        }
        // Average-cost accounting per symbol: a sell closes shares at the average price paid.
        let mut book: std::collections::HashMap<&str, (f64, f64)> = Default::default();
        let (mut realized, mut closing, mut wins) = (0.0, 0usize, 0usize);
        for t in &self.trades {
            let (held, avg) = book.entry(t.symbol.as_str()).or_insert((0.0, 0.0));
            if t.shares > 0.0 {
                *avg = (*avg * *held + t.price * t.shares) / (*held + t.shares);
                *held += t.shares;
            } else {
                let sold = (-t.shares).min(*held);
                let gain = (t.price - *avg) * sold;
                realized += gain;
                closing += 1;
                if gain > 0.0 {
                    wins += 1;
                }
                *held -= sold;
            }
        }
        let end = self.ended.or_else(|| self.equity.last().map(|p| p.t)).unwrap_or(self.started);
        Stats {
            equity: last,
            pnl: last - self.capital,
            return_pct: if self.capital > 0.0 { (last - self.capital) / self.capital * 100.0 } else { 0.0 },
            max_drawdown_pct: worst,
            trades: self.trades.len(),
            win_rate: (closing > 0).then(|| wins as f64 / closing as f64 * 100.0),
            realized,
            seconds: (end - self.started).max(0),
        }
    }

    pub fn summary(&self) -> Summary {
        let n = self.equity.len();
        let spark = if n <= 40 {
            self.equity.iter().map(|p| p.equity).collect()
        } else {
            (0..40).map(|i| self.equity[i * (n - 1) / 39].equity).collect()
        };
        Summary {
            run: self.run,
            user_id: self.user_id,
            plugin: self.plugin.clone(),
            machine: self.machine.clone(),
            started: self.started,
            ended: self.ended,
            end_reason: self.end_reason.clone(),
            capital: self.capital,
            stats: self.stats(),
            spark,
        }
    }

    /// Adds an account value, keeping the curve short: past [`MAX_POINTS`] every second old
    /// value is dropped (the newest stay).
    pub fn push_point(&mut self, p: Point) {
        self.equity.push(p);
        if self.equity.len() > MAX_POINTS {
            let keep_tail = MAX_POINTS / 4;
            let split = self.equity.len() - keep_tail;
            let mut thinned: Vec<Point> = self.equity[..split].iter().step_by(2).cloned().collect();
            thinned.extend_from_slice(&self.equity[split..]);
            self.equity = thinned;
        }
    }

    pub fn push_trade(&mut self, t: Trade) {
        self.trades.push(t);
        if self.trades.len() > MAX_TRADES {
            self.trades.remove(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trade(t: i64, s: &str, shares: f64, price: f64) -> Trade {
        Trade { t, symbol: s.into(), shares, price }
    }

    #[test]
    fn numbers_match_a_backtest_report() {
        let mut p = Perf { capital: 1000.0, started: 100, ..Default::default() };
        for (t, e) in [(100, 1000.0), (200, 1200.0), (300, 900.0), (400, 1100.0)] {
            p.push_point(Point { t, equity: e, cash: 0.0 });
        }
        p.push_trade(trade(150, "A", 10.0, 10.0));
        p.push_trade(trade(250, "A", -4.0, 15.0)); // +20
        p.push_trade(trade(350, "A", -6.0, 8.0)); // -12
        p.push_trade(trade(360, "B", 1.0, 5.0));
        let s = p.stats();
        assert_eq!(s.equity, 1100.0);
        assert_eq!(s.pnl, 100.0);
        assert!((s.return_pct - 10.0).abs() < 1e-9);
        assert!((s.max_drawdown_pct - 25.0).abs() < 1e-9); // 1200 -> 900
        assert_eq!(s.trades, 4);
        assert_eq!(s.win_rate, Some(50.0));
        assert!((s.realized - 8.0).abs() < 1e-9);
        assert_eq!(s.seconds, 300);
        assert_eq!(p.name(), "00000000-100");
    }

    #[test]
    fn an_empty_run_is_flat() {
        let p = Perf { capital: 500.0, ..Default::default() };
        let s = p.stats();
        assert_eq!((s.equity, s.pnl, s.max_drawdown_pct, s.win_rate), (500.0, 0.0, 0.0, None));
    }

    #[test]
    fn long_curves_are_thinned_but_keep_the_newest() {
        let mut p = Perf::default();
        for i in 0..(MAX_POINTS as i64 * 3) {
            p.push_point(Point { t: i, equity: i as f64, cash: 0.0 });
        }
        assert!(p.equity.len() <= MAX_POINTS);
        assert_eq!(p.equity.last().unwrap().t, MAX_POINTS as i64 * 3 - 1);
        assert!(p.equity.windows(2).all(|w| w[0].t < w[1].t));
        assert!(p.summary().spark.len() == 40);
    }
}
