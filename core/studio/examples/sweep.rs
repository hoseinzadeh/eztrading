//! Backtests one strategy over many synthetic series and prints the results
//! next to buy-and-hold, so a result can be checked across seeds instead of
//! read off a single chart.
//!
//! ```sh
//! cargo run -p studio --release --example sweep -- examples/regime_switch.sm
//! cargo run -p studio --release --example sweep -- examples/regime_switch.sm \
//!     --kinds sine,random_walk --seeds 1-50 --bars 250 --fee-bps 5
//! ```
//!
//! Options: `--kinds` (comma list of `random_walk,sine,trend_up,trend_down,crash`),
//! `--seeds` (`1-20` or `1,4,9`), `--bars`, `--vol` (per bar, e.g. 0.015),
//! `--period`, `--amplitude`, `--drift`, `--fee-bps`, `--params` (JSON object of
//! parameter overrides), `--options` (JSON object of simulated option settings,
//! e.g. `{"volatility": 0.4}`), `--symbol`, `--detail` (one line per run).
//!
//! `--csv a.csv,b.csv` backtests on price files instead (any format Studio's
//! backtest accepts, such as `date,open,high,low,close,volume`), one line per file.
//!
//! `--values '{"fast": [5, 10], "slow": [20, 50]}'` tries every combination of parameter values on
//! each series instead, ranked on a training period and checked on the later test period. One line
//! per training period shows the best values and what they did in the test. The periods are set with
//! `--train-bars`, `--test-bars` or `--test-start` (a day), and `--roll` moves them forward through
//! the prices; `--rank-by return_per_drawdown` ranks by return for the largest fall. `--max-combinations`
//! and `--max-seconds` (per series) replace the limits that Studio has in its Settings.
//!
//! Columns: mean and median return, buy-and-hold's mean and median return, the
//! median largest drawdown of the strategy and of buy-and-hold, fills per run,
//! the median share of bars with a position open ("in %"), and how many runs beat
//! buy-and-hold. With `--csv`, the same for each file.

use std::collections::BTreeMap;
use studio::market::{self, Generator, Market};
use studio::model::parse;
use studio::sim::{self, Config};
use studio::sweep::{self, Limits, Plan};

fn arg<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

fn seeds(spec: &str) -> Vec<u64> {
    let mut out = vec![];
    for part in spec.split(',') {
        if let Some((a, b)) = part.split_once('-') {
            out.extend(a.trim().parse::<u64>().unwrap()..=b.trim().parse::<u64>().unwrap());
        } else {
            out.push(part.trim().parse().unwrap());
        }
    }
    out
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    if n == 0 {
        return f64::NAN;
    }
    if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
}

/// Largest fall from a running peak, in percent.
fn max_drawdown_pct(values: &[f64]) -> f64 {
    let (mut peak, mut worst) = (f64::MIN, 0.0f64);
    for &v in values {
        peak = peak.max(v);
        if peak > 0.0 {
            worst = worst.max((peak - v) / peak * 100.0);
        }
    }
    worst
}

/// The sweep over parameter values that the options ask for, if any.
fn plan(args: &[String]) -> Option<(Plan, Limits)> {
    let values = serde_json::from_str(arg(args, "--values")?).expect("--values must be a JSON object of lists");
    let bars = |n: &str| arg(args, n).map(|v| v.parse::<usize>().unwrap_or_else(|_| panic!("{n} must be a whole number")));
    let rank_by = arg(args, "--rank-by").map_or_else(Default::default, |r| serde_json::from_value(r.into()).unwrap_or_else(|_| panic!("--rank-by is one of {}", sweep::RankBy::NAMES.join(", "))));
    let plan = Plan { values, train_bars: bars("--train-bars"), test_bars: bars("--test-bars"), test_start: arg(args, "--test-start").map(str::to_owned), roll_forward: args.iter().any(|a| a == "--roll"), rank_by };
    let d = Limits::default();
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let limits = Limits { combinations: bars("--max-combinations").unwrap_or(d.combinations), time: bars("--max-seconds").map_or(d.time, |s| std::time::Duration::from_secs(s as u64)), workers: cores, ..d };
    Some((plan, limits))
}

fn print_sweep(name: &str, report: &sweep::Report) {
    println!("{name}: {} of {} combinations tried", report.combinations_tried, report.combinations);
    for w in &report.windows {
        let Some(best) = w.rows.first() else { continue };
        let values: Vec<String> = best.values.iter().map(|(k, v)| format!("{k}={v}")).collect();
        println!(
            "  trained {} to {}, tested {} to {}: best {} made {:.1}% in training and {:.1}% in the test (place {} of {}; buy and hold {:.1}%)",
            w.train.from, w.train.to, w.test.from, w.test.to, values.join(", "), best.train.return_pct, best.test.return_pct, best.test_rank, w.rows.len(), best.test.buy_hold_pct
        );
    }
    if let Some(t) = &report.test_periods_together {
        println!("  all test periods: {:.1}%, buy and hold {:.1}%, a gain in {} of {}", t.return_pct, t.buy_hold_pct, t.periods_with_a_gain, t.periods);
    }
    for w in &report.warnings {
        println!("  {w}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = args.first().filter(|a| !a.starts_with("--")).expect("usage: sweep <strategy.sm> [options]");
    let source = std::fs::read_to_string(path).expect("cannot read the strategy");
    let strategy = parse(&source).unwrap_or_else(|e| panic!("{e:?}"));
    let kinds: Vec<String> = arg(&args, "--kinds").unwrap_or("random_walk,sine,trend_up,trend_down,crash").split(',').map(str::to_owned).collect();
    let seeds = seeds(arg(&args, "--seeds").unwrap_or("1-20"));
    let d = Generator::default();
    let num = |n: &str, dflt: f64| arg(&args, n).map_or(dflt, |v| v.parse().unwrap());
    let bars = num("--bars", d.bars as f64) as usize;
    let fee = num("--fee-bps", 0.0);
    let symbol = arg(&args, "--symbol").unwrap_or("TEST").to_owned();
    let params: BTreeMap<String, serde_json::Value> = arg(&args, "--params").map_or_else(BTreeMap::new, |p| serde_json::from_str(p).expect("--params must be a JSON object"));
    let detail = args.iter().any(|a| a == "--detail");

    let options: ezt_broker::options::SimulatedOptions = arg(&args, "--options").map_or_else(Default::default, |o| serde_json::from_str(o).expect("--options must be a JSON object of simulated option settings"));
    let cfg = Config { params: params.clone(), fee_bps: fee, options, ..Default::default() };
    let values = plan(&args);
    let sweep_on = |name: &str, m: &Market| {
        let (plan, limits) = values.as_ref()?;
        print_sweep(name, &sweep::run(&strategy, m, &cfg, plan, limits).unwrap_or_else(|e| panic!("{name}: {e}")));
        Some(())
    };
    let header = || {
        println!(
            "{:<12} {:>9} {:>9} {:>9} {:>9} {:>8} {:>8} {:>7} {:>6} {:>7}",
            "data", "mean %", "median %", "B&H mean", "B&H med", "maxDD %", "B&H DD %", "fills", "in %", "beat B&H"
        )
    };

    if let Some(files) = arg(&args, "--csv") {
        println!("{path}: price files, fee {fee} bps");
        if values.is_none() {
            println!("{:<12} {:>9} {:>9} {:>8} {:>8} {:>7} {:>6} {:>7}", "data", "return %", "B&H %", "maxDD %", "B&H DD %", "fills", "in %", "beat B&H");
        }
        for file in files.split(',') {
            let text = std::fs::read_to_string(file).unwrap_or_else(|e| panic!("{file}: {e}"));
            let series = market::parse_csv(&text, 86_400.0).unwrap_or_else(|e| panic!("{file}: {e}"));
            let (first, last) = (series.first().unwrap().label.clone(), series.last().unwrap().label.clone());
            let m = Market::single(&symbol, series, 86_400.0);
            if sweep_on(file, &m).is_some() {
                continue;
            }
            let b = sim::backtest(&strategy, &m, &cfg).unwrap_or_else(|e| panic!("{file}: {e:?}"));
            let s = &b.stats;
            let name = std::path::Path::new(file).file_stem().map_or(file.to_owned(), |n| n.to_string_lossy().into_owned());
            println!(
                "{name:<12} {:>9.1} {:>9.1} {:>8.1} {:>8.1} {:>7} {:>6.1} {:>7}   ({first} to {last}, {} bars)",
                s.total_return_pct, s.buy_hold_return_pct, s.max_drawdown_pct, max_drawdown_pct(&b.buy_hold), s.fills, s.exposure_pct,
                if s.total_return_pct > s.buy_hold_return_pct { "yes" } else { "no" }, s.bars
            );
        }
        return;
    }

    println!("{path}: {} seeds x {bars} bars, fee {fee} bps", seeds.len());
    if values.is_none() {
        header();
    }
    for kind in &kinds {
        let (mut ret, mut bh, mut dd, mut bh_dd, mut inv, mut fills, mut beat) = (vec![], vec![], vec![], vec![], vec![], 0usize, 0usize);
        for &seed in &seeds {
            let g = Generator {
                kind: kind.clone(),
                seed,
                bars,
                vol: num("--vol", d.vol),
                period: num("--period", d.period as f64) as usize,
                amplitude: num("--amplitude", d.amplitude),
                drift: num("--drift", d.drift),
                ..d.clone()
            };
            let series = market::generate(&g, 86_400.0).expect("generator");
            let m = Market::single(&symbol, series, 86_400.0);
            if sweep_on(&format!("{kind} seed {seed}"), &m).is_some() {
                continue;
            }
            let b = sim::backtest(&strategy, &m, &cfg).unwrap_or_else(|e| panic!("{kind} seed {seed}: {e:?}"));
            let s = &b.stats;
            if detail {
                println!("  {kind:<10} seed {seed:>3}: {:>8.1}% vs B&H {:>7.1}%  maxDD {:>5.1}%  fills {}  in {:.0}%", s.total_return_pct, s.buy_hold_return_pct, s.max_drawdown_pct, s.fills, s.exposure_pct);
            }
            if s.total_return_pct > s.buy_hold_return_pct {
                beat += 1;
            }
            ret.push(s.total_return_pct);
            bh.push(s.buy_hold_return_pct);
            dd.push(s.max_drawdown_pct);
            bh_dd.push(max_drawdown_pct(&b.buy_hold));
            inv.push(s.exposure_pct);
            fills += s.fills;
        }
        if values.is_some() {
            continue;
        }
        let n = seeds.len() as f64;
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        println!(
            "{kind:<12} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>8.1} {:>8.1} {:>7.1} {:>6.1} {:>4}/{}",
            mean(&ret), median(&mut ret.clone()), mean(&bh), median(&mut bh.clone()), median(&mut dd), median(&mut bh_dd), fills as f64 / n, median(&mut inv), beat, seeds.len()
        );
    }
}
