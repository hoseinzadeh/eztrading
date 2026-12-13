//! Each bot's state, kept in the database so that a job server that restarts (after a crash or
//! an upgrade) starts its bots where they were: process states and variables, cash, positions,
//! and the price history indicators read.
//!
//! The runtime keeps the state as it was after each process's latest wake (see
//! `package/inc/snapshot.h`). A background thread writes it when it changed, and everything is
//! written once more when the server is asked to stop.

use com::db::{DbConfig, Store};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The record kind of a bot's state, named by its number.
pub const KIND: &str = "bot_state";
const SAVE_EVERY: Duration = Duration::from_secs(1);
/// The price history is larger and changes less, so it is written less often.
const HISTORY_EVERY: Duration = Duration::from_secs(60);

pub type Write = unsafe extern "C" fn(ctx: *mut c_void, s: *const c_char, n: usize);
/// The runtime's `ezt_next_snapshot`.
pub type NextFn = unsafe extern "C" fn(text: *const c_char);
/// The runtime's `ezt_machine_snapshot`.
pub type SnapshotFn = unsafe extern "C" fn(machine: *mut c_void, write: Option<Write>, ctx: *mut c_void) -> u64;
/// The runtime's `ezt_history_save`.
pub type HistorySaveFn = unsafe extern "C" fn(write: Write, ctx: *mut c_void);
/// The runtime's `ezt_history_load`.
pub type HistoryLoadFn = unsafe extern "C" fn(text: *const c_char);

/// A plugin's runtime can save and load state (plugins built before this can't).
#[derive(Clone, Copy)]
pub struct StateHooks {
    pub next: NextFn,
    pub snapshot: SnapshotFn,
    pub history_save: HistorySaveFn,
    pub history_load: HistoryLoadFn,
}

struct Entry {
    machine: *mut c_void,
    hooks: StateHooks,
    saved_version: u64,
    state: String,
    history: String,
    history_at: Instant,
}

unsafe impl Send for Entry {}

fn bots() -> MutexGuard<'static, HashMap<u32, Entry>> {
    static BOTS: OnceLock<Mutex<HashMap<u32, Entry>>> = OnceLock::new();
    BOTS.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner())
}

fn store(cfg: &DbConfig) -> MutexGuard<'static, Option<Box<dyn Store>>> {
    static DB: OnceLock<Mutex<Option<Box<dyn Store>>>> = OnceLock::new();
    let mut db = DB.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    if db.is_none() {
        match com::db::open(cfg) {
            Ok(d) => *db = Some(d),
            Err(e) => eprintln!("Bot state can't be saved: {e}"),
        }
    }
    db
}

unsafe extern "C" fn collect(ctx: *mut c_void, s: *const c_char, n: usize) {
    let text = std::slice::from_raw_parts(s as *const u8, n);
    (*(ctx as *mut String)).push_str(&String::from_utf8_lossy(text));
}

/// Before launching bot `run`: hands its saved state to the machine the plugin builds next on
/// this thread. `true` if there was one.
pub fn restore(cfg: &DbConfig, run: u32, hooks: StateHooks) -> bool {
    let record = store(cfg).as_mut().and_then(|db| match db.config_get(KIND, &run.to_string()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Could not read the state of bot {run}: {e}");
            None
        }
    });
    let Some(record) = record else { return false };
    let text = |k: &str| record.body.get(k).and_then(Value::as_str).and_then(|s| CString::new(s).ok());
    if let Some(history) = text("history") {
        unsafe { (hooks.history_load)(history.as_ptr()) };
    }
    let Some(state) = text("state") else { return false };
    unsafe { (hooks.next)(state.as_ptr()) };
    true
}

/// Starts saving a running bot. `machine` must stay valid until [`forget`] returns.
pub fn watch(cfg: &DbConfig, run: u32, machine: *mut c_void, hooks: StateHooks) {
    bots().insert(run, Entry { machine, hooks, saved_version: 0, state: String::new(), history: String::new(), history_at: Instant::now() });
    static THREAD: OnceLock<()> = OnceLock::new();
    let cfg = cfg.clone();
    THREAD.get_or_init(|| {
        std::thread::spawn(move || loop {
            std::thread::sleep(SAVE_EVERY);
            flush(&cfg, false);
        });
    });
}

/// The bot is about to be stopped: stop saving it, and drop what was saved if it is not coming
/// back.
pub fn forget(cfg: &DbConfig, run: u32, remove: bool) {
    bots().remove(&run);
    if remove {
        if let Some(db) = store(cfg).as_mut() {
            let _ = db.config_delete(KIND, &run.to_string());
        }
    }
}

/// Writes every bot's state that changed; with `all`, writes them all with the newest history.
pub fn flush(cfg: &DbConfig, all: bool) {
    // Held while writing, so that a bot being forgotten is not written back afterwards.
    let mut bots = bots();
    for (run, e) in bots.iter_mut() {
        let version = unsafe { (e.hooks.snapshot)(e.machine, None, std::ptr::null_mut()) };
        // Nothing has run yet: what is saved (if anything) is still right.
        if version == 0 || (version == e.saved_version && !all) {
            continue;
        }
        e.state.clear();
        unsafe { (e.hooks.snapshot)(e.machine, Some(collect), &mut e.state as *mut String as *mut c_void) };
        if all || e.history.is_empty() || e.history_at.elapsed() >= HISTORY_EVERY {
            e.history.clear();
            e.history_at = Instant::now();
            unsafe { (e.hooks.history_save)(collect, &mut e.history as *mut String as *mut c_void) };
        }
        let body = json!({ "state": e.state, "history": e.history });
        if let Some(db) = store(cfg).as_mut() {
            match db.config_put(KIND, &run.to_string(), &body, None) {
                Ok(_) => e.saved_version = version,
                Err(err) => eprintln!("Could not save the state of bot {run}: {err}"),
            }
        }
    }
}
