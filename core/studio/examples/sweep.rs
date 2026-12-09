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
//! parameter overrides), `--symbol`, `--detail` (one line per run).

use std::collections::BTreeMap;
use studio::market::{self, Generator, Market};
use studio::model::parse;
use studio::sim::{self, Config};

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

    println!("{path}: {} seeds x {bars} bars, fee {fee} bps", seeds.len());
    println!("{:<12} {:>9} {:>9} {:>9} {:>9} {:>8} {:>7} {:>7}", "pattern", "mean %", "median %", "B&H mean", "B&H med", "maxDD %", "fills", "beat B&H");
    for kind in &kinds {
        let (mut ret, mut bh, mut dd, mut fills, mut beat) = (vec![], vec![], vec![], 0usize, 0usize);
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
            let cfg = Config { params: params.clone(), fee_bps: fee, ..Default::default() };
            let b = sim::backtest(&strategy, &m, &cfg).unwrap_or_else(|e| panic!("{kind} seed {seed}: {e:?}"));
            let s = &b.stats;
            if detail {
                println!("  {kind:<10} seed {seed:>3}: {:>8.1}% vs B&H {:>7.1}%  maxDD {:>5.1}%  fills {}", s.total_return_pct, s.buy_hold_return_pct, s.max_drawdown_pct, s.fills);
            }
            if s.total_return_pct > s.buy_hold_return_pct {
                beat += 1;
            }
            ret.push(s.total_return_pct);
            bh.push(s.buy_hold_return_pct);
            dd.push(s.max_drawdown_pct);
            fills += s.fills;
        }
        let n = seeds.len() as f64;
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        println!(
            "{kind:<12} {:>9.1} {:>9.1} {:>9.1} {:>9.1} {:>8.1} {:>7.1} {:>4}/{}",
            mean(&ret), median(&mut ret.clone()), mean(&bh), median(&mut bh.clone()), median(&mut dd), fills as f64 / n, beat, seeds.len()
        );
    }
}
