//! Running a deployment on a stream: the strategy steps on each price as it arrives instead of
//! on a timer. A reader thread holds the connection (and reconnects); the deployment's thread
//! waits on it and on the next timed process, so neither a polling interval nor a bar length
//! sits between a price and the strategy.
//!
//! Each step is logged with its time (`Entry::Tick`), so a restart replays exactly the steps
//! that ran, and a backtest of the same steps gives the same result.

use super::*;
use crate::feed::{Push, Pushed};
use crate::market::iso_timestamp_ms;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Instant;

/// How often the waiting thread looks at its status (pause, stop, shutdown) when nothing arrives.
/// Prices and due timers wake it immediately; this only bounds how long a stop takes.
const STATUS_CHECK: Duration = Duration::from_millis(20);
/// Latency samples kept for the percentiles.
const LATENCY_SAMPLES: usize = 4096;

enum Msg {
    Price(Pushed, Instant),
    Dropped(String),
}

/// Time from a price arriving to the strategy waking on it (`wake`), and to the end of that
/// step (`done`), over the last few thousand steps.
#[derive(Default)]
pub(super) struct Latency {
    steps: u64,
    recent: VecDeque<(u32, u32)>,
    max_wake_us: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct LatencyView {
    /// Steps measured since the deployment (re)started.
    pub steps: u64,
    pub last_wake_ms: f64,
    pub p50_wake_ms: f64,
    pub p99_wake_ms: f64,
    pub max_wake_ms: f64,
    pub p50_done_ms: f64,
    pub p99_done_ms: f64,
}

impl Latency {
    fn record(&mut self, wake: Duration, done: Duration) {
        let us = |d: Duration| d.as_micros().min(u32::MAX as u128) as u32;
        let (w, d) = (us(wake), us(done));
        self.steps += 1;
        self.max_wake_us = self.max_wake_us.max(w);
        if self.recent.len() == LATENCY_SAMPLES {
            self.recent.pop_front();
        }
        self.recent.push_back((w, d));
    }

    pub(super) fn view(&self) -> Option<LatencyView> {
        let last = self.recent.back()?;
        let pct = |mut v: Vec<u32>, p: f64| {
            v.sort_unstable();
            let i = ((v.len() - 1) as f64 * p).round() as usize;
            v[i] as f64 / 1000.0
        };
        let wake: Vec<u32> = self.recent.iter().map(|x| x.0).collect();
        let done: Vec<u32> = self.recent.iter().map(|x| x.1).collect();
        Some(LatencyView {
            steps: self.steps,
            last_wake_ms: last.0 as f64 / 1000.0,
            p50_wake_ms: pct(wake.clone(), 0.5),
            p99_wake_ms: pct(wake, 0.99),
            max_wake_ms: self.max_wake_us as f64 / 1000.0,
            p50_done_ms: pct(done.clone(), 0.5),
            p99_done_ms: pct(done, 0.99),
        })
    }
}

fn wall_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Sleeps `total`, waking early when `stop` is set.
fn pause(total: Duration, stop: &AtomicBool) {
    let start = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let left = total.saturating_sub(start.elapsed());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(STATUS_CHECK));
    }
}

impl Deployment {
    pub(super) fn run_pushed(self: Arc<Self>, mut feed: Box<dyn Push>) {
        let (symbols, min_step, reconnect) = {
            let g = self.lock();
            let (min_step, reconnect) = match &g.stored.feed {
                FeedSpec::Stream { min_step_ms, reconnect_ms, .. } => (*min_step_ms, *reconnect_ms),
                other => (0, other.tick().as_millis() as u64),
            };
            (g.stored.feed.symbols(), Duration::from_millis(min_step), Duration::from_millis(reconnect))
        };

        // The reader: connects, forwards every price with the moment it arrived, reconnects.
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<Msg>();
        {
            let stop = stop.clone();
            let spawned = std::thread::Builder::new().name(format!("stream-{}", self.id)).spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let r = feed.run(&stop, &mut |p| {
                        let _ = tx.send(Msg::Price(p, Instant::now()));
                    });
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let why = r.err().unwrap_or_else(|| "the provider ended the stream".into());
                    if tx.send(Msg::Dropped(why)).is_err() {
                        break;
                    }
                    pause(reconnect, &stop);
                }
            });
            if let Err(e) = spawned {
                self.feed_failed(format!("cannot start the stream: {e}"));
                return;
            }
        }

        // The newest price of each symbol (from the history after a restart).
        let mut last: BTreeMap<String, f64> = {
            let g = self.lock();
            symbols.iter().filter_map(|s| g.engine.bars(s).last().map(|b| (s.clone(), b.close))).collect()
        };
        // When the oldest price not yet applied arrived.
        let mut pending: Option<Instant> = None;
        let mut last_step: Option<Instant> = None;

        loop {
            if self.shutdown.load(Ordering::Relaxed) || self.status().is_final() {
                break;
            }
            // Timers only count while the deployment runs and every symbol has a price.
            let active = self.status() == Status::Running && last.len() == symbols.len();
            let due = if active { self.lock().engine.next_due_ms() } else { None };
            let mut wait = STATUS_CHECK;
            if pending.is_some() {
                let ready_in = last_step.map_or(Duration::ZERO, |t| min_step.saturating_sub(t.elapsed()));
                wait = wait.min(ready_in);
            }
            if let Some(d) = due {
                wait = wait.min(Duration::from_millis((d - wall_ms()).max(0) as u64));
            }

            let mut take = |m: Msg, pending: &mut Option<Instant>| match m {
                Msg::Price(p, at) => {
                    last.insert(p.symbol, p.price);
                    pending.get_or_insert(at);
                }
                Msg::Dropped(why) => self.feed_failed(format!("the stream dropped ({why}); reconnecting")),
            };
            match rx.recv_timeout(wait) {
                Ok(m) => {
                    take(m, &mut pending);
                    // Everything that queued up while the last step ran goes into the next one.
                    while let Ok(m) = rx.try_recv() {
                        take(m, &mut pending);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }

            if self.status() != Status::Running || last.len() < symbols.len() {
                // paused, or not every symbol has a price yet: keep the prices, run nothing
                pending = None;
                continue;
            }
            let now = wall_ms();
            let paced = last_step.is_none_or(|t| t.elapsed() >= min_step);
            let step = if pending.is_some() && paced {
                Some(true)
            } else if self.lock().engine.next_due_ms().is_some_and(|d| now >= d) {
                Some(false)
            } else {
                None
            };
            if let Some(fresh) = step {
                let arrived = if fresh { pending.take() } else { None };
                let label = iso_timestamp_ms(now);
                let bars: BTreeMap<String, Bar> = last
                    .iter()
                    .map(|(s, &p)| (s.clone(), Bar { label: label.clone(), open: p, high: p, low: p, close: p, volume: 0.0 }))
                    .collect();
                if fresh {
                    last_step = Some(Instant::now());
                }
                if !self.apply_tick(bars, now, fresh, arrived) {
                    break;
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
    }

    /// Applies one wall-clock step. Returns false when the deployment is finished.
    fn apply_tick(&self, bars: BTreeMap<String, Bar>, at_ms: i64, fresh: bool, arrived: Option<Instant>) -> bool {
        let mut g = self.lock();
        if g.stored.status.is_final() {
            return false;
        }
        let max_bars = read_limits(&g.limits).max_bars;
        if g.engine.bar_count() >= max_bars {
            g.set_status(Status::Finished, "the step limit was reached");
            g.event("finished", format!("stopped after {max_bars} steps (the per-deployment limit)"), None);
            return false;
        }
        if let Err(e) = g.append(&Entry::Tick { bars: bars.clone(), at_ms, fresh }) {
            g.set_status(Status::Error, &e);
            g.event("error", e, None);
            return false;
        }
        let woke = arrived.map(|a| a.elapsed());
        match g.engine.step_at(&bars, at_ms, fresh) {
            Ok(report) => {
                if let (Some(wake), Some(a)) = (woke, arrived) {
                    g.latency.record(wake, a.elapsed());
                }
                g.after_step(&report);
                !g.stored.status.is_final()
            }
            Err(e) => {
                let msg = e.to_string();
                g.set_status(Status::Error, &msg);
                g.event("error", format!("the strategy failed: {msg}"), None);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use tungstenite::{Message, WebSocket};

    /// Buys one share each time it wakes on a price.
    const ON_EACH_PRICE: &str = "machine M { param sym: Symbol; param account: Account = SandBox; init { launch (p, A); }
        process p { listen Tickers[sym]; state A: goto A { account.buy(sym, 1); } } }";
    /// Buys one share every 50 ms of real time, prices or not.
    const EVERY_50_MS: &str = "machine M { param sym: Symbol; param account: Account = SandBox; init { launch (p, A); }
        process p every 50 ms { state A: goto A { account.buy(sym, 1); } } }";

    /// A local stand-in for a provider's price stream . Each
    /// connection reads the subscription, then runs `script` with a function that sends a price.
    /// The script returns whether to keep the connection open.
    fn stand_in(script: impl Fn(usize, &mut dyn FnMut(f64)) -> bool + Send + Sync + 'static) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let conns = Arc::new(AtomicUsize::new(0));
        let script = Arc::new(script);
        let counted = conns.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let n = counted.fetch_add(1, Ordering::SeqCst);
                let script = script.clone();
                std::thread::spawn(move || {
                    let _ = stream.set_nodelay(true);
                    let Ok(mut ws) = tungstenite::accept(stream) else { return };
                    let _ = ws.read_message(); // the subscription
                    let mut send = |price: f64| {
                        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
                        let msg = format!(r#"{{"event":"price","symbol":"ACME","price":{price},"timestamp":{ts}}}"#);
                        let _ = ws.write_message(Message::Text(msg));
                    };
                    if script(n, &mut send) {
                        hold(&mut ws);
                    }
                });
            }
        });
        (port, conns)
    }

    /// Keeps a connection open until the client goes away.
    fn hold(ws: &mut WebSocket<TcpStream>) {
        while ws.read_message().is_ok() {}
    }

    /// Provider mappings made by the test itself, so nothing depends on a shipped config:
    /// `stand-in` streams from the local server, `polled-only` has no stream.
    fn manager(dir: &Path, port: u16) -> Arc<Manager> {
        let env: ezt_data::keys::EnvFn = Arc::new(|_| None);
        let reg = ezt_data::Registry::new(ezt_data::MemoryConfig::new(), ezt_data::Keys::new(env));
        reg.save(&serde_json::json!({
            "name": "stand-in",
            "base_url": "http://127.0.0.1:1",
            "stream": {
                "url": format!("ws://127.0.0.1:{port}"),
                "subscribe": {"action": "subscribe", "symbols": "{symbols}"},
                "when": "event=price",
                "map": {"symbol": "symbol", "price": "price", "time": "timestamp"}
            }
        }))
        .unwrap();
        reg.save(&serde_json::json!({
            "name": "polled-only",
            "base_url": "http://127.0.0.1:1",
            "quote": {"path": "/quote", "query": {"symbol": "{symbol}"}, "map": {"last": "price"}}
        }))
        .unwrap();
        Manager::open_full(dir, Arc::new(crate::brokers::tests::reopen(dir, false, Arc::new(|_: &str| None))), Arc::new(ezt_inference::Registry::from_process_env(dir)), LiveLimits::default(), Arc::new(reg)).unwrap()
    }

    fn stream(min_step_ms: u64) -> FeedSpec {
        FeedSpec::Stream { provider: "stand-in".into(), symbols: vec!["ACME".into()], min_step_ms, reconnect_ms: 50 }
    }

    fn request(source: &str, feed: FeedSpec) -> DeployRequest {
        DeployRequest {
            name: "stream".into(),
            source: source.into(),
            strategy_file: None,
            machine: None,
            params: BTreeMap::new(),
            feed,
            bar_seconds: None,
            initial_cash: 1_000_000.0,
            fee_bps: None,
            slippage_bps: None,
            max_position_value: None,
            options: Default::default(),
            max_drawdown_pct: None,
            start: true,
            execution: Execution::Simulated,
            paper: false,
            warmup_bars: None,
            calendar: None,
        }
    }

    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let start = Instant::now();
        while !cond() {
            assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn steps(d: &Deployment) -> usize {
        d.summary().bars
    }

    /// A limit from the environment (to loosen on slow machines), in ms.
    fn limit_ms(name: &str, default: f64) -> f64 {
        std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
    }

    /// A stand-in whose prices the test sends itself, one by one, on its first connection. This
    /// lets a test wait for the strategy instead of guessing how fast the machine is.
    fn driven() -> (u16, mpsc::Sender<f64>) {
        let (prices, queue) = mpsc::channel::<f64>();
        let queue = Mutex::new(queue);
        let (port, _) = stand_in(move |conn, send| {
            if conn == 0 {
                queue.lock().unwrap().iter().for_each(send);
            }
            true
        });
        (port, prices)
    }

    #[test]
    fn each_price_wakes_the_strategy_within_milliseconds() {
        const N: usize = 300;
        let (port, prices) = driven();
        let dir = tempfile::tempdir().unwrap();
        let m = manager(dir.path(), port);
        let s = m.deploy(request(ON_EACH_PRICE, stream(0))).unwrap();
        let dep = m.get(&s.id).unwrap();
        // Prices that queue up during a step share the next one, so each price goes out only once
        // the one before it has had its step.
        for i in 0..N {
            let price = 100.0 + (i % 10) as f64;
            prices.send(price).unwrap();
            wait_until("the step of this price", || steps(&dep) > i);
            let now = dep.summary();
            assert_eq!((now.bars, now.last_price), (i + 1, Some(price)), "one step for each price, at that price");
        }
        let d = dep.detail(&Cursor::default());
        let lat = d.feed_health.latency.clone().expect("latency is measured");
        println!(
            "stream: {} prices sent, {} steps; arrival to wake p50 {:.3} ms, p99 {:.3} ms, max {:.3} ms; to step end p50 {:.3} ms, p99 {:.3} ms",
            N, d.summary.bars, lat.p50_wake_ms, lat.p99_wake_ms, lat.max_wake_ms, lat.p50_done_ms, lat.p99_done_ms
        );
        assert_eq!(d.trade_count, N, "the listening process woke on every price");
        assert!(lat.p99_wake_ms < limit_ms("EZT_MAX_WAKE_MS", 25.0), "p99 {} ms", lat.p99_wake_ms);
        assert!(d.summary.last_label.as_deref().is_some_and(|l| l.contains('.')), "steps are labelled to the millisecond");
        m.shutdown();
    }

    #[test]
    fn prices_faster_than_the_strategy_share_steps_and_the_newest_is_never_lost() {
        const N: usize = 300;
        let (port, prices) = driven();
        let dir = tempfile::tempdir().unwrap();
        let m = manager(dir.path(), port);
        let s = m.deploy(request(ON_EACH_PRICE, stream(0))).unwrap();
        let dep = m.get(&s.id).unwrap();
        for i in 1..=N {
            prices.send(i as f64).unwrap();
        }
        wait_until("the newest price", || dep.summary().last_price == Some(N as f64));
        let d = dep.detail(&Cursor { bars_from: Some(0), ..Default::default() });
        assert!(d.summary.bars <= N, "never more steps than prices");
        assert!(d.series.close.windows(2).all(|w| w[0] < w[1]), "each step has newer prices than the one before");
        assert_eq!(d.trade_count, d.summary.bars, "the listening process woke on every step");
        m.shutdown();
    }

    #[test]
    fn timed_processes_wake_between_prices_on_the_wall_clock() {
        let (port, _) = stand_in(|_, send| {
            std::thread::sleep(Duration::from_millis(50));
            send(100.0); // one price, then silence
            true
        });
        let dir = tempfile::tempdir().unwrap();
        let m = manager(dir.path(), port);
        let s = m.deploy(request(EVERY_50_MS, stream(0))).unwrap();
        let dep = m.get(&s.id).unwrap();
        wait_until("the first price", || steps(&dep) >= 1);
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(500));
        let woke = dep.detail(&Cursor::default()).trade_count;
        let expected = 1 + (t0.elapsed().as_millis() / 50) as usize;
        println!("every 50 ms: woke {woke} times in {} ms (expected about {expected})", t0.elapsed().as_millis());
        assert!(woke + 2 >= expected && woke <= expected + 1, "woke {woke} times, expected about {expected}");
        m.shutdown();
    }

    #[test]
    fn min_step_merges_prices_that_arrive_in_between() {
        let (port, prices) = driven();
        let dir = tempfile::tempdir().unwrap();
        let m = manager(dir.path(), port);
        let began = Instant::now();
        let s = m.deploy(request(ON_EACH_PRICE, stream(100))).unwrap();
        let dep = m.get(&s.id).unwrap();
        prices.send(100.0).unwrap();
        wait_until("the first price", || steps(&dep) == 1);
        for i in 1..100 {
            prices.send(100.0 + i as f64).unwrap();
            std::thread::sleep(Duration::from_millis(3));
        }
        wait_until("the last price", || dep.summary().last_price == Some(199.0));
        let n = steps(&dep);
        // Steps are at least 100 ms apart, however long the prices took on this machine.
        let most = 1 + (began.elapsed().as_millis() / 100) as usize;
        assert!((2..=most).contains(&n), "at most one step per 100 ms ({most}), got {n}");
        m.shutdown();
    }

    #[test]
    fn a_restart_replays_the_stream_steps_exactly() {
        let (port, _) = stand_in(|conn, send| {
            std::thread::sleep(Duration::from_millis(50));
            if conn == 0 {
                for i in 0..40 {
                    send(100.0 + (i % 7) as f64);
                    std::thread::sleep(Duration::from_millis(3));
                }
            }
            true
        });
        let dir = tempfile::tempdir().unwrap();
        let m1 = manager(dir.path(), port);
        let s = m1.deploy(request(EVERY_50_MS, stream(0))).unwrap();
        let dep = m1.get(&s.id).unwrap();
        wait_until("a few timed steps after the prices", || steps(&dep) >= 45);
        m1.shutdown();
        let before = dep.detail(&Cursor { bars_from: Some(0), ..Default::default() });
        let n = before.summary.bars;

        let m2 = manager(dir.path(), port);
        let again = m2.get(&s.id).unwrap();
        let after = again.detail(&Cursor { bars_from: Some(0), ..Default::default() });
        assert!(after.summary.bars >= n);
        assert_eq!(after.series.labels[..n], before.series.labels[..n], "the same steps at the same times");
        assert_eq!(after.series.equity[..n], before.series.equity[..n]);
        assert_eq!(after.trades[..before.trade_count], before.trades[..]);
        m2.shutdown();
    }

    #[test]
    fn a_dropped_stream_is_reported_and_reconnected() {
        let (port, conns) = stand_in(|conn, send| {
            std::thread::sleep(Duration::from_millis(50));
            send(100.0 + conn as f64);
            conn > 0 // drop the first connection
        });
        let dir = tempfile::tempdir().unwrap();
        let m = manager(dir.path(), port);
        let s = m.deploy(request(ON_EACH_PRICE, stream(0))).unwrap();
        let dep = m.get(&s.id).unwrap();
        wait_until("a price from the second connection", || dep.detail(&Cursor::default()).summary.last_price == Some(101.0));
        assert!(conns.load(Ordering::SeqCst) >= 2);
        let d = dep.detail(&Cursor { after_seq: Some(0), ..Default::default() });
        assert!(d.events.iter().any(|e| e.kind == "feed" && e.message.contains("reconnecting")), "the drop is in the activity feed");
        assert_eq!(d.feed_health.consecutive_failures, 0, "a step after the reconnect clears the failures");
        m.shutdown();
    }

    #[test]
    fn providers_without_a_stream_and_bad_settings_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let m = manager(dir.path(), 1);
        let no_stream = FeedSpec::Stream { provider: "polled-only".into(), symbols: vec!["ACME".into()], min_step_ms: 0, reconnect_ms: 1000 };
        let e = m.deploy(request(ON_EACH_PRICE, no_stream)).unwrap_err().to_string();
        assert!(e.contains("no stream"), "{e}");
        let bad = FeedSpec::Stream { provider: "stand-in".into(), symbols: vec!["ACME".into()], min_step_ms: 0, reconnect_ms: 1 };
        let e = m.deploy(request(ON_EACH_PRICE, bad)).unwrap_err().to_string();
        assert!(e.contains("reconnect_ms"), "{e}");
        m.shutdown();
    }

    #[test]
    fn stream_feeds_round_trip_with_defaults() {
        let spec: FeedSpec = serde_json::from_value(serde_json::json!({"kind": "stream", "provider": "stand-in", "symbols": ["ACME"]})).unwrap();
        assert_eq!(spec, FeedSpec::Stream { provider: "stand-in".into(), symbols: vec!["ACME".into()], min_step_ms: 0, reconnect_ms: 1000 });
        assert!(spec.is_pushed() && spec.is_real());
        assert_eq!(spec.describe(), "ACME: each price from stand-in as it arrives");
    }
}
