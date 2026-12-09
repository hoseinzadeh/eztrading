//! The data server's provider: any market-data API described by a mapping
//! (see the `ezt_data` crate and `docs/data-providers.md`).

use chrono::Utc;
use com::{
    data::{
        market::Market,
        provider::{LiveFeed, Provider},
        search::{Filter, Interval},
        series::Series,
        Ticker, TimeSeries, TimeSeriesMetaData,
    },
    failed,
    net::*,
    status::{ErrorCode, Status},
};
use crossbeam_channel::Sender;
use ezt_data::{Bar, Source};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::atomic::AtomicI32;
use std::{
    collections::HashMap,
    fmt::Debug,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

fn ticker(b: &Bar) -> Ticker {
    Ticker {
        datetime: b.time,
        open: b.open as f32,
        high: b.high as f32,
        low: b.low as f32,
        close: b.close as f32,
        volume: b.volume as i64,
        time_flags: chrono::DateTime::from_timestamp(b.time, 0).map(|d| Ticker::flags(d.naive_utc())).unwrap_or(0),
    }
}

fn status(e: ezt_data::Error) -> Status {
    let code = match e.kind {
        ezt_data::ErrorKind::Network => ErrorCode::Network,
        _ => ErrorCode::Data,
    };
    failed!(e.message, code)
}

/// Waits up to `d`, returning early (false) when `working` turns false.
fn pause(d: Duration, working: &AtomicBool) -> bool {
    let until = Instant::now() + d;
    while Instant::now() < until {
        if !working.load(Relaxed) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200).min(until.saturating_duration_since(Instant::now())));
    }
    working.load(Relaxed)
}

pub struct Generic {
    workspace: String,
    source: Arc<Source>,
    sizes: Vec<Interval>,
    history: usize,
    poll_secs: Option<u64>,
    reconnect: Duration,
    symbols: Arc<Mutex<Vec<String>>>,
    thread_handles: Arc<Mutex<Vec<JoinHandle<Status>>>>,
    streams: Arc<HashMap<String, Mutex<Series>>>,
    working: Arc<AtomicBool>,
    markets: Arc<HashMap<String, Market<Self>>>,
    ws_price_channels: Arc<Mutex<HashMap<String, Vec<Sender<WSPrice>>>>>,
    listeners: Arc<Mutex<HashMap<Symbol, Vec<Sender<Packet>>>>>,
}

impl Generic {
    /// * `sizes`: bar sizes kept per symbol (each must be one the provider can serve)
    /// * `history`: bars kept per symbol and size
    /// * `poll_secs`: how often prices are polled when the provider has no stream
    /// * `reconnect`: how long to wait before reconnecting after the live feed fails
    pub fn new(workspace: String, source: Arc<Source>, sizes: Vec<Interval>, history: usize, poll_secs: Option<u64>, reconnect: Duration) -> Self {
        Self {
            workspace,
            source,
            sizes,
            history,
            poll_secs,
            reconnect,
            symbols: Default::default(),
            thread_handles: Default::default(),
            streams: Default::default(),
            working: Arc::new(AtomicBool::new(true)),
            markets: Default::default(),
            ws_price_channels: Default::default(),
            listeners: Default::default(),
        }
    }

    fn history_of(&self, sym: &str, size: &Interval, start: Option<i64>, end: Option<i64>) -> Result<TimeSeries, Status> {
        let now = Utc::now().timestamp();
        let oldest = now - self.history as i64 * size.secs();
        let start = start.unwrap_or(oldest).max(oldest);
        let end = end.unwrap_or(now).min(now + size.secs());
        println!("Fetching {size} bars of {sym} from {} ({})", self.source.name(), chrono::DateTime::from_timestamp(start, 0).map(|t| t.to_string()).unwrap_or_default());
        let h = self.source.history(sym, size, start, end).map_err(status)?;
        let get = |k: &str| h.meta.get(k).cloned();
        Ok(TimeSeries {
            meta: TimeSeriesMetaData {
                symbol: sym.to_owned(),
                interval: size.to_string(),
                currency: get("currency"),
                exchange_timezone: get("exchange_timezone"),
                currency_base: get("currency_base"),
                currency_quote: get("currency_quote"),
                exchange: get("exchange").unwrap_or_default(),
                mic_code: get("mic_code"),
                r#type: get("type"),
            },
            values: h.bars.iter().map(ticker).collect(),
        })
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct WSPrice {
    price: f32,
}

impl From<Ticker> for WSPrice {
    fn from(value: Ticker) -> Self {
        Self { price: value.close }
    }
}

/// Streams prices over the provider's WebSocket.
fn stream(source: &Source, symbols: Vec<String>, tx: Sender<(String, Ticker)>, working: Arc<AtomicBool>) -> Result<(), Status> {
    let stop = AtomicBool::new(false);
    let mut totals: HashMap<String, (i64, f64)> = HashMap::new();
    let mut lost = None;
    println!("Streaming {} from {}", symbols.join(","), source.name());
    let res = source.stream(&symbols, &stop, &mut |t| {
        if !working.load(Relaxed) {
            stop.store(true, Relaxed);
        }
        // Downstream expects the day's running volume.
        let volume = match t.volume {
            Some(v) if t.cumulative => v,
            Some(v) => {
                let day = t.time.div_euclid(86_400);
                let e = totals.entry(t.symbol.clone()).or_insert((day, 0.0));
                if e.0 != day {
                    *e = (day, 0.0);
                }
                e.1 += v;
                e.1
            }
            None => 0.0,
        };
        let tk = Ticker { datetime: t.time, open: 0.0, high: 0.0, low: 0.0, close: t.price as f32, volume: volume as i64, time_flags: 0 };
        if tx.send((t.symbol, tk)).is_err() {
            lost = Some(failed!("Price channel closed", ErrorCode::Network));
            stop.store(true, Relaxed);
        }
    });
    if let Some(e) = lost {
        return Err(e);
    }
    res.map_err(status)
}

/// Polls the provider's quote endpoint (for APIs without a stream).
fn poll(source: &Source, every: Duration, symbols: Vec<String>, tx: Sender<(String, Ticker)>, working: Arc<AtomicBool>) -> Result<(), Status> {
    println!("Polling {} from {} every {}s", symbols.join(","), source.name(), every.as_secs());
    let mut failures = 0;
    while working.load(Relaxed) {
        let mut ok = false;
        for sym in &symbols {
            match source.quote(sym) {
                Ok(q) => {
                    ok = true;
                    let Some(price) = q.price() else { continue };
                    let tk = Ticker {
                        datetime: q.time.unwrap_or_else(|| Utc::now().timestamp()),
                        open: 0.0,
                        high: 0.0,
                        low: 0.0,
                        close: price as f32,
                        volume: q.volume.unwrap_or(0.0) as i64,
                        time_flags: 0,
                    };
                    if tx.send((sym.clone(), tk)).is_err() {
                        return Err(failed!("Price channel closed", ErrorCode::Network));
                    }
                }
                Err(e) => eprintln!("{sym}: {}", e.message),
            }
        }
        failures = if ok { 0 } else { failures + 1 };
        if failures >= 5 {
            return Err(failed!(format!("{}: no quotes after 5 tries", source.name()), ErrorCode::Network));
        }
        if !pause(every, &working) {
            break;
        }
    }
    Ok(())
}

impl Provider for Generic {
    type WSData = WSPrice;

    fn reconnect_delay(&self) -> Duration {
        self.reconnect
    }

    #[inline]
    fn workspace(&self) -> &str {
        &self.workspace
    }

    fn set_workspace<S: ToString>(&mut self, path: S) {
        self.workspace = path.to_string()
    }

    #[inline]
    fn symbols(&self) -> &Arc<Mutex<Vec<String>>> {
        &self.symbols
    }

    #[inline]
    fn streams(&self) -> &Arc<HashMap<String, Mutex<Series>>> {
        &self.streams
    }

    fn set_streams(&mut self, streams: Arc<HashMap<String, Mutex<Series>>>) {
        self.streams = streams;
    }

    fn threads(&self) -> &Arc<Mutex<Vec<JoinHandle<Status>>>> {
        &self.thread_handles
    }

    fn retrieve_history(&mut self, filter: Filter) -> Result<HashMap<String, TimeSeries>, Status> {
        let size = filter.interval.or_else(|| self.sizes.first().copied()).ok_or_else(|| failed!("No bar size given"))?;
        let mut res = HashMap::new();
        for sym in &filter.symbols {
            res.insert(sym.clone(), self.history_of(sym, &size, filter.start, filter.end)?);
        }
        Ok(res)
    }

    fn earliest_timestamps(&mut self, filter: Filter) -> Result<HashMap<String, Result<i64, String>>, Status> {
        let size = filter.interval.or_else(|| self.sizes.first().copied()).ok_or_else(|| failed!("No bar size given"))?;
        Ok(filter
            .symbols
            .iter()
            .map(|sym| {
                let r = match self.source.earliest(sym, &size) {
                    Ok(Some(t)) => Ok(t),
                    Ok(None) => Err(format!("{} does not say how far back its history goes", self.source.name())),
                    Err(e) => Err(e.message),
                };
                (sym.clone(), r)
            })
            .collect())
    }

    #[inline]
    fn is_working(&self) -> &Arc<AtomicBool> {
        &self.working
    }

    fn stop(&self) {
        self.working.store(false, Relaxed)
    }

    fn init(&mut self) -> Result<(), Status> {
        for s in &self.sizes {
            if self.source.spec().plan(s).is_none() {
                return Err(failed!(format!("{} cannot provide {s} bars", self.source.name()), ErrorCode::Data));
            }
        }
        let now = Utc::now().timestamp();
        let mut markets = HashMap::new();
        match self.source.markets(now) {
            Ok(list) => {
                for info in list {
                    let mut m: Market<Self> = Market::new(info.name.clone(), info.code.unwrap_or_default(), info.country.unwrap_or_default());
                    m.set_open(info.open);
                    m.opening_time = info.opens_at;
                    m.closing_time = info.closes_at;
                    markets.insert(info.name, m);
                }
            }
            // Without market hours every market is treated as always open.
            Err(e) => eprintln!("Market hours unavailable: {e}"),
        }
        self.markets = Arc::new(markets);
        Ok(())
    }

    fn bar_sizes(&self) -> Vec<Interval> {
        self.sizes.clone()
    }

    fn history_size(&self) -> usize {
        self.history
    }

    fn live_feed(&self) -> LiveFeed {
        let source = self.source.clone();
        let every = Duration::from_secs(self.poll_secs.or(source.spec().quote.as_ref().and_then(|q| q.poll_secs)).unwrap_or(60).max(1));
        Box::new(move |symbols, tx, working| {
            if source.streams() {
                stream(&source, symbols, tx, working)
            } else if source.spec().quote.is_some() {
                poll(&source, every, symbols, tx, working)
            } else {
                Err(failed!(format!("{} has neither a stream nor a quote endpoint", source.name()), ErrorCode::Data))
            }
        })
    }

    fn markets(&self) -> &Arc<HashMap<String, Market<Self>>> {
        &self.markets
    }

    fn start_websocket_service(&self, cert: &str, key: &str, addr: impl Into<SocketAddr>) -> Result<(), Status> {
        let mut ws = self.realtime_stream();
        ws.run(cert, key, addr, ws.recv.f.clone(), ws.init.f.clone(), ws.closed.f.clone(), ws.id.clone())?;
        Ok(())
    }

    fn websocket_channels(&self) -> &Arc<Mutex<HashMap<Symbol, Vec<Sender<Self::WSData>>>>> {
        &self.ws_price_channels
    }

    fn listeners(&self) -> &Arc<Mutex<HashMap<Symbol, Vec<Sender<Packet>>>>> {
        &self.listeners
    }

    fn send_to_listener(sym: &String, t: Ticker) -> Packet {
        Packet::from(JobSrvReq::Update(sym.clone(), t)).async_process()
    }
}

#[derive(Clone)]
struct Helper<F> {
    f: Arc<F>,
}

#[derive(Clone)]
pub struct PriceWebSocket<RecvFn, InitFn, ClosedFn> {
    ws_is_open: Arc<AtomicBool>,
    recv: Helper<RecvFn>,
    init: Helper<InitFn>,
    closed: Helper<ClosedFn>,
    id: Arc<AtomicI32>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct WSParams {
    token: Option<String>, //TODO: no empty
    user: Option<String>,  //TODO: no empty
    pub(crate) symbols: Option<String>,
}

impl Generic {
    pub fn realtime_stream(
        &self,
    ) -> PriceWebSocket<
        impl Fn(WSPrice) -> String,
        impl Fn(&WSParams, Sender<WSPrice>) -> Result<(), Status>,
        impl Fn(i32),
    > {
        println!("{}: websocket", chrono::Local::now());
        let channels = self.websocket_channels().clone();
        let ws_is_open = Arc::new(AtomicBool::new(false));
        PriceWebSocket {
            ws_is_open: ws_is_open.clone(),
            id: Arc::new(AtomicI32::new(0)),
            recv: Helper {
                f: Arc::new(|p| serde_json::to_string(&p).unwrap()),
            },
            init: Helper {
                f: Arc::new(move |params: &WSParams, tx: Sender<WSPrice>| {
                    if let Some(symbols) = &params.symbols {
                        let syms: Vec<&str> = symbols.split(",").collect();
                        {
                            let mut channels = channels.lock().unwrap();
                            for sym in syms {
                                channels
                                    .entry(sym.to_owned())
                                    .or_insert(vec![])
                                    .push(tx.clone());
                            }
                        }

                        Ok(())
                    } else {
                        Err(failed!("No symbol is defined"))
                    }
                }),
            },
            closed: Helper {
                f: Arc::new(move |id| {
                    println!(">>>> Connection {id} is closed");
                }),
            },
        }
    }
}

impl<RecvFn, InitFn, ClosedFn> WebSocketServer<RecvFn, InitFn, ClosedFn>
    for PriceWebSocket<RecvFn, InitFn, ClosedFn>
{
    type Packet = WSPrice;
    type Params = WSParams;

    fn is_open(&self) -> &Arc<AtomicBool> {
        &self.ws_is_open
    }
}
