//! Technical indicators of a ticker: `Tickers[s].sma(20)`, `.ema(12)`,
//! `.rsi(14)`, `.atr(14)`, ... An indicator is a value like a ticker: used as
//! a number it is its value on the current bar, `[-1]` is the bar before, and
//! `crosses_above(fast, slow)` compares this bar with the last one.
//!
//! Periods are in bars (`sma(20)`) or a duration (`sma(5 days)`). Until there
//! are enough bars the wake-up is skipped, as with any missing history.
//! EMA, RSI and ATR are computed once per bar and remembered, so they stay
//! cheap over long runs; RSI and ATR use Wilder's smoothing.

use super::{Fail, Interp, Value, R};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IndKind {
    Sma,
    Ema,
    Rsi,
    Stddev,
    Highest,
    Lowest,
    Atr,
    Change,
    PctChange,
}

impl IndKind {
    pub fn from_method(m: &str) -> Option<IndKind> {
        Some(match m {
            "sma" => IndKind::Sma,
            "ema" => IndKind::Ema,
            "rsi" => IndKind::Rsi,
            "stddev" => IndKind::Stddev,
            "highest" => IndKind::Highest,
            "lowest" => IndKind::Lowest,
            "atr" => IndKind::Atr,
            "change" => IndKind::Change,
            "pct_change" => IndKind::PctChange,
            _ => return None,
        })
    }

    fn default_period(self) -> usize {
        match self {
            IndKind::Rsi | IndKind::Atr => 14,
            IndKind::Change | IndKind::PctChange => 1,
            _ => 20,
        }
    }
}

pub const METHODS: &[&str] = &["sma", "ema", "rsi", "stddev", "highest", "lowest", "atr", "change", "pct_change"];

const MAX_PERIOD: usize = 10_000;

/// Remembered values per (indicator, symbol, period), one entry per bar.
pub type Memo = HashMap<(IndKind, String, usize), Vec<[f64; 2]>>;

impl<'a> Interp<'a> {
    pub(super) fn indicator(&mut self, target: Value, method: &str, args: Vec<Value>) -> R<Value> {
        let Value::Tick { sym, off } = target else { unreachable!() };
        let kind = IndKind::from_method(method).expect("checked by the caller");
        let n = match &args[..] {
            [] => kind.default_period(),
            [Value::Dur(d)] => (d / self.market.bar_secs).round() as usize,
            [v] => {
                let x = self.num(v)?;
                if !(x.is_finite() && x >= 1.0) {
                    return self.err(format!("`{method}` needs a period of at least 1 bar"));
                }
                x.round() as usize
            }
            _ => return self.err(format!("`{method}` takes one period (bars, or a duration such as 5 days)")),
        };
        if n == 0 || n > MAX_PERIOD {
            return self.err(format!("`{method}` needs a period between 1 bar and {MAX_PERIOD} bars"));
        }
        Ok(Value::Ind { kind, sym, n, off })
    }

    pub(super) fn ind_value(&self, kind: IndKind, sym: &str, n: usize, off: i64) -> R<f64> {
        let Some(bars) = self.market.series.get(sym) else {
            return self.err(format!("no price data for symbol `{sym}`"));
        };
        let idx = self.st.bar as i64 + off;
        if idx < 0 {
            return Err(Fail::NoHistory);
        }
        if idx > self.st.bar as i64 || idx as usize >= bars.len() {
            return self.err("a strategy cannot look into the future");
        }
        let i = idx as usize;
        let window = || if i + 1 >= n { Some(&bars[i + 1 - n..=i]) } else { None };
        let v = match kind {
            IndKind::Sma => window().map_or(f64::NAN, |w| w.iter().map(|b| b.close).sum::<f64>() / n as f64),
            IndKind::Stddev => window().map_or(f64::NAN, |w| {
                let mean = w.iter().map(|b| b.close).sum::<f64>() / n as f64;
                (w.iter().map(|b| (b.close - mean).powi(2)).sum::<f64>() / n as f64).sqrt()
            }),
            IndKind::Highest => window().map_or(f64::NAN, |w| w.iter().map(|b| b.high).fold(f64::NEG_INFINITY, f64::max)),
            IndKind::Lowest => window().map_or(f64::NAN, |w| w.iter().map(|b| b.low).fold(f64::INFINITY, f64::min)),
            IndKind::Change => if i >= n { bars[i].close - bars[i - n].close } else { f64::NAN },
            IndKind::PctChange => {
                if i >= n && bars[i - n].close != 0.0 {
                    (bars[i].close / bars[i - n].close - 1.0) * 100.0
                } else {
                    f64::NAN
                }
            }
            IndKind::Ema | IndKind::Rsi | IndKind::Atr => {
                let mut memo = self.st.ind.borrow_mut();
                let series = memo.entry((kind, sym.to_owned(), n)).or_default();
                while series.len() <= i {
                    let j = series.len();
                    let next = step(kind, n, bars, j, series.last().copied());
                    series.push(next);
                }
                let [a, b] = series[i];
                match kind {
                    IndKind::Rsi if a.is_nan() => f64::NAN,
                    IndKind::Rsi if b == 0.0 => if a == 0.0 { 50.0 } else { 100.0 },
                    IndKind::Rsi => 100.0 - 100.0 / (1.0 + a / b),
                    _ => a,
                }
            }
        };
        if v.is_nan() {
            Err(Fail::NoHistory)
        } else {
            Ok(v)
        }
    }
}

/// The remembered state at bar `j`, from the one at `j - 1`.
fn step(kind: IndKind, n: usize, bars: &[crate::market::Bar], j: usize, prev: Option<[f64; 2]>) -> [f64; 2] {
    let nan = [f64::NAN, f64::NAN];
    let prev = prev.unwrap_or(nan);
    match kind {
        IndKind::Ema => {
            if j + 1 < n {
                nan
            } else if j + 1 == n {
                [bars[..n].iter().map(|b| b.close).sum::<f64>() / n as f64, 0.0]
            } else {
                let a = 2.0 / (n as f64 + 1.0);
                [a * bars[j].close + (1.0 - a) * prev[0], 0.0]
            }
        }
        IndKind::Rsi => {
            let change = |k: usize| bars[k].close - bars[k - 1].close;
            if j < n {
                nan
            } else if j == n {
                let (g, l) = (1..=n).map(change).fold((0.0, 0.0), |(g, l), c| (g + c.max(0.0), l + (-c).max(0.0)));
                [g / n as f64, l / n as f64]
            } else {
                let c = change(j);
                let k = n as f64;
                [(prev[0] * (k - 1.0) + c.max(0.0)) / k, (prev[1] * (k - 1.0) + (-c).max(0.0)) / k]
            }
        }
        IndKind::Atr => {
            let tr = |k: usize| {
                let (h, l, pc) = (bars[k].high, bars[k].low, bars[k - 1].close);
                (h - l).max((h - pc).abs()).max((l - pc).abs())
            };
            if j < n {
                nan
            } else if j == n {
                [(1..=n).map(tr).sum::<f64>() / n as f64, 0.0]
            } else {
                let k = n as f64;
                [(prev[0] * (k - 1.0) + tr(j)) / k, 0.0]
            }
        }
        _ => nan,
    }
}
