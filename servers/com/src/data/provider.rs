use super::market::Market;
use super::TimeSeries;
use super::{search::{Filter, Interval}, series::Series, Ticker};
use crate::net::{Packet, Symbol};
use crate::status::{ErrorCode, Status};
use crate::{convert, failed};
use crossbeam_channel::{RecvTimeoutError, Sender};
use std::net::SocketAddr;
use std::sync::atomic::Ordering::Relaxed;
use std::{
    collections::HashMap,
    fmt::Display,
    path::Path,
    sync::{atomic::AtomicBool, Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

/// Default number of bars kept per symbol and bar size.
pub const HISTORY_SIZE: usize = 20000;

/// Delivers live prices for the given symbols on the channel until the flag turns false
/// (returns `Ok`) or the connection fails (returns `Err`; the caller reconnects).
pub type LiveFeed = Box<dyn Fn(Vec<String>, crossbeam_channel::Sender<(String, Ticker)>, Arc<AtomicBool>) -> Result<(), Status> + Send>;

/// Data Provider Trait
///
/// The struct implementing this trait is the code object that performs the following tasks:
///   1. Connects to a market-data provider (see the `ezt_data` crate for the generic one)
///   2. Creates a [`Series`] object by fetching the history of the given symbols
///   3. Manage the cache
pub trait Provider {
    type WSData: Send + Sync + From<Ticker> + 'static;

    /// Return the workspace path
    fn workspace(&self) -> &str;

    /// Return the workspace path
    fn set_workspace<S: ToString>(&mut self, path: S);

    /// Returns a mutable reference to the list of symbols
    fn symbols(&self) -> &Arc<Mutex<Vec<String>>>;

    /// Returns a shared reference to the streams object
    fn streams(&self) -> &Arc<HashMap<String, Mutex<Series>>>;

    /// Returns a mutable reference to the stream object
    fn set_streams(&mut self, streams: Arc<HashMap<String, Mutex<Series>>>);

    /// Returns an immutable reference to the threads vector
    fn threads(&self) -> &Arc<Mutex<Vec<JoinHandle<Status>>>>;

    /// Returns the time series of the given symbols
    fn retrieve_history(&mut self, filter: Filter) -> Result<HashMap<String, TimeSeries>, Status>;

    /// Returns the time series of the given symbols
    fn earliest_timestamps(
        &mut self,
        filter: Filter,
    ) -> Result<HashMap<String, Result<i64, String>>, Status>;

    /// Returns true if the provider is running
    fn is_working(&self) -> &Arc<AtomicBool>;

    /// Stop working
    fn stop(&self);

    /// Self Initialization (e.g. loads market hours)
    fn init(&mut self) -> Result<(), Status>;

    /// The bar sizes kept for every symbol
    fn bar_sizes(&self) -> Vec<Interval>;

    /// How many bars are kept per symbol and bar size
    fn history_size(&self) -> usize {
        HISTORY_SIZE
    }

    /// The live price feed (a WebSocket stream or polling, as the provider allows)
    fn live_feed(&self) -> LiveFeed;

    /// How long to wait before reconnecting after the live feed fails. The feed keeps
    /// reconnecting until the provider stops.
    fn reconnect_delay(&self) -> Duration {
        Duration::from_secs(5)
    }

    /// Return an immutable reference to the markets map
    fn markets(&self) -> &Arc<HashMap<String, Market<Self>>>;

    /// Start the WebSocket service to allow client receive real-time data
    fn start_websocket_service(
        &self,
        cert: &str,
        key: &str,
        addr: impl Into<SocketAddr>,
    ) -> Result<(), Status>;

    /// Return the map of all transmitting channels belonging to the end users (WebSocket)
    fn websocket_channels(&self) -> &Arc<Mutex<HashMap<Symbol, Vec<Sender<Self::WSData>>>>>;

    /// Return the map of all transmitting channels belonging to the listeners (JobSrv)
    fn listeners(&self) -> &Arc<Mutex<HashMap<Symbol, Vec<Sender<Packet>>>>>;

    /// Process the ticker and prepare a packet to send to the listener
    fn send_to_listener(sym: &String, t: Ticker) -> Packet;

    /// Launches a provider made by `make` (which sets its workspace and settings)
    fn launch<S: AsRef<Path> + Display>(
        make: &dyn Fn() -> Result<Self, Status>,
        symbols: Vec<S>,
        cert: &str,
        key: &str,
        addr: impl Into<SocketAddr>,
    ) -> Result<Self, Status>
    where
        Self: Sized + Send + 'static,
    {
        use std::fs::OpenOptions;

        let mut this = make()?;
        convert!(std::fs::create_dir_all(this.workspace()), ErrorCode::FS)?;
        *this.symbols().lock().unwrap() = symbols.iter().map(|s| s.to_string()).collect();
        this.is_working().store(true, Relaxed);
        this.init()?;
        let sizes = this.bar_sizes();
        let cap = this.history_size();
        if sizes.is_empty() {
            return Err(failed!("No bar sizes to keep", ErrorCode::Data));
        }

        let dataset_filename = format!("{}/dataset.dat", this.workspace());
        let dataset = convert!(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(dataset_filename),
            ErrorCode::FS
        )?;
        // The file layout depends on the symbols, bar sizes and capacity; start over when they change.
        let layout = format!(
            "{}\n{}\n{cap}\n",
            this.symbols().lock().unwrap().join(","),
            sizes.iter().map(|s| s.to_string()).collect::<Vec<_>>().join(",")
        );
        let layout_filename = format!("{}/dataset.layout", this.workspace());
        let len = this.symbols().lock().unwrap().len() * Series::size_of(cap, sizes.len());
        let same_layout = std::fs::read_to_string(&layout_filename).map(|l| l == layout).unwrap_or(false);
        let initialize = !same_layout || dataset.metadata().map(|m| m.len() as usize != len).unwrap_or(true);
        if initialize {
            convert!(dataset.set_len(0), ErrorCode::FS)?;
            convert!(dataset.set_len(len as u64), ErrorCode::FS)?;
            convert!(std::fs::write(&layout_filename, &layout), ErrorCode::FS)?;
        }
        let mut memmap =
            unsafe { convert!(memmap2::MmapOptions::new().map_mut(&dataset), ErrorCode::FS)? };
        let mut base = memmap.as_mut_ptr();
        std::mem::forget(dataset);
        std::mem::forget(memmap);

        let mut streams = HashMap::new();
        let binding = this.symbols().clone();
        let syms = binding.lock().unwrap();
        for sym in &*syms {
            let stream;
            (stream, base) = Series::new(sym.clone(), base, initialize, cap, &sizes);
            streams.insert(sym.clone(), Mutex::new(stream));
        }

        let streams = Arc::new(streams);
        this.set_streams(streams.clone());

        let (tx, rx) = crossbeam_channel::unbounded::<(String, Ticker)>();
        let working = this.is_working().clone();
        let channels = this.websocket_channels().clone();
        let listeners = this.listeners().clone();
        let builder = thread::Builder::new().name("realtime-stream".into());
        let hdl = Some(
            builder
                .spawn(move || {
                    let mut code = Status::successful();
                    while working.load(Relaxed) {
                        match rx.recv_timeout(Duration::from_secs(1)) {
                            Ok((sym, t)) => {
                                println!(
                                    "{sym} [{}]: {} ({})",
                                    chrono::NaiveDateTime::from_timestamp_opt(t.datetime as i64, 0)
                                        .unwrap(),
                                    t.close,
                                    t.volume
                                );

                                if let Some(list) = listeners.lock().unwrap().get_mut(&sym) {
                                    let mut remove_later = vec![];
                                    let pack = Self::send_to_listener(&sym, t);
                                    for i in 0..list.len() {
                                        if let Err(e) = list[i].send(pack.clone()) {
                                            remove_later.push(i);
                                            eprintln!("{e}")
                                        }
                                    }
                                    if !remove_later.is_empty() {
                                        println!("remove_later = {remove_later:?}");
                                        for i in remove_later.iter().rev() {
                                            list.remove(*i);
                                        }
                                    }
                                }

                                // TODO: Send t to every JobSrv and websocket subscriber
                                if let Some(list) = channels.lock().unwrap().get_mut(&sym) {
                                    let mut remove_later = vec![];
                                    for i in 0..list.len() {
                                        // println!("Sending to {i}");
                                        if let Err(e) = list[i].send(Self::WSData::from(t)) {
                                            remove_later.push(i);
                                            eprintln!("{e}")
                                        }
                                    }
                                    if !remove_later.is_empty() {
                                        // println!("remove_later = {remove_later:?}");
                                        for i in remove_later.iter().rev() {
                                            list.remove(*i);
                                        }
                                    }
                                };
                            }
                            Err(RecvTimeoutError::Disconnected) => {
                                code = failed!("Connection lost", ErrorCode::Network);
                                working.store(false, Relaxed);
                            }
                            Err(_) => (),
                        }
                    }
                    code
                })
                .unwrap(),
        );

        let working = this.is_working().clone();
        let builder = thread::Builder::new().name("realtime-feed".into());
        let symbols = this.symbols().clone();
        let feed = this.live_feed();
        let delay = this.reconnect_delay();
        builder
            .spawn(move || {
                while working.load(Relaxed) {
                    let syms = symbols.lock().unwrap().clone();
                    if let Err(e) = feed(syms, tx.clone(), working.clone()) {
                        eprintln!("{e}");
                        eprintln!("Reconnecting in {}s ...", delay.as_secs_f32());
                        thread::sleep(delay);
                    }
                }
            })
            .unwrap();

        this.start_websocket_service(cert, key, addr)?;
        this.threads().lock().unwrap().push(hdl.unwrap());
        Ok(this)
    }
}

mod test {
    #[test]
    fn provider() {}
}
