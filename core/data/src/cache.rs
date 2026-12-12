//! History that backtests load from a provider, kept in the configuration database so a
//! repeated backtest reuses it instead of asking the provider again.
//!
//! One record of kind [`HISTORY_CACHE`] per provider, symbol and bar size, named
//! `<provider>/<symbol>/<bar size>`. It holds the bars and the time ranges already asked for
//! (`ranges`), so a range that had no bars (a weekend, a holiday) is not asked for again. A
//! record only counts while the provider's mapping and the address it uses are the ones the
//! bars came from (`fingerprint`); edit the mapping or point it elsewhere and the bars are
//! fetched again. Recent bars (the last day, or two bars, whichever is longer) are never
//! marked as covered, because they may still be forming or be corrected. They are saved
//! apart (`recent`) and reused for one bar, at most [`RECENT_REUSE_SECS`], so that runs
//! made together (the strategies of a comparison) see the same prices and ask only once.
//!
//! Records go through [`crate::ConfigSource`], like provider mappings: the platform database
//! when there is one. Nothing in them is secret.

use crate::barsize::BarSize;
use crate::registry::Registry;
use crate::source::{Bar, Error, ErrorKind, History, Source};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Records of saved provider history.
pub const HISTORY_CACHE: &str = "data_history_cache";
/// Most bars kept in one record. Past this, only the range of the latest request is kept.
pub const MAX_CACHED_BARS: usize = 200_000;

/// Longest time bars that may still change are reused before asking again.
pub const RECENT_REUSE_SECS: i64 = 15 * 60;

/// Bars that may still change, as the provider sent them at `at`.
struct Recent {
    from: i64,
    to: i64,
    at: i64,
    bars: BTreeMap<i64, Bar>,
}

impl Recent {
    /// The range these bars answer for at `now`, while they are young enough.
    fn range(&self, now: i64, reuse: i64) -> Option<(i64, i64)> {
        let age = now - self.at;
        // A request that reached the present also answers for the moments since.
        let to = if self.to >= self.at { self.at + reuse } else { self.to };
        (0..reuse).contains(&age).then_some((self.from, to))
    }
}

/// Bars loaded for a backtest, and where they came from.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Loaded {
    pub bars: Vec<Bar>,
    pub meta: BTreeMap<String, String>,
    /// Bars that came from the saved history.
    pub from_cache: usize,
    /// Bars the provider sent for this request.
    pub fetched: usize,
    /// Requests made to the provider (history pages are counted once per range).
    pub requests: usize,
    /// Set when the history could not be saved; the bars are still good.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_note: Option<String>,
}

/// The record name for a provider, symbol and size, if it fits in a record name.
pub fn record_name(provider: &str, symbol: &str, size: &BarSize) -> Option<String> {
    let n = format!("{provider}/{symbol}/{size}");
    (!symbol.is_empty() && n.len() <= 120 && n.trim() == n && !n.chars().any(|c| c.is_control())).then_some(n)
}

/// A stable 64-bit FNV-1a hash, written in hex.
fn fnv(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Sorts and joins ranges that overlap or touch (`[a, b]` and `[b + 1, c]`).
pub fn merge_ranges(mut ranges: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    ranges.retain(|(a, b)| a <= b);
    ranges.sort();
    let mut out: Vec<(i64, i64)> = vec![];
    for (a, b) in ranges {
        match out.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// The parts of `[start, end]` that no range covers.
pub fn gaps(start: i64, end: i64, covered: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut out = vec![];
    let mut at = start;
    for &(a, b) in covered {
        if at > end {
            break;
        }
        if b < at {
            continue;
        }
        if a > at {
            out.push((at, (a - 1).min(end)));
        }
        at = at.max(b.saturating_add(1));
    }
    if at <= end {
        out.push((at, end));
    }
    out
}

/// What is saved for one provider, symbol and size.
#[derive(Default)]
struct Saved {
    ranges: Vec<(i64, i64)>,
    bars: BTreeMap<i64, Bar>,
    meta: BTreeMap<String, String>,
    recent: Option<Recent>,
}

fn read_bars(v: Option<&Value>) -> BTreeMap<i64, Bar> {
    let bar = |x: &Value| {
        let f = |i: usize| x.get(i).and_then(Value::as_f64);
        Some(Bar { time: x.get(0)?.as_i64()?, open: f(1)?, high: f(2)?, low: f(3)?, close: f(4)?, volume: f(5)? })
    };
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(bar).map(|b| (b.time, b)).collect()).unwrap_or_default()
}

fn bar_rows(bars: &BTreeMap<i64, Bar>) -> Vec<Value> {
    bars.values().map(|b| json!([b.time, b.open, b.high, b.low, b.close, b.volume])).collect()
}

impl Saved {
    fn read(v: &Value, fingerprint: &str) -> Saved {
        if v.get("fingerprint").and_then(Value::as_str) != Some(fingerprint) {
            return Saved::default();
        }
        let pair = |x: &Value| Some((x.get(0)?.as_i64()?, x.get(1)?.as_i64()?));
        let ranges = v.get("ranges").and_then(Value::as_array).map(|a| a.iter().filter_map(pair).collect()).unwrap_or_default();
        let bars = read_bars(v.get("bars"));
        let recent = v.get("recent").and_then(|r| {
            let n = |k: &str| r.get(k).and_then(Value::as_i64);
            Some(Recent { from: n("from")?, to: n("to")?, at: n("at")?, bars: read_bars(r.get("bars")) })
        });
        let meta = v.get("meta").and_then(|m| serde_json::from_value(m.clone()).ok()).unwrap_or_default();
        Saved { ranges: merge_ranges(ranges), bars, meta, recent }
    }

    fn covers(&self, t: i64) -> bool {
        self.ranges.iter().any(|(a, b)| *a <= t && t <= *b)
    }

    /// Keeps only the bars inside the covered ranges.
    fn tidy(&mut self) {
        let ranges = self.ranges.clone();
        self.bars.retain(|t, _| ranges.iter().any(|(a, b)| a <= t && t <= b));
    }

    fn body(&self, provider: &str, symbol: &str, size: &BarSize, fingerprint: &str, now: i64) -> Value {
        let mut body = json!({
            "provider": provider,
            "symbol": symbol,
            "bar_size": size.to_string(),
            "fingerprint": fingerprint,
            "updated_at": now,
            "ranges": self.ranges.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            "meta": self.meta,
            "bars": bar_rows(&self.bars),
        });
        if let Some(r) = &self.recent {
            body["recent"] = json!({ "from": r.from, "to": r.to, "at": r.at, "bars": bar_rows(&r.bars) });
        }
        body
    }
}

impl Registry {
    /// Identifies the mapping and the address bars come from; saved bars count only while
    /// it is unchanged.
    fn history_fingerprint(&self, provider: &str) -> Result<String, Error> {
        let spec = self.spec(provider).map_err(|e| Error::new(ErrorKind::Config, e))?;
        let (hosts, _) = Source::hosts(&spec, self.keys());
        let mut mapping = serde_json::to_value(&spec).map_err(|e| Error::new(ErrorKind::Config, e.to_string()))?;
        // Words shown to people do not change the bars.
        if let Some(m) = mapping.as_object_mut() {
            m.remove("description");
            m.remove("docs_url");
        }
        Ok(fnv(&format!("{mapping}\n{}", hosts.join(","))))
    }

    /// Bars of `size` whose start is in `[start, end]` (end is cut at `now`), oldest first,
    /// from the saved history where it covers the range and from the provider for the rest.
    /// What the provider sends is saved for next time. `refresh` ignores what was saved.
    pub fn history_cached(&self, provider: &str, symbol: &str, size: &BarSize, start: i64, end: i64, now: i64, refresh: bool) -> Result<Loaded, Error> {
        let end = end.min(now);
        if start > end {
            return Err(Error::new(ErrorKind::Config, "the start of the range is after its end (or in the future)"));
        }
        let spec = self.spec(provider).map_err(|e| Error::new(ErrorKind::Config, e))?;
        if spec.plan(size).is_none() {
            let have: Vec<String> = spec.native_sizes().iter().map(|b| b.to_string()).collect();
            return Err(Error::new(ErrorKind::Config, format!("{provider} cannot provide {size} bars (it serves: {})", if have.is_empty() { "none".into() } else { have.join(", ") })));
        }
        if spec.history.is_empty() {
            return Err(Error::new(ErrorKind::Config, format!("{provider} has no history endpoint in its mapping")));
        }
        let fingerprint = self.history_fingerprint(provider)?;
        let name = record_name(provider, symbol, size);
        let mut saved = match (&name, refresh) {
            (Some(n), false) => self.config().get(HISTORY_CACHE, n).ok().flatten().map(|v| Saved::read(&v, &fingerprint)).unwrap_or_default(),
            _ => Saved::default(),
        };
        // Bars this recent may still change, so they are never marked as covered.
        let settled = now - (2 * size.secs()).max(86_400);
        let reuse = size.secs().min(RECENT_REUSE_SECS);
        let young = saved.recent.as_ref().and_then(|r| r.range(now, reuse));
        if young.is_none() {
            saved.recent = None;
        }
        let missing = gaps(start, end, &merge_ranges(saved.ranges.iter().copied().chain(young).collect()));
        // What is already here: settled bars, and recent ones that are still young.
        let mut answer: BTreeMap<i64, Bar> = saved.bars.range(start..=end).filter(|(t, _)| saved.covers(**t)).map(|(t, b)| (*t, *b)).collect();
        if let (Some(r), Some((a, b))) = (&saved.recent, young) {
            answer.extend(r.bars.range(start..=end).filter(|(t, _)| (a..=b).contains(*t)).map(|(t, b)| (*t, *b)));
        }
        let from_cache = answer.len();
        let mut loaded = Loaded { from_cache, ..Default::default() };
        let mut fresh: BTreeMap<i64, Bar> = BTreeMap::new();
        let mut failure = None;
        let mut changed = false;
        if !missing.is_empty() {
            let source = self.open(provider)?;
            for &(a, b) in &missing {
                loaded.requests += 1;
                match source.history(symbol, size, a, b) {
                    Ok(History { bars, meta }) => {
                        loaded.fetched += bars.len();
                        changed = true;
                        if saved.meta.is_empty() {
                            saved.meta = meta;
                        }
                        for bar in bars {
                            fresh.insert(bar.time, bar);
                        }
                        if a <= settled {
                            saved.ranges.push((a, b.min(settled)));
                        }
                        if b > settled {
                            let from = a.max(settled.saturating_add(1));
                            let sent = fresh.range(from..=b).map(|(t, bar)| (*t, *bar));
                            match &mut saved.recent {
                                // Joined to what was there: it stays as old as its oldest part.
                                Some(r) if from <= r.to.saturating_add(reuse) && b.saturating_add(1) >= r.from => {
                                    (r.from, r.to) = (r.from.min(from), r.to.max(b));
                                    r.bars.extend(sent);
                                }
                                _ => saved.recent = Some(Recent { from, to: b, at: now, bars: sent.collect() }),
                            }
                        }
                    }
                    Err(e) => {
                        failure = Some(e);
                        break;
                    }
                }
            }
        }
        // The answer: the bars that were here, and the fetched ones for the rest.
        answer.extend(fresh.iter().map(|(t, b)| (*t, *b)));
        if changed {
            saved.ranges = merge_ranges(std::mem::take(&mut saved.ranges));
            saved.bars.extend(fresh);
            saved.tidy();
            if saved.bars.len() > MAX_CACHED_BARS {
                saved.ranges = merge_ranges(saved.ranges.iter().map(|&(a, b)| (a.max(start), b.min(end))).collect());
                saved.tidy();
            }
            loaded.cache_note = match &name {
                None => Some("this symbol's history can't be saved (its name is too long)".into()),
                Some(_) if saved.bars.len() > MAX_CACHED_BARS => Some(format!("more than {MAX_CACHED_BARS} bars; this history was not saved")),
                Some(n) => self.config().put(HISTORY_CACHE, n, &saved.body(provider, symbol, size, &fingerprint, now)).err().map(|e| format!("the history could not be saved: {e}")),
            };
        }
        if let Some(e) = failure {
            return Err(e);
        }
        loaded.meta = saved.meta;
        loaded.bars = answer.into_values().collect();
        Ok(loaded)
    }

    /// The most recent `n` finished bars of `size` (bars that start before the current one),
    /// through the saved history. Intraday bars skip nights, weekends and holidays, so the
    /// range asked for is widened until `n` bars are found or the provider has no older ones.
    pub fn last_bars_cached(&self, provider: &str, symbol: &str, size: &BarSize, n: usize, now: i64, refresh: bool) -> Result<Loaded, Error> {
        let n = n.max(1);
        let end = size.floor(now) - 1;
        // Start as if the market were open around the clock, then reach further back.
        let mut span = size.secs().saturating_mul(n as i64 + 1).max(size.secs());
        let mut total = Loaded::default();
        let mut bars: BTreeMap<i64, Bar> = BTreeMap::new();
        let mut upto = end;
        for attempt in 0..8 {
            let start = size.floor(end.saturating_sub(span));
            if start > upto {
                break;
            }
            let got = self.history_cached(provider, symbol, size, start, upto, now, refresh)?;
            total.requests += got.requests;
            total.fetched += got.fetched;
            total.from_cache += got.from_cache;
            total.cache_note = got.cache_note.or(total.cache_note);
            if total.meta.is_empty() {
                total.meta = got.meta;
            }
            let found = got.bars.len();
            bars.extend(got.bars.into_iter().map(|b| (b.time, b)));
            // Stop when there are enough bars, or when reaching back found nothing older.
            if bars.len() >= n || (attempt > 0 && found == 0) {
                break;
            }
            upto = start - 1;
            span = span.saturating_mul(4);
        }
        total.bars = bars.into_values().collect();
        let keep = total.bars.len().saturating_sub(n);
        total.bars.drain(..keep);
        total.from_cache = total.from_cache.min(total.bars.len());
        Ok(total)
    }

    /// Removes saved history: of one provider, or of all. Returns how many records went.
    pub fn clear_history_cache(&self, provider: Option<&str>) -> Result<usize, String> {
        let mut gone = 0;
        for name in self.config().list(HISTORY_CACHE)? {
            let mine = provider.map(|p| name.starts_with(&format!("{p}/"))).unwrap_or(true);
            if mine && self.config().delete(HISTORY_CACHE, &name)? {
                gone += 1;
            }
        }
        Ok(gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_merge_and_leave_gaps() {
        assert_eq!(merge_ranges(vec![(10, 20), (1, 5), (6, 8), (30, 40), (35, 50), (9, 3)]), vec![(1, 8), (10, 20), (30, 50)]);
        let covered = vec![(1, 8), (10, 20), (30, 50)];
        assert_eq!(gaps(0, 60, &covered), vec![(0, 0), (9, 9), (21, 29), (51, 60)]);
        assert_eq!(gaps(2, 7, &covered), vec![]);
        assert_eq!(gaps(15, 35, &covered), vec![(21, 29)]);
        assert_eq!(gaps(0, 60, &[]), vec![(0, 60)]);
    }

    #[test]
    fn record_names_fit_the_database() {
        let day: BarSize = "1day".parse().unwrap();
        assert_eq!(record_name("twelvedata", "BTC/USD", &day).as_deref(), Some("twelvedata/BTC/USD/1day"));
        assert!(record_name("p", &"X".repeat(200), &day).is_none());
        assert!(record_name("p", "", &day).is_none());
    }

    #[test]
    fn the_fingerprint_hash_is_stable() {
        assert_eq!(fnv(""), "cbf29ce484222325");
        assert_eq!(fnv("a"), "af63dc4c8601ec8c");
    }
}
