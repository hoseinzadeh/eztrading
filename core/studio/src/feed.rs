//! Market-data feeds for live (paper) deployments. A polled feed delivers one bar per
//! symbol each time it is asked, and the deployment's thread paces the asking. A pushed feed
//! (`stream`) calls back with each price as it arrives, and the strategy runs on each one.

use crate::market::{self, Bar, GenStream, Generator, MAX_BARS, MAX_SYMBOLS};
use ezt_data::{BarSize, Registry, Source};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub const MIN_TICK_MS: u64 = 20;
pub const MAX_TICK_MS: u64 = 3_600_000;

fn default_symbol() -> String {
    "TEST".into()
}

fn default_tick() -> u64 {
    1_000
}

fn default_interval() -> u64 {
    60
}

fn default_reconnect_ms() -> u64 {
    1_000
}

/// Bounds for a stream's settings.
pub const MAX_MIN_STEP_MS: u64 = 3_600_000;
pub const MIN_RECONNECT_MS: u64 = 10;
pub const MAX_RECONNECT_MS: u64 = 600_000;

/// Where a deployment's prices come from. Stored with the deployment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FeedSpec {
    /// Plays a historical series back one bar per tick; the deployment finishes when it ends.
    Replay {
        #[serde(default = "default_symbol")]
        symbol: String,
        data: ReplayData,
        #[serde(default = "default_tick")]
        tick_ms: u64,
    },
    /// An endless synthetic stream (deterministic for a seed), one bar per tick.
    Simulated {
        #[serde(default = "default_symbol")]
        symbol: String,
        #[serde(default)]
        generator: Generator,
        #[serde(default = "default_tick")]
        tick_ms: u64,
    },
    /// Prices from a market-data provider set up in Settings (`data-providers/<name>.json`),
    /// asked every `interval_secs` seconds. With `bar_size`, each ask delivers the newest finished
    /// bar of that size, once; without it, the bar is the latest quote.
    Data {
        provider: String,
        symbols: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bar_size: Option<BarSize>,
        #[serde(default = "default_interval")]
        interval_secs: u64,
    },
    /// Deployments saved before providers were configurable: the same as a `data` feed of quotes
    /// from a provider the user set up under the name `twelvedata` (none is built in; without
    /// one, deploying says so).
    TwelveData {
        symbols: Vec<String>,
        #[serde(default = "default_interval")]
        interval_secs: u64,
    },
    /// Prices pushed by a market-data provider whose mapping has a `stream` section (a WebSocket),
    /// applied as they arrive: processes that `listen` wake on each new price, and `every 50 ms`
    /// means 50 ms of wall-clock time. Each step is recorded with its time, so a restart replays
    /// exactly what happened.
    Stream {
        provider: String,
        symbols: Vec<String>,
        /// At most one step per this many milliseconds; prices that arrive in between are merged
        /// into the next step (the newest price of each symbol wins). 0: every price is a step.
        #[serde(default)]
        min_step_ms: u64,
        /// How long to wait before reconnecting after the stream drops.
        #[serde(default = "default_reconnect_ms")]
        reconnect_ms: u64,
    },
    /// Quotes from a brokerage connection (`brokers/<name>.json`), polled every `tick_ms`.
    /// The bar is the sampled last price. Uses its own read-only connection.
    Broker {
        broker: String,
        symbols: Vec<String>,
        #[serde(default = "default_broker_tick")]
        tick_ms: u64,
    },
}

fn default_broker_tick() -> u64 {
    60_000
}

pub const MIN_BROKER_TICK_MS: u64 = 250;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum ReplayData {
    Generate { generator: Generator },
    Csv { csv: String },
}

impl FeedSpec {
    /// Whether the bars carry the dates of a real market.
    pub fn real_dates(&self) -> bool {
        match self {
            FeedSpec::Simulated { .. } | FeedSpec::Replay { data: ReplayData::Generate { .. }, .. } => false,
            FeedSpec::Replay { data: ReplayData::Csv { csv }, .. } => market::csv_has_dates(csv),
            _ => true,
        }
    }

    /// Whether a bar is the price at its time, not a period that starts then.
    pub fn is_quotes(&self) -> bool {
        matches!(self, FeedSpec::Data { bar_size: None, .. } | FeedSpec::TwelveData { .. } | FeedSpec::Broker { .. })
    }

    pub fn symbols(&self) -> Vec<String> {
        match self {
            FeedSpec::Replay { symbol, .. } | FeedSpec::Simulated { symbol, .. } => vec![symbol.clone()],
            FeedSpec::Data { symbols, .. } | FeedSpec::TwelveData { symbols, .. } | FeedSpec::Broker { symbols, .. } | FeedSpec::Stream { symbols, .. } => symbols.clone(),
        }
    }

    /// Wall-clock time between bars (for a stream: the wait before reconnecting).
    pub fn tick(&self) -> Duration {
        match self {
            FeedSpec::Stream { reconnect_ms, .. } => Duration::from_millis(*reconnect_ms),
            FeedSpec::Replay { tick_ms, .. } | FeedSpec::Simulated { tick_ms, .. } => Duration::from_millis(*tick_ms),
            FeedSpec::Data { interval_secs, .. } | FeedSpec::TwelveData { interval_secs, .. } => Duration::from_secs(*interval_secs),
            FeedSpec::Broker { tick_ms, .. } => Duration::from_millis(*tick_ms),
        }
    }

    /// The bar length a deployment uses when it does not set one.
    pub fn default_bar_seconds(&self) -> f64 {
        match self {
            FeedSpec::Data { bar_size: Some(b), .. } => b.secs() as f64,
            FeedSpec::Data { interval_secs, .. } | FeedSpec::TwelveData { interval_secs, .. } => *interval_secs as f64,
            FeedSpec::Broker { tick_ms, .. } => (*tick_ms as f64 / 1000.0).max(1.0),
            // Steps are not bars; this only labels the history for charts and statistics.
            FeedSpec::Stream { .. } => 1.0,
            FeedSpec::Replay { .. } | FeedSpec::Simulated { .. } => 86_400.0,
        }
    }

    /// True for feeds of real market prices (not synthetic or replayed data).
    pub fn is_real(&self) -> bool {
        !matches!(self, FeedSpec::Replay { .. } | FeedSpec::Simulated { .. })
    }

    /// True for feeds that push each price as it arrives (the strategy runs on the wall clock).
    pub fn is_pushed(&self) -> bool {
        matches!(self, FeedSpec::Stream { .. })
    }

    /// A one-line description for lists.
    pub fn describe(&self) -> String {
        match self {
            FeedSpec::Replay { symbol, data, tick_ms } => {
                let what = match data {
                    ReplayData::Generate { generator } => format!("{} replay, {} bars", generator.kind, generator.bars),
                    ReplayData::Csv { .. } => "CSV replay".to_owned(),
                };
                format!("{symbol}: {what}, one bar per {}", fmt_ms(*tick_ms))
            }
            FeedSpec::Simulated { symbol, generator, tick_ms } => format!("{symbol}: simulated {} stream, one bar per {}", generator.kind, fmt_ms(*tick_ms)),
            FeedSpec::Data { provider, symbols, bar_size: Some(b), interval_secs } => format!("{}: {b} bars from {provider}, checked every {interval_secs}s", symbols.join(", ")),
            FeedSpec::Data { provider, symbols, bar_size: None, interval_secs } => format!("{}: quotes from {provider} every {interval_secs}s", symbols.join(", ")),
            FeedSpec::TwelveData { symbols, interval_secs, .. } => format!("{}: Twelve Data every {interval_secs}s", symbols.join(", ")),
            FeedSpec::Broker { broker, symbols, tick_ms } => format!("{}: quotes from {broker} every {}", symbols.join(", "), fmt_ms(*tick_ms)),
            FeedSpec::Stream { provider, symbols, min_step_ms: 0, .. } => format!("{}: each price from {provider} as it arrives", symbols.join(", ")),
            FeedSpec::Stream { provider, symbols, min_step_ms, .. } => format!("{}: prices from {provider} as they arrive, at most one step per {}", symbols.join(", "), fmt_ms(*min_step_ms)),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let symbols = self.symbols();
        if symbols.is_empty() || symbols.len() > MAX_SYMBOLS {
            return Err(format!("between 1 and {MAX_SYMBOLS} symbols are required"));
        }
        for s in &symbols {
            if !valid_symbol(s) {
                return Err(format!("invalid symbol `{s}` (letters, digits and `. : / -`, up to 20 characters)"));
            }
        }
        match self {
            FeedSpec::Replay { tick_ms, .. } | FeedSpec::Simulated { tick_ms, .. } => {
                if !(MIN_TICK_MS..=MAX_TICK_MS).contains(tick_ms) {
                    return Err(format!("tick_ms must be between {MIN_TICK_MS} and {MAX_TICK_MS}"));
                }
            }
            FeedSpec::Data { provider, interval_secs, .. } => {
                if !ezt_data::spec::valid_name(provider) {
                    return Err("the market-data feed needs the name of a provider".into());
                }
                if !(5..=86_400).contains(interval_secs) {
                    return Err("interval_secs must be between 5 and 86400".into());
                }
            }
            FeedSpec::TwelveData { interval_secs, .. } => {
                if !(5..=86_400).contains(interval_secs) {
                    return Err("interval_secs must be between 5 and 86400".into());
                }
            }
            FeedSpec::Stream { provider, min_step_ms, reconnect_ms, .. } => {
                if !ezt_data::spec::valid_name(provider) {
                    return Err("the stream needs the name of a market-data provider".into());
                }
                if *min_step_ms > MAX_MIN_STEP_MS {
                    return Err(format!("min_step_ms must be between 0 and {MAX_MIN_STEP_MS}"));
                }
                if !(MIN_RECONNECT_MS..=MAX_RECONNECT_MS).contains(reconnect_ms) {
                    return Err(format!("reconnect_ms must be between {MIN_RECONNECT_MS} and {MAX_RECONNECT_MS}"));
                }
            }
            FeedSpec::Broker { broker, tick_ms, .. } => {
                if !crate::brokers::valid_name(broker) {
                    return Err("the broker feed needs the name of a connection".into());
                }
                if !(MIN_BROKER_TICK_MS..=MAX_TICK_MS).contains(tick_ms) {
                    return Err(format!("tick_ms must be between {MIN_BROKER_TICK_MS} and {MAX_TICK_MS}"));
                }
            }
        }
        Ok(())
    }
}

fn fmt_ms(ms: u64) -> String {
    if ms >= 1000 && ms % 1000 == 0 { format!("{}s", ms / 1000) } else { format!("{ms}ms") }
}

pub fn valid_symbol(s: &str) -> bool {
    !s.is_empty() && s.len() <= 20 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '/' | '-'))
}

pub enum Poll {
    Bars(BTreeMap<String, Bar>),
    /// Nothing new yet (the current bar has not finished); ask again next tick.
    Wait,
    /// The feed has no more data (a finished replay).
    End,
    /// A transient failure; asking again later may succeed.
    Failed(String),
}

pub trait Feed: Send {
    fn next(&mut self) -> Poll;
    /// Fast-forwards over `n` bars that were already delivered before a restart.
    fn skip(&mut self, n: usize);
    /// Delivers only bars that start after `time` (Unix seconds): the newest bar the deployment
    /// already has. Only feeds of finished bars from a market-data provider use it; this is
    /// exact where [`Feed::skip`] has to guess that the newest bar was applied.
    fn resume_after(&mut self, _time: i64) {}
}

/// One price pushed by a stream.
#[derive(Debug, Clone, PartialEq)]
pub struct Pushed {
    pub symbol: String,
    pub price: f64,
}

/// A feed that calls back with each price as it arrives.
pub trait Push: Send {
    /// Connects and calls `on_price` for every price until `stop` is set (returns `Ok`), or
    /// until the connection fails or closes (returns `Err`; the caller reconnects).
    fn run(&mut self, stop: &AtomicBool, on_price: &mut dyn FnMut(Pushed)) -> Result<(), String>;
}

/// A feed as a deployment runs it.
pub enum Opened {
    /// Asked for a bar on a timer.
    Polled(Box<dyn Feed>),
    /// Pushes each price as it arrives.
    Pushed(Box<dyn Push>),
}

impl Opened {
    pub fn skip(&mut self, n: usize) {
        if let Opened::Polled(f) = self {
            f.skip(n);
        }
    }

    pub fn resume_after(&mut self, time: i64) {
        if let Opened::Polled(f) = self {
            f.resume_after(time);
        }
    }
}

/// Opens any feed: polled feeds as `open_with` does, streams as `Opened::Pushed`.
pub fn open_any(spec: &FeedSpec, bar_secs: f64, brokers: Option<&crate::brokers::Brokers>, data: Option<&Registry>) -> Result<Opened, String> {
    match spec {
        FeedSpec::Stream { provider, symbols, .. } => {
            spec.validate()?;
            let reg = data.ok_or("market-data streams are not available here")?;
            Ok(Opened::Pushed(Box::new(StreamFeed::open(reg, provider, symbols.clone())?)))
        }
        _ => open_with(spec, bar_secs, brokers, data).map(Opened::Polled),
    }
}

/// Prices from a provider's WebSocket stream, as its mapping describes.
pub struct StreamFeed {
    source: Source,
    symbols: Vec<String>,
}

impl StreamFeed {
    pub fn open(reg: &Registry, provider: &str, symbols: Vec<String>) -> Result<Self, String> {
        // Say what is missing in the mapping before asking for its keys.
        if reg.spec(provider)?.stream.is_none() {
            return Err(format!("{provider} has no stream in its mapping; use a polled market-data feed, or add a `stream` section"));
        }
        let source = reg.open(provider).map_err(|e| e.message)?;
        Ok(Self { source, symbols })
    }
}

impl Push for StreamFeed {
    fn run(&mut self, stop: &AtomicBool, on_price: &mut dyn FnMut(Pushed)) -> Result<(), String> {
        self.source.stream(&self.symbols, stop, &mut |t| on_price(Pushed { symbol: t.symbol, price: t.price })).map_err(|e| e.message)
    }
}

/// Builds the feed for a spec. `bar_secs` labels synthetic bars.
pub fn open(spec: &FeedSpec, bar_secs: f64) -> Result<Box<dyn Feed>, String> {
    open_with(spec, bar_secs, None, None)
}

/// Like `open`, with the registries that broker quote feeds and market-data feeds connect
/// through. API keys are looked up by the data registry and never stored with the deployment.
pub fn open_with(spec: &FeedSpec, bar_secs: f64, brokers: Option<&crate::brokers::Brokers>, data: Option<&Registry>) -> Result<Box<dyn Feed>, String> {
    spec.validate()?;
    Ok(match spec {
        FeedSpec::Replay { symbol, data, .. } => {
            let bars = match data {
                ReplayData::Generate { generator } => market::generate(generator, bar_secs)?,
                ReplayData::Csv { csv } => market::parse_csv(csv, bar_secs)?,
            };
            if bars.len() > MAX_BARS {
                return Err(format!("at most {MAX_BARS} bars"));
            }
            Box::new(ReplayFeed { symbol: symbol.clone(), bars, pos: 0 })
        }
        FeedSpec::Simulated { symbol, generator, .. } => Box::new(SimFeed { symbol: symbol.clone(), stream: GenStream::new(generator, bar_secs)? }),
        FeedSpec::Data { provider, symbols, bar_size, .. } => {
            let reg = data.ok_or("market-data feeds are not available here")?;
            Box::new(DataFeed::open(reg, provider, symbols.clone(), *bar_size)?)
        }
        FeedSpec::TwelveData { symbols, .. } => {
            let reg = data.ok_or("market-data feeds are not available here")?;
            Box::new(DataFeed::open(reg, "twelvedata", symbols.clone(), None)?)
        }
        FeedSpec::Stream { .. } => return Err("a stream pushes its prices; open it with `open_any`".into()),
        FeedSpec::Broker { broker, symbols, .. } => {
            let reg = brokers.ok_or("broker quote feeds are not available here")?;
            Box::new(BrokerFeed { broker: reg.connect(broker)?, symbols: symbols.clone() })
        }
    })
}

/// Samples the last price from a brokerage. The connection builds its HTTP client on first use,
/// on the deployment's own thread.
pub struct BrokerFeed {
    broker: Box<dyn ezt_broker::Broker>,
    symbols: Vec<String>,
}

impl Feed for BrokerFeed {
    fn next(&mut self) -> Poll {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let label = market::iso_timestamp(now);
        let mut bars = BTreeMap::new();
        for sym in &self.symbols {
            match self.broker.quote(sym) {
                Ok(q) if q.last.is_finite() && q.last > 0.0 => {
                    bars.insert(sym.clone(), Bar { label: label.clone(), open: q.last, high: q.last, low: q.last, close: q.last, volume: 0.0 });
                }
                Ok(_) => return Poll::Failed(format!("{sym}: the quote has no valid price")),
                Err(e) => return Poll::Failed(format!("{sym}: {}", e.message)),
            }
        }
        Poll::Bars(bars)
    }

    fn skip(&mut self, _n: usize) {}
}

pub struct ReplayFeed {
    symbol: String,
    bars: Vec<Bar>,
    pos: usize,
}

impl Feed for ReplayFeed {
    fn next(&mut self) -> Poll {
        match self.bars.get(self.pos) {
            Some(b) => {
                self.pos += 1;
                Poll::Bars(BTreeMap::from([(self.symbol.clone(), b.clone())]))
            }
            None => Poll::End,
        }
    }

    fn skip(&mut self, n: usize) {
        self.pos = (self.pos + n).min(self.bars.len());
    }
}

pub struct SimFeed {
    symbol: String,
    stream: GenStream,
}

impl Feed for SimFeed {
    fn next(&mut self) -> Poll {
        Poll::Bars(BTreeMap::from([(self.symbol.clone(), self.stream.next_bar())]))
    }

    fn skip(&mut self, n: usize) {
        for _ in 0..n.min(MAX_BARS * 5) {
            self.stream.next_bar();
        }
    }
}

/// Quotes or bars from a provider mapping. The HTTP client is built on first use, on the
/// deployment's own thread (`reqwest::blocking` panics if it is created inside an async runtime).
pub struct DataFeed {
    source: Source,
    symbols: Vec<String>,
    bar_size: Option<BarSize>,
    /// Start time of the newest bar delivered (bar mode).
    last: Option<i64>,
    /// After a restart, the newest finished bar was probably delivered already.
    resumed: bool,
}

impl DataFeed {
    pub fn open(reg: &Registry, provider: &str, symbols: Vec<String>, bar_size: Option<BarSize>) -> Result<Self, String> {
        let source = reg.open(provider).map_err(|e| e.message)?;
        let spec = source.spec();
        match &bar_size {
            Some(b) if spec.plan(b).is_none() => {
                let have: Vec<String> = spec.native_sizes().iter().map(|s| s.to_string()).collect();
                return Err(format!("{provider} cannot provide {b} bars (it serves: {})", if have.is_empty() { "none".into() } else { have.join(", ") }));
            }
            None if spec.quote.is_none() => return Err(format!("{provider} has no quote endpoint; choose a bar size")),
            _ => {}
        }
        Ok(Self { source, symbols, bar_size, last: None, resumed: false })
    }

    fn quotes(&self) -> Poll {
        let label = market::iso_timestamp(now());
        let mut bars = BTreeMap::new();
        for sym in &self.symbols {
            match self.source.quote(sym) {
                Ok(q) => match q.price().filter(|p| p.is_finite() && *p > 0.0) {
                    Some(p) => {
                        bars.insert(sym.clone(), Bar { label: label.clone(), open: p, high: p, low: p, close: p, volume: 0.0 });
                    }
                    None => return Poll::Failed(format!("{sym}: the quote has no valid price")),
                },
                Err(e) => return Poll::Failed(format!("{sym}: {}", e.message)),
            }
        }
        Poll::Bars(bars)
    }

    fn bars(&mut self, size: BarSize) -> Poll {
        let now = now();
        let mut out = BTreeMap::new();
        let mut newest = i64::MIN;
        for sym in &self.symbols {
            let h = match self.source.latest(sym, &size, 3, now) {
                Ok(h) => h,
                Err(e) => return Poll::Failed(format!("{sym}: {}", e.message)),
            };
            // The newest bar that has finished; a forming one would change before the next ask.
            let Some(b) = h.bars.iter().rev().find(|b| size.next(b.time) <= now) else { return Poll::Wait };
            newest = newest.max(b.time);
            out.insert(sym.clone(), Bar { label: market::iso_timestamp(b.time), open: b.open, high: b.high, low: b.low, close: b.close, volume: b.volume });
        }
        if std::mem::take(&mut self.resumed) && self.last.is_none() {
            self.last = Some(newest);
            return Poll::Wait;
        }
        if self.last.is_some_and(|l| newest <= l) {
            return Poll::Wait;
        }
        self.last = Some(newest);
        Poll::Bars(out)
    }
}

/// The most past bars a deployment can start with ([`past_bars`]).
pub const MAX_WARMUP_BARS: usize = 1000;

/// The last `n` finished bars of `size` for each symbol from a market-data provider, oldest first,
/// keeping only the times every symbol has. Used to give a new deployment the history its strategy
/// needs (a 50-day average, say) so it can act on its first live bar.
pub fn past_bars(reg: &Registry, provider: &str, symbols: &[String], size: BarSize, n: usize, now: i64) -> Result<Vec<BTreeMap<String, Bar>>, String> {
    if n == 0 {
        return Ok(vec![]);
    }
    if n > MAX_WARMUP_BARS {
        return Err(format!("at most {MAX_WARMUP_BARS} past bars"));
    }
    let source = reg.open(provider).map_err(|e| e.message)?;
    if source.spec().plan(&size).is_none() {
        return Err(format!("{provider} cannot provide {size} bars"));
    }
    // Ask for a longer span than `n` bars: markets close at night and at weekends.
    let ask = n * 2 + 10;
    let mut by_time: BTreeMap<i64, BTreeMap<String, Bar>> = BTreeMap::new();
    for sym in symbols {
        let h = source.latest(sym, &size, ask, now).map_err(|e| format!("past prices of {sym}: {}", e.message))?;
        for b in h.bars.iter().filter(|b| size.next(b.time) <= now && b.close.is_finite() && b.close > 0.0) {
            by_time.entry(b.time).or_default().insert(sym.clone(), Bar { label: market::iso_timestamp(b.time), open: b.open, high: b.high, low: b.low, close: b.close, volume: b.volume });
        }
    }
    let mut all: Vec<BTreeMap<String, Bar>> = by_time.into_values().filter(|m| m.len() == symbols.len()).collect();
    if all.is_empty() {
        return Err(format!("{provider} returned no past {size} bars that every symbol has"));
    }
    // Fewer than asked for is the caller's to report (a young listing, a short sandbox history).
    let keep = all.len().min(n);
    Ok(all.split_off(all.len() - keep))
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

impl Feed for DataFeed {
    fn next(&mut self) -> Poll {
        match self.bar_size {
            Some(size) => self.bars(size),
            None => self.quotes(),
        }
    }

    fn skip(&mut self, n: usize) {
        // History comes from the deployment's own log; live prices cannot be replayed. In bar
        // mode, skip the bar that was newest at restart so it is not applied twice.
        if n > 0 {
            self.resumed = true;
        }
    }

    fn resume_after(&mut self, time: i64) {
        if self.bar_size.is_some() {
            self.last = Some(time);
            self.resumed = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn gen(bars: usize) -> Generator {
        Generator { bars, seed: 5, ..Default::default() }
    }

    fn closes(p: Poll) -> Vec<f64> {
        match p {
            Poll::Bars(b) => b.values().map(|x| x.close).collect(),
            Poll::End => panic!("end"),
            Poll::Wait => panic!("wait"),
            Poll::Failed(e) => panic!("{e}"),
        }
    }

    #[test]
    fn replay_delivers_every_bar_then_ends_and_can_skip() {
        let spec = FeedSpec::Replay { symbol: "X".into(), data: ReplayData::Generate { generator: gen(5) }, tick_ms: 20 };
        let mut f = open(&spec, 86_400.0).unwrap();
        let all: Vec<f64> = (0..5).map(|_| closes(f.next())[0]).collect();
        assert!(matches!(f.next(), Poll::End));
        let mut g = open(&spec, 86_400.0).unwrap();
        g.skip(3);
        assert_eq!(closes(g.next())[0], all[3]);
        g.skip(100);
        assert!(matches!(g.next(), Poll::End));
    }

    #[test]
    fn simulated_stream_is_endless_deterministic_and_resumable() {
        let spec = FeedSpec::Simulated { symbol: "X".into(), generator: gen(10), tick_ms: 20 };
        let mut a = open(&spec, 86_400.0).unwrap();
        let first: Vec<f64> = (0..30).map(|_| closes(a.next())[0]).collect();
        let mut b = open(&spec, 86_400.0).unwrap();
        b.skip(25);
        assert_eq!(closes(b.next())[0], first[25], "skipping reproduces the same stream");
    }

    #[test]
    fn csv_replay() {
        let spec = FeedSpec::Replay { symbol: "X".into(), data: ReplayData::Csv { csv: "close\n10\n11\n".into() }, tick_ms: 20 };
        let mut f = open(&spec, 86_400.0).unwrap();
        assert_eq!(closes(f.next()), [10.0]);
        assert_eq!(closes(f.next()), [11.0]);
        assert!(matches!(f.next(), Poll::End));
        let bad = FeedSpec::Replay { symbol: "X".into(), data: ReplayData::Csv { csv: "abc".into() }, tick_ms: 20 };
        assert!(open(&bad, 86_400.0).is_err());
    }

    #[test]
    fn specs_round_trip_and_validate() {
        let json = r#"{"kind":"replay","symbol":"AAPL","data":{"source":"generate","generator":{"bars":50,"seed":2}},"tick_ms":50}"#;
        let spec: FeedSpec = serde_json::from_str(json).unwrap();
        assert_eq!(spec.symbols(), ["AAPL"]);
        assert_eq!(spec.tick(), Duration::from_millis(50));
        assert_eq!(serde_json::from_str::<FeedSpec>(&serde_json::to_string(&spec).unwrap()).unwrap(), spec);
        assert!(spec.describe().contains("replay"));
        let sim: FeedSpec = serde_json::from_str(r#"{"kind":"simulated"}"#).unwrap();
        assert_eq!((sim.symbols(), sim.tick()), (vec!["TEST".to_string()], Duration::from_secs(1)));

        for (bad, why) in [
            (r#"{"kind":"simulated","tick_ms":5}"#, "tick_ms"),
            (r#"{"kind":"simulated","symbol":"a b"}"#, "invalid symbol"),
            (r#"{"kind":"twelve_data","symbols":[]}"#, "symbols"),
            (r#"{"kind":"twelve_data","symbols":["A"],"interval_secs":1}"#, "interval_secs"),
            (r#"{"kind":"data","provider":"../x","symbols":["A"]}"#, "provider"),
            (r#"{"kind":"data","provider":"x","symbols":["A"],"interval_secs":2}"#, "interval_secs"),
        ] {
            let spec: FeedSpec = serde_json::from_str(bad).unwrap();
            assert!(spec.validate().unwrap_err().contains(why), "{bad}");
        }
        assert!(serde_json::from_str::<FeedSpec>(r#"{"kind":"nope"}"#).is_err());
    }

    const SECRET: &str = "SECRET-KEY-0123";

    /// A tiny HTTP server standing in for Twelve Data: `/price` and `/time_series`. Returns its
    /// address and the request lines it saw.
    fn fake_twelvedata() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let log = seen.clone();
        // Two finished one-minute bars from yesterday, newest first as Twelve Data sends them.
        let t = (now() - 86_400) / 60 * 60;
        let dt = |t: i64| market::iso_timestamp(t).replace('T', " ").trim_end_matches('Z').to_owned();
        let series = serde_json::json!({"meta": {"symbol": "AAPL"}, "status": "ok", "values": [
            {"datetime": dt(t), "open": "11", "high": "12", "low": "10", "close": "11.5", "volume": "300"},
            {"datetime": dt(t - 60), "open": "10", "high": "11", "low": "9", "close": "10.5", "volume": "200"},
        ]})
        .to_string();
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { continue };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).unwrap_or(0);
                let line = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or("").to_owned();
                let body = if !line.contains(&format!("apikey={SECRET}")) {
                    r#"{"code":401,"message":"apikey is incorrect","status":"error"}"#.to_owned()
                } else if line.contains("/time_series") {
                    series.clone()
                } else if line.contains("symbol=BAD") {
                    r#"{"code":400,"message":"symbol not found","status":"error"}"#.to_owned()
                } else if line.contains("symbol=AAPL") {
                    r#"{"price":"189.3200"}"#.to_owned()
                } else {
                    r#"{"price":101.5}"#.to_owned()
                };
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(resp.as_bytes());
                log.lock().unwrap().push(line);
            }
        });
        (base, seen)
    }

    /// A registry holding the example Twelve Data mapping (imported, as a user would), pointed at
    /// `base` with an `*_URL` variable, with the key in the environment and allowed.
    fn registry(_dir: &std::path::Path, base: &str, key: Option<&str>) -> Registry {
        let (base, key) = (base.to_owned(), key.map(str::to_owned));
        let env: ezt_data::keys::EnvFn = std::sync::Arc::new(move |n| match n {
            "TWELVEDATA_API_URL" => Some(base.clone()),
            "TWELVEDATA_API_KEY" => key.clone(),
            "EZT_DATA_KEYS" => Some("TWELVEDATA_API_KEY".into()),
            _ => None,
        });
        let config = ezt_data::MemoryConfig::new();
        let reg = Registry::new(config, ezt_data::Keys::new(env));
        reg.import_file(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/data-providers/twelvedata.json")).unwrap();
        reg
    }

    fn data(symbols: &[&str], bar_size: Option<&str>) -> FeedSpec {
        FeedSpec::Data { provider: "twelvedata".into(), symbols: symbols.iter().map(|s| s.to_string()).collect(), bar_size: bar_size.map(|b| b.parse().unwrap()), interval_secs: 60 }
    }

    #[test]
    fn data_feed_polls_quotes_and_reports_api_errors() {
        let (base, seen) = fake_twelvedata();
        let dir = tempfile::tempdir().unwrap();
        let reg = registry(dir.path(), &base, Some(SECRET));
        let mut f = open_with(&data(&["AAPL", "MSFT"], None), 60.0, None, Some(&reg)).unwrap();
        match f.next() {
            Poll::Bars(b) => {
                assert_eq!(b["AAPL"].close, 189.32);
                assert_eq!(b["MSFT"].close, 101.5);
                assert!(b["AAPL"].label.ends_with('Z') && b["AAPL"].label.contains('T'));
            }
            _ => panic!("expected bars"),
        }
        let mut bad = open_with(&data(&["BAD"], None), 60.0, None, Some(&reg)).unwrap();
        match bad.next() {
            Poll::Failed(e) => assert_eq!(e, "BAD: twelvedata: symbol not found"),
            _ => panic!("expected failure"),
        }
        assert!(seen.lock().unwrap()[0].starts_with("GET /price?"), "{:?}", seen.lock().unwrap());
    }

    #[test]
    fn data_feed_delivers_each_finished_bar_once() {
        let (base, _) = fake_twelvedata();
        let dir = tempfile::tempdir().unwrap();
        let reg = registry(dir.path(), &base, Some(SECRET));
        let spec = data(&["AAPL"], Some("1min"));
        assert_eq!(spec.default_bar_seconds(), 60.0);
        let mut f = open_with(&spec, 60.0, None, Some(&reg)).unwrap();
        match f.next() {
            Poll::Bars(b) => assert_eq!((b["AAPL"].open, b["AAPL"].close, b["AAPL"].volume), (11.0, 11.5, 300.0)),
            _ => panic!("expected the newest finished bar"),
        }
        assert!(matches!(f.next(), Poll::Wait), "the same bar is not delivered twice");
        // After a restart the newest bar was already applied.
        let mut g = open_with(&spec, 60.0, None, Some(&reg)).unwrap();
        g.skip(4);
        assert!(matches!(g.next(), Poll::Wait));
        // Resuming after a known bar delivers the next one, even if it finished in the meantime.
        let mut h = open_with(&spec, 60.0, None, Some(&reg)).unwrap();
        h.resume_after((now() - 86_400) / 60 * 60 - 60);
        assert!(matches!(h.next(), Poll::Bars(_)), "the newer bar comes");
        assert!(matches!(h.next(), Poll::Wait));
        // Sizes the provider can build from what it serves are fine; others are refused up front.
        assert!(open_with(&data(&["AAPL"], Some("3min")), 180.0, None, Some(&reg)).is_ok());
        let e = open_with(&data(&["AAPL"], Some("90s")), 90.0, None, Some(&reg)).err().unwrap();
        assert!(e.contains("cannot provide 90s"), "{e}");
    }

    #[test]
    fn data_feed_errors_do_not_contain_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let reg = registry(dir.path(), "http://127.0.0.1:1", Some(SECRET));
        let mut f = open_with(&data(&["AAPL"], None), 60.0, None, Some(&reg)).unwrap();
        match f.next() {
            Poll::Failed(e) => {
                assert!(e.starts_with("AAPL: "), "{e}");
                assert!(!e.contains(SECRET), "{e}");
            }
            _ => panic!("expected failure"),
        }
    }

    #[test]
    fn a_missing_key_or_provider_is_reported_when_deploying() {
        let dir = tempfile::tempdir().unwrap();
        let reg = registry(dir.path(), "http://127.0.0.1:1", None);
        assert!(open_with(&data(&["AAPL"], None), 60.0, None, Some(&reg)).err().unwrap().contains("TWELVEDATA_API_KEY"));
        let other = FeedSpec::Data { provider: "nope".into(), symbols: vec!["AAPL".into()], bar_size: None, interval_secs: 60 };
        assert!(open_with(&other, 60.0, None, Some(&reg)).err().unwrap().contains("no data provider called `nope`"));
        assert!(open(&data(&["AAPL"], None), 60.0).err().unwrap().contains("not available"));
        let empty = Registry::new(ezt_data::MemoryConfig::new(), ezt_data::Keys::new(std::sync::Arc::new(|_| None)));
        let old: FeedSpec = serde_json::from_str(r#"{"kind":"twelve_data","symbols":["AAPL"]}"#).unwrap();
        assert!(open_with(&old, 60.0, None, Some(&empty)).err().unwrap().contains("add one in Settings"), "nothing is built in");
    }

    #[test]
    fn deployments_saved_with_the_old_twelve_data_feed_still_open() {
        let (base, _) = fake_twelvedata();
        let dir = tempfile::tempdir().unwrap();
        let reg = registry(dir.path(), &base, Some(SECRET));
        let old: FeedSpec = serde_json::from_str(r#"{"kind":"twelve_data","symbols":["AAPL"],"interval_secs":30}"#).unwrap();
        assert_eq!((old.tick(), old.default_bar_seconds()), (Duration::from_secs(30), 30.0));
        let mut f = open_with(&old, 30.0, None, Some(&reg)).unwrap();
        assert!(matches!(f.next(), Poll::Bars(b) if b["AAPL"].close == 189.32));
        let new: FeedSpec = serde_json::from_str(r#"{"kind":"data","provider":"tradier","symbols":["AAPL"],"bar_size":"5min"}"#).unwrap();
        assert_eq!(new, FeedSpec::Data { provider: "tradier".into(), symbols: vec!["AAPL".into()], bar_size: Some("5min".parse().unwrap()), interval_secs: 60 });
        assert_eq!(serde_json::from_str::<FeedSpec>(&serde_json::to_string(&new).unwrap()).unwrap(), new);
        assert!(serde_json::from_str::<FeedSpec>(r#"{"kind":"data","provider":"x","symbols":["A"],"bar_size":"2 parsecs"}"#).is_err());
    }

    #[test]
    fn creating_and_dropping_a_feed_inside_an_async_runtime_does_not_panic() {
        // Restoring deployments at startup happens inside the web server's runtime.
        let dir = tempfile::tempdir().unwrap();
        let reg = registry(dir.path(), "http://127.0.0.1:1", Some(SECRET));
        actix_web::rt::System::new().block_on(async {
            let feed = open_with(&data(&["AAPL"], None), 60.0, None, Some(&reg)).unwrap();
            drop(feed);
        });
    }
}
