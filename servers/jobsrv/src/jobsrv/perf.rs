//! How each bot is doing, recorded while it runs.
//!
//! A plugin's runtime keeps every bot's own account (starting capital, cash, holdings) and tells
//! [`collect_fill`] about every fill. A background thread looks at each account every few
//! seconds, keeps the account's value over time, and saves one record per run in the database
//! (see `com::perf`). The record stays when the bot stops: that is the history.

use com::chrono::Utc;
use com::db::{DbConfig, Store};
use com::perf::{Holding, Perf, Point, Trade, KIND};
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// How often accounts are looked at.
const SAMPLE_EVERY: Duration = Duration::from_secs(15);
/// A flat account still gets a value this often (seconds).
const QUIET_POINT: i64 = 300;
/// Finished runs are forgotten after this long (seconds).
const KEEP_FINISHED: i64 = 180 * 86_400;

/// The runtime's `ezt_machine_book`.
pub type BookFn = unsafe extern "C" fn(
    machine: *mut c_void,
    held: Option<unsafe extern "C" fn(ctx: *mut c_void, sym: *const c_char, shares: f64, price: f64)>,
    ctx: *mut c_void,
) -> f64;

struct Entry {
    perf: Perf,
    machine: *mut c_void,
    book: BookFn,
    dirty: bool,
}

unsafe impl Send for Entry {}

fn runs() -> MutexGuard<'static, HashMap<u32, Entry>> {
    static RUNS: OnceLock<Mutex<HashMap<u32, Entry>>> = OnceLock::new();
    RUNS.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner())
}

/// Trades of bots whose record is not there yet: a bot can trade in its first wake, before
/// [`start`] has run.
fn early() -> MutexGuard<'static, HashMap<u32, Vec<Trade>>> {
    static EARLY: OnceLock<Mutex<HashMap<u32, Vec<Trade>>>> = OnceLock::new();
    EARLY.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner())
}

enum Cmd {
    Start(u32),
    Stop(u32, Sender<()>),
}

fn thread(db_config: &DbConfig) -> &'static Sender<Cmd> {
    static TX: OnceLock<Sender<Cmd>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = unbounded();
        let cfg = db_config.clone();
        std::thread::spawn(move || run(cfg, rx));
        tx
    })
}

fn now() -> i64 {
    Utc::now().timestamp()
}

/// A bot is starting: record its run. `machine` must stay valid until [`finish`] returns.
pub fn start(
    db_config: &DbConfig,
    run: u32,
    user_id: u32,
    plugin: &str,
    machine_name: &str,
    capital: f64,
    machine: *mut c_void,
    book: BookFn,
) {
    let t = now();
    let perf = Perf {
        run,
        user_id,
        plugin: plugin.to_owned(),
        machine: machine_name.to_owned(),
        started: t,
        capital,
        cash: capital,
        equity: vec![Point { t, equity: capital, cash: capital }],
        ..Default::default()
    };
    let tx = thread(db_config);
    let mut entry = Entry { perf, machine, book, dirty: true };
    // In place at once, so that no trade made from here on finds no record.
    {
        let mut runs = runs();
        for t in early().remove(&run).unwrap_or_default() {
            entry.perf.push_trade(t);
        }
        runs.insert(run, entry);
    }
    let _ = tx.send(Cmd::Start(run));
}

/// A bot is being stopped: take its last account value and close its record. Returns when that
/// is done, so the machine can be stopped right after.
pub fn finish(db_config: &DbConfig, run: u32) {
    let (ack, done) = bounded(1);
    if thread(db_config).send(Cmd::Stop(run, ack)).is_ok() {
        let _ = done.recv_timeout(Duration::from_secs(10));
    }
}

thread_local! {
    /// Fills of the wake running on this thread, until the bot's state is kept with them.
    static PENDING: RefCell<Vec<(u32, Trade)>> = const { RefCell::new(Vec::new()) };
}

/// The fills of bot `run`'s wake on this thread, which have not been recorded yet.
pub fn take_pending(run: u32) -> Vec<Trade> {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let (mine, others): (Vec<_>, Vec<_>) = p.drain(..).partition(|(r, _)| *r == run);
        *p = others;
        mine.into_iter().map(|(_, t)| t).collect()
    })
}

/// Records `trades` of bot `run`, and hands its record (if there is one and it changed) to
/// `write`, which returns whether it was saved. Nothing else saves the record meanwhile.
pub fn record<F: FnOnce(Option<&Perf>) -> bool>(run: u32, trades: Vec<Trade>, write: F) {
    let mut runs = runs();
    let changed = !trades.is_empty();
    let entry = runs.get_mut(&run).filter(|_| changed);
    match entry {
        Some(e) => {
            for t in trades {
                e.perf.push_trade(t);
            }
            // if it can't be written now, the thread below tries again
            e.dirty = !write(Some(&e.perf));
        }
        None => {
            if changed {
                early().entry(run).or_default().extend(trades);
            }
            write(None);
        }
    }
}

/// The runtime's fill hook. A non-null `ctx` says that the runtime also reports when the bot's
/// state is to be kept (see `state::saved`), and the fill is recorded then.
///
/// # Safety
/// `sym` must be a NUL-terminated string.
pub unsafe extern "C" fn collect_fill(ctx: *mut c_void, run: u32, sym: *const c_char, shares: f64, price: f64, _bar: i64) {
    if sym.is_null() {
        return;
    }
    let symbol = CStr::from_ptr(sym).to_string_lossy().into_owned();
    let trade = Trade { t: now(), symbol: symbol.clone(), shares, price };
    if !ctx.is_null() {
        PENDING.with(|p| p.borrow_mut().push((run, trade)));
    } else if let Some(e) = runs().get_mut(&run) {
        e.perf.push_trade(trade);
        e.dirty = true;
    }
    super::logs::note(
        run,
        &format!("{} {} {} at {:.2}", if shares > 0.0 { "bought" } else { "sold" }, shares.abs(), symbol, price),
    );
}

struct Held(Vec<Holding>);

unsafe extern "C" fn held(ctx: *mut c_void, sym: *const c_char, shares: f64, price: f64) {
    let h = &mut *(ctx as *mut Held);
    h.0.push(Holding {
        symbol: CStr::from_ptr(sym).to_string_lossy().into_owned(),
        shares,
        price: price.is_finite().then_some(price),
    });
}

/// Reads the account of a running bot and adds a point when it moved (or it has been quiet).
fn sample(e: &mut Entry, t: i64) {
    let mut h = Held(vec![]);
    let cash = unsafe { (e.book)(e.machine, Some(held), &mut h as *mut Held as *mut c_void) };
    if cash < 0.0 {
        return; // the bot has no account (yet)
    }
    let mut equity = cash;
    for x in &mut h.0 {
        if x.price.is_none() {
            // no bar yet: value it at the last fill
            x.price = e.perf.trades.iter().rev().find(|t| t.symbol == x.symbol).map(|t| t.price);
        }
        equity += x.shares * x.price.unwrap_or(0.0);
    }
    let last = e.perf.equity.last().cloned().unwrap_or_default();
    let moved = (equity - last.equity).abs() > 1e-6 || (cash - last.cash).abs() > 1e-6;
    if moved || t - last.t >= QUIET_POINT {
        e.perf.push_point(Point { t, equity, cash });
        e.dirty = true;
    }
    if h.0 != e.perf.holdings || (cash - e.perf.cash).abs() > 1e-9 {
        e.dirty = true;
    }
    e.perf.cash = cash;
    e.perf.holdings = h.0;
}

fn save(db: &mut dyn Store, perf: &Perf) {
    match serde_json::to_value(perf) {
        Ok(body) => {
            if let Err(e) = db.config_put(KIND, &perf.name(), &body, None) {
                eprintln!("Could not save the performance of bot {}: {e}", perf.run);
            }
        }
        Err(e) => eprintln!("Could not save the performance of bot {}: {e}", perf.run),
    }
}

/// Runs of this bot number that never got an end (the server went down): close them.
fn close_old(db: &mut dyn Store, run: u32, current: i64) {
    let Ok(rows) = db.config_list(Some(KIND)) else { return };
    for r in rows {
        if let Ok(mut p) = serde_json::from_value::<Perf>(r.body) {
            if p.run == run && p.ended.is_none() && p.started != current {
                p.ended = Some(p.equity.last().map(|x| x.t).unwrap_or(p.started));
                p.end_reason = Some("restarted".into());
                save(db, &p);
            }
        }
    }
}

fn forget_old(db: &mut dyn Store) {
    let Ok(rows) = db.config_list(Some(KIND)) else { return };
    for r in rows {
        let old = serde_json::from_value::<Perf>(r.body).ok().and_then(|p| p.ended).is_some_and(|e| now() - e > KEEP_FINISHED);
        if old {
            let _ = db.config_delete(KIND, &r.name);
        }
    }
}

fn run(cfg: DbConfig, rx: Receiver<Cmd>) {
    let mut db = match com::db::open(&cfg) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Performance records are off: {e}");
            return;
        }
    };
    forget_old(db.as_mut());
    loop {
        match rx.recv_timeout(SAMPLE_EVERY) {
            Ok(Cmd::Start(run)) => {
                let mut runs = runs();
                if let Some(e) = runs.get_mut(&run) {
                    close_old(db.as_mut(), run, e.perf.started);
                    e.dirty = false;
                    save(db.as_mut(), &e.perf);
                }
            }
            Ok(Cmd::Stop(run, ack)) => {
                let finished = runs().remove(&run);
                if let Some(mut e) = finished {
                    let t = now();
                    sample(&mut e, t);
                    e.perf.ended = Some(t);
                    e.perf.end_reason = Some("stopped".into());
                    save(db.as_mut(), &e.perf);
                }
                let _ = ack.send(());
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                let t = now();
                let mut guard = runs();
                for e in guard.values_mut() {
                    sample(e, t);
                    if e.dirty {
                        e.dirty = false;
                        save(db.as_mut(), &e.perf);
                    }
                }
            }
            Err(_) => return,
        }
    }
}
