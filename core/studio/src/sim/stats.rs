//! Statistics for strategies: spread, relationships between series, regression
//! and portfolio weights. All work on lists of numbers, usually from
//! `Tickers[s].closes(n)` and `returns(...)`.

use super::{Fail, Interp, Value, R};
use std::collections::BTreeMap;

/// The names this module answers to.
pub(crate) const FUNCTIONS: &[&str] = &[
    "variance", "stdev", "median", "percentile", "zscore", "returns", "covariance", "correlation", "dot", "linreg", "regress", "solve",
    "cov_matrix", "min_variance_weights",
];

/// Largest system `solve`, `regress` and `cov_matrix` accept.
const MAX_DIM: usize = 50;

fn avg(x: &[f64]) -> f64 {
    x.iter().sum::<f64>() / x.len() as f64
}

/// Sample covariance (divides by n - 1). The slices have the same length, at least 2.
fn cov(a: &[f64], b: &[f64]) -> f64 {
    let (ma, mb) = (avg(a), avg(b));
    a.iter().zip(b).map(|(x, y)| (x - ma) * (y - mb)).sum::<f64>() / (a.len() as f64 - 1.0)
}

/// Gaussian elimination with partial pivoting. `None`: the system has no single solution.
fn gauss(mut a: Vec<Vec<f64>>, mut b: Vec<f64>) -> Option<Vec<f64>> {
    let n = b.len();
    let scale = a.iter().flatten().fold(0.0f64, |m, x| m.max(x.abs()));
    for col in 0..n {
        let pivot = (col..n).max_by(|&i, &j| a[i][col].abs().total_cmp(&a[j][col].abs()))?;
        if !(a[pivot][col].abs() > scale * 1e-12) {
            return None;
        }
        a.swap(col, pivot);
        b.swap(col, pivot);
        for row in col + 1..n {
            let f = a[row][col] / a[col][col];
            for k in col..n {
                a[row][k] -= f * a[col][k];
            }
            b[row] -= f * b[col];
        }
    }
    let mut x = vec![0.0; n];
    for row in (0..n).rev() {
        let done: f64 = (row + 1..n).map(|k| a[row][k] * x[k]).sum();
        x[row] = (b[row] - done) / a[row][row];
    }
    Some(x)
}

/// Long-only minimum-variance weights: solve C·w = 1, drop the most negative
/// asset, repeat, then scale so the weights add to 1.
fn min_variance(c: &[Vec<f64>]) -> Option<Vec<f64>> {
    let mut used: Vec<usize> = (0..c.len()).collect();
    loop {
        let sub: Vec<Vec<f64>> = used.iter().map(|&i| used.iter().map(|&j| c[i][j]).collect()).collect();
        let w = gauss(sub, vec![1.0; used.len()])?;
        let worst = w.iter().enumerate().min_by(|a, b| a.1.total_cmp(b.1))?;
        if *worst.1 < 0.0 && used.len() > 1 {
            used.remove(worst.0);
            continue;
        }
        let total: f64 = w.iter().sum();
        if !(total > 0.0) {
            return None;
        }
        let mut out = vec![0.0; c.len()];
        for (&i, x) in used.iter().zip(&w) {
            out[i] = x / total;
        }
        return Some(out);
    }
}

fn list_of(x: Vec<f64>) -> Value {
    Value::List(x.into_iter().map(Value::Num).collect())
}

impl<'a> Interp<'a> {
    fn series(&self, name: &str, v: &Value, at_least: usize) -> R<Vec<f64>> {
        let Value::List(items) = v else {
            return self.err(format!("`{name}` needs a list of numbers, not {}", v.kind()));
        };
        let out: Vec<f64> = items.iter().map(|x| self.num(x)).collect::<R<_>>()?;
        if out.len() < at_least {
            return self.err(format!("`{name}` needs at least {at_least} numbers, got {}", out.len()));
        }
        if out.iter().any(|x| !x.is_finite()) {
            return self.err(format!("`{name}`: the list has a value that is not a number"));
        }
        Ok(out)
    }

    fn pair(&self, name: &str, a: &Value, b: &Value) -> R<(Vec<f64>, Vec<f64>)> {
        let (a, b) = (self.series(name, a, 2)?, self.series(name, b, 2)?);
        if a.len() != b.len() {
            return self.err(format!("`{name}` needs two lists of the same length ({} and {})", a.len(), b.len()));
        }
        Ok((a, b))
    }

    /// A list of equally long lists.
    fn table(&self, name: &str, v: &Value, at_least: usize) -> R<Vec<Vec<f64>>> {
        let Value::List(rows) = v else {
            return self.err(format!("`{name}` needs a list of lists, not {}", v.kind()));
        };
        if rows.is_empty() || rows.len() > MAX_DIM {
            return self.err(format!("`{name}` takes 1 to {MAX_DIM} lists"));
        }
        let rows: Vec<Vec<f64>> = rows.iter().map(|r| self.series(name, r, at_least)).collect::<R<_>>()?;
        if rows.iter().any(|r| r.len() != rows[0].len()) {
            return self.err(format!("`{name}`: the lists must all have the same length"));
        }
        Ok(rows)
    }

    fn square(&self, name: &str, v: &Value) -> R<Vec<Vec<f64>>> {
        let m = self.table(name, v, 1)?;
        if m[0].len() != m.len() {
            return self.err(format!("`{name}` needs a square matrix, got {}×{}", m.len(), m[0].len()));
        }
        Ok(m)
    }

    pub(super) fn stats_builtin(&mut self, name: &str, args: &[Value]) -> R<Value> {
        let n = |x: f64| Ok(Value::Num(x));
        match (name, args) {
            ("variance" | "stdev", [xs]) => {
                let x = self.series(name, xs, 2)?;
                let v = cov(&x, &x);
                n(if name == "stdev" { v.sqrt() } else { v })
            }
            ("median", [xs]) => {
                let mut x = self.series(name, xs, 1)?;
                x.sort_by(f64::total_cmp);
                let m = x.len() / 2;
                n(if x.len() % 2 == 1 { x[m] } else { (x[m - 1] + x[m]) / 2.0 })
            }
            ("percentile", [xs, p]) => {
                let mut x = self.series(name, xs, 1)?;
                let p = self.num(p)?;
                if !(0.0..=100.0).contains(&p) {
                    return self.err("`percentile(list, p)` needs p from 0 to 100");
                }
                x.sort_by(f64::total_cmp);
                let at = p / 100.0 * (x.len() - 1) as f64;
                let (lo, hi) = (at.floor() as usize, at.ceil() as usize);
                n(x[lo] + (x[hi] - x[lo]) * (at - lo as f64))
            }
            ("zscore", [xs]) => {
                let x = self.series(name, xs, 2)?;
                let sd = cov(&x, &x).sqrt();
                n(if sd > 0.0 { (x[x.len() - 1] - avg(&x)) / sd } else { 0.0 })
            }
            ("returns", [xs]) => {
                let x = self.series(name, xs, 2)?;
                if x.iter().any(|v| *v == 0.0) {
                    return self.err("`returns` cannot divide by a price of 0");
                }
                Ok(list_of(x.windows(2).map(|w| w[1] / w[0] - 1.0).collect()))
            }
            ("covariance", [a, b]) => {
                let (a, b) = self.pair(name, a, b)?;
                n(cov(&a, &b))
            }
            ("correlation", [a, b]) => {
                let (a, b) = self.pair(name, a, b)?;
                let d = (cov(&a, &a) * cov(&b, &b)).sqrt();
                n(if d > 0.0 { (cov(&a, &b) / d).clamp(-1.0, 1.0) } else { 0.0 })
            }
            ("dot", [a, b]) => {
                let (a, b) = (self.series(name, a, 1)?, self.series(name, b, 1)?);
                if a.len() != b.len() {
                    return self.err("`dot` needs two lists of the same length");
                }
                n(a.iter().zip(&b).map(|(x, y)| x * y).sum())
            }
            // linreg(ys) fits against 0, 1, 2, ...; linreg(xs, ys) against xs.
            ("linreg", [_]) | ("linreg", [_, _]) => {
                let (x, y) = if args.len() == 1 {
                    let y = self.series(name, &args[0], 2)?;
                    ((0..y.len()).map(|i| i as f64).collect(), y)
                } else {
                    self.pair(name, &args[0], &args[1])?
                };
                let (vx, vy, cxy) = (cov(&x, &x), cov(&y, &y), cov(&x, &y));
                if !(vx > 0.0) {
                    return self.err("`linreg` needs x values that are not all the same");
                }
                let slope = cxy / vx;
                let r2 = if vy > 0.0 { (cxy * cxy / (vx * vy)).min(1.0) } else { 1.0 };
                let fit = [("slope", slope), ("intercept", avg(&y) - slope * avg(&x)), ("r2", r2)];
                Ok(Value::Map(fit.into_iter().map(|(k, v)| (k.to_owned(), Value::Num(v))).collect::<BTreeMap<_, _>>()))
            }
            // Least squares with several inputs: [intercept, b1, b2, ...].
            ("regress", [columns, y]) => {
                let cols = self.table(name, columns, 2)?;
                let y = self.series(name, y, 2)?;
                if cols[0].len() != y.len() {
                    return self.err("`regress(inputs, y)`: every input list must be as long as y");
                }
                if y.len() <= cols.len() {
                    return self.err("`regress` needs more observations than inputs");
                }
                let mut all = vec![vec![1.0; y.len()]];
                all.extend(cols);
                let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>();
                let xtx = all.iter().map(|a| all.iter().map(|b| dot(a, b)).collect()).collect();
                let xty = all.iter().map(|a| dot(a, &y)).collect();
                match gauss(xtx, xty) {
                    Some(b) => Ok(list_of(b)),
                    None => self.err("`regress`: the inputs repeat each other (or one never changes), so there is no single answer"),
                }
            }
            ("solve", [a, b]) => {
                let a = self.square(name, a)?;
                let b = self.series(name, b, 1)?;
                if a.len() != b.len() {
                    return self.err("`solve(matrix, values)` needs one value per row");
                }
                match gauss(a, b) {
                    Some(x) => Ok(list_of(x)),
                    None => self.err("`solve`: the matrix has no inverse"),
                }
            }
            ("cov_matrix", [series]) => {
                let s = self.table(name, series, 2)?;
                Ok(Value::List(s.iter().map(|a| list_of(s.iter().map(|b| cov(a, b)).collect())).collect()))
            }
            ("min_variance_weights", [m]) => {
                let c = self.square(name, m)?;
                match min_variance(&c) {
                    Some(w) => Ok(list_of(w)),
                    None => self.err("`min_variance_weights`: the covariance matrix has no inverse (two series move identically, or one never moves)"),
                }
            }
            _ => self.err(format!("`{name}` does not take {} argument(s)", args.len())),
        }
    }

    /// `Tickers[s].closes(n)`: the last `n` closes, oldest first.
    pub(super) fn closes(&mut self, sym: &str, off: i64, args: &[Value]) -> R<Value> {
        let [count] = args else {
            return self.err("`closes(n)` takes the number of bars");
        };
        let count = match count {
            Value::Dur(d) => (d / self.market.bar_secs).round(),
            v => self.num(v)?.floor(),
        };
        if !(1.0..=10_000.0).contains(&count) {
            return self.err("`closes(n)` needs 1 to 10000 bars");
        }
        let count = count as usize;
        let Some(bars) = self.market.series.get(sym) else {
            return self.err(format!("no price data for symbol `{sym}`"));
        };
        let end = self.st.bar as i64 + off;
        if end > self.st.bar as i64 {
            return self.err("a strategy cannot look into the future");
        }
        if end + 1 < count as i64 {
            return Err(Fail::NoHistory);
        }
        let end = end as usize;
        Ok(list_of(bars[end + 1 - count..=end].iter().map(|b| b.close).collect()))
    }
}
