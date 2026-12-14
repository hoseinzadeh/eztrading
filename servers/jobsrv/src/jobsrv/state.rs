//! Each bot's state, kept in the database so that a job server that restarts (after a crash or
//! an upgrade) starts its bots where they were: process states and variables, cash, positions,
//! and the price history indicators read.
//!
//! The runtime hands the state over the moment a bot trades or a process changes state, and the
//! wake does not end until it is written, together with the trade (see [`saved`]). Changes to
//! variables alone, and the price history, are written by a background thread, only when they
//! differ from what was written last. See `package/inc/snapshot.h`.

use super::orders;
use com::db::{transaction, DbConfig, DbResult, Store};
use com::perf::{Perf, KIND as PERF_KIND};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The record kinds of a bot's state and price history, named by its number.
pub const KIND: &str = "bot_state";
pub const HISTORY_KIND: &str = "bot_history";
const SAVE_EVERY: Duration = Duration::from_secs(1);
/// The price history is large, so it is looked at less often.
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
type SavedFn = unsafe extern "C" fn(ctx: *mut c_void, run: u32, state: *const c_char);
/// The runtime's `ezt_set_saved_hook`.
pub type SetSavedFn = unsafe extern "C" fn(f: Option<SavedFn>, ctx: *mut c_void);

/// A plugin's runtime can save and load state (plugins built before this can't).
#[derive(Clone, Copy)]
pub struct StateHooks {
    pub next: NextFn,
    pub snapshot: SnapshotFn,
    pub history_save: HistorySaveFn,
    pub history_load: HistoryLoadFn,
}

/// Where bots' states are kept: the database here. Another store (Redis, say) would implement
/// the same, and nothing else would change.
pub trait StateStore: Send {
    fn load(&mut self, kind: &str, run: u32) -> DbResult<Option<String>>;
    /// Writes a bot's state, the record of the orders it includes and, after a trade, its
    /// performance record: all or none.
    fn save(&mut self, run: u32, state: &str, orders: Option<&Value>, perf: Option<&Perf>) -> DbResult<()>;
    fn load_orders(&mut self, run: u32) -> DbResult<Option<Value>>;
    fn save_history(&mut self, run: u32, history: &str) -> DbResult<()>;
    fn delete(&mut self, run: u32) -> DbResult<()>;
}

struct DbStates(Box<dyn Store>);

impl StateStore for DbStates {
    fn load(&mut self, kind: &str, run: u32) -> DbResult<Option<String>> {
        let record = self.0.config_get(kind, &run.to_string())?;
        Ok(record.and_then(|r| r.body.get("text").and_then(Value::as_str).map(str::to_owned)))
    }

    fn load_orders(&mut self, run: u32) -> DbResult<Option<Value>> {
        Ok(self.0.config_get(orders::KIND, &run.to_string())?.map(|r| r.body))
    }

    fn save(&mut self, run: u32, state: &str, orders: Option<&Value>, perf: Option<&Perf>) -> DbResult<()> {
        let body = json!({ "text": state });
        let perf = perf.and_then(|p| serde_json::to_value(p).ok().map(|body| (p.name(), body)));
        transaction(self.0.as_mut(), |db| {
            db.config_put(KIND, &run.to_string(), &body, None)?;
            if let Some(orders) = orders {
                db.config_put(orders::KIND, &run.to_string(), orders, None)?;
            }
            if let Some((name, body)) = &perf {
                db.config_put(PERF_KIND, name, body, None)?;
            }
            Ok(())
        })
    }

    fn save_history(&mut self, run: u32, history: &str) -> DbResult<()> {
        self.0.config_put(HISTORY_KIND, &run.to_string(), &json!({ "text": history }), None).map(|_| ())
    }

    fn delete(&mut self, run: u32) -> DbResult<()> {
        self.0.config_delete(KIND, &run.to_string())?;
        self.0.config_delete(orders::KIND, &run.to_string())?;
        self.0.config_delete(HISTORY_KIND, &run.to_string()).map(|_| ())
    }
}

struct Entry {
    /// Null until the bot has been launched.
    machine: *mut c_void,
    hooks: StateHooks,
    seen_version: u64,
    /// What was written last.
    state: String,
    history: String,
    history_at: Instant,
}

unsafe impl Send for Entry {}

// Lock order: the bots, then the performance records, then the database.
fn bots() -> MutexGuard<'static, HashMap<u32, Entry>> {
    static BOTS: OnceLock<Mutex<HashMap<u32, Entry>>> = OnceLock::new();
    BOTS.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner())
}

static CONFIG: OnceLock<DbConfig> = OnceLock::new();

fn store() -> MutexGuard<'static, Option<Box<dyn StateStore>>> {
    static STORE: OnceLock<Mutex<Option<Box<dyn StateStore>>>> = OnceLock::new();
    let mut store = STORE.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    if store.is_none() {
        match CONFIG.get().map(com::db::open) {
            Some(Ok(db)) => *store = Some(Box::new(DbStates(db))),
            Some(Err(e)) => eprintln!("Bot state can't be saved: {e}"),
            None => {}
        }
    }
    store
}

unsafe extern "C" fn collect(ctx: *mut c_void, s: *const c_char, n: usize) {
    let text = std::slice::from_raw_parts(s as *const u8, n);
    (*(ctx as *mut String)).push_str(&String::from_utf8_lossy(text));
}

/// Before launching bot `run`: hands its saved state to the machine the plugin builds next on
/// this thread, and gets ready to keep what that machine reports. `true` if there was a state.
/// An error means the state could not be read: whether there is one is not known.
pub fn restore(cfg: &DbConfig, run: u32, hooks: StateHooks) -> Result<Restored, String> {
    CONFIG.get_or_init(|| cfg.clone());
    bots().insert(run, Entry { machine: std::ptr::null_mut(), hooks, seen_version: 0, state: String::new(), history: String::new(), history_at: Instant::now() });
    let (state, orders, history) = {
        let mut store = store();
        let store = store.as_mut().ok_or("the database can't be opened")?;
        let failed = |e| format!("could not read its state: {e}");
        let history = store.load(HISTORY_KIND, run).unwrap_or_else(|e| {
            eprintln!("Could not read the price history of bot {run}: {e}");
            None
        });
        (store.load(KIND, run).map_err(failed)?, store.load_orders(run).map_err(failed)?, history)
    };
    if let Some(history) = history.and_then(|s| CString::new(s).ok()) {
        unsafe { (hooks.history_load)(history.as_ptr()) };
    }
    Ok(Restored { state, orders })
}

/// What was saved of a bot.
pub struct Restored {
    pub state: Option<String>,
    pub orders: Option<Value>,
}

/// Hands a saved state to the machine the plugin builds next on this thread.
pub fn give(hooks: StateHooks, state: &str) {
    if let Ok(state) = CString::new(state) {
        unsafe { (hooks.next)(state.as_ptr()) };
    }
}

/// Starts saving a running bot. `machine` must stay valid until [`forget`] returns.
pub fn watch(run: u32, machine: *mut c_void) {
    if let Some(e) = bots().get_mut(&run) {
        e.machine = machine;
    }
    static THREAD: OnceLock<()> = OnceLock::new();
    THREAD.get_or_init(|| {
        std::thread::spawn(|| loop {
            std::thread::sleep(SAVE_EVERY);
            flush(false);
        });
    });
}

/// The bot is about to be stopped: stop saving it, and drop what was saved if it is not coming
/// back.
pub fn forget(run: u32, remove: bool) {
    let mut bots = bots();
    bots.remove(&run);
    if remove {
        if let Some(store) = store().as_mut() {
            if let Err(e) = store.delete(run) {
                eprintln!("Could not drop the state of bot {run}: {e}");
            }
        }
    }
}

/// The runtime's hook for a commit that must not be lost. Runs on the bot's worker thread,
/// which carries on once this returns.
///
/// # Safety
/// `state` must be a NUL-terminated string.
pub unsafe extern "C" fn saved(_ctx: *mut c_void, run: u32, state: *const c_char) {
    let trades = super::perf::take_pending(run);
    if state.is_null() {
        return;
    }
    let state = CStr::from_ptr(state).to_string_lossy();
    let orders = orders::with_state(run);
    let mut bots = bots();
    // A bot that is being stopped keeps no state, but its trades still happened.
    let entry = bots.get_mut(&run);
    let changed = entry.as_ref().is_some_and(|e| e.state != *state);
    super::perf::record(run, trades, |perf| {
        let Some(entry) = entry else { return false };
        if !changed && perf.is_none() {
            return true;
        }
        let mut store = store();
        let Some(store) = store.as_mut() else {
            orders::set_unsaved(run, true);
            return false;
        };
        match store.save(run, &state, orders.as_ref(), perf) {
            Ok(()) => {
                entry.state = state.to_string();
                orders::set_unsaved(run, false);
                true
            }
            Err(e) => {
                eprintln!("Could not save the state of bot {run}: {e}");
                orders::set_unsaved(run, true);
                false
            }
        }
    });
}

/// Writes what changed without a trade or a change of state: variables, and every minute the
/// price history. With `all`, the history too whatever the time.
pub fn flush(all: bool) {
    // Held while writing, so that a bot being forgotten is not written back afterwards.
    let mut bots = bots();
    for (run, e) in bots.iter_mut() {
        if e.machine.is_null() {
            continue;
        }
        let version = unsafe { (e.hooks.snapshot)(e.machine, None, std::ptr::null_mut()) };
        // Nothing has run yet, or a commit is under way (which keeps what matters itself).
        if version == 0 {
            continue;
        }
        // After a failed save the bot orders nothing until one works.
        let retry = orders::is_unsaved(*run);
        if version != e.seen_version || retry {
            let mut state = String::new();
            if unsafe { (e.hooks.snapshot)(e.machine, Some(collect), &mut state as *mut String as *mut c_void) } == 0 {
                continue;
            }
            if state == e.state && !retry {
                e.seen_version = version;
            } else if let Some(store) = store().as_mut() {
                match store.save(*run, &state, orders::record(*run).as_ref(), None) {
                    Ok(()) => {
                        (e.state, e.seen_version) = (state, version);
                        orders::set_unsaved(*run, false);
                    }
                    Err(err) => {
                        eprintln!("Could not save the state of bot {run}: {err}");
                        orders::set_unsaved(*run, true);
                    }
                }
            }
        }
        if all || e.history.is_empty() || e.history_at.elapsed() >= HISTORY_EVERY {
            let mut history = String::new();
            unsafe { (e.hooks.history_save)(collect, &mut history as *mut String as *mut c_void) };
            e.history_at = Instant::now();
            if history != e.history {
                if let Some(store) = store().as_mut() {
                    match store.save_history(*run, &history) {
                        Ok(()) => e.history = history,
                        Err(err) => eprintln!("Could not save the price history of bot {run}: {err}"),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobsrv::perf;

    unsafe extern "C" fn no_next(_: *const c_char) {}
    unsafe extern "C" fn no_snapshot(_: *mut c_void, _: Option<Write>, _: *mut c_void) -> u64 {
        0
    }
    unsafe extern "C" fn no_history(_: Write, _: *mut c_void) {}
    unsafe extern "C" fn no_book(_: *mut c_void, _: Option<unsafe extern "C" fn(*mut c_void, *const c_char, f64, f64)>, _: *mut c_void) -> f64 {
        -1.0
    }

    #[test]
    fn a_trade_is_written_with_the_state_that_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DbConfig::from_url(&format!("sqlite://{}/ez.db", dir.path().display())).unwrap().normalized().unwrap();
        let hooks = StateHooks { next: no_next, snapshot: no_snapshot, history_save: no_history, history_load: no_next };
        assert!(restore(&cfg, 77, hooks).unwrap().state.is_none(), "a new bot has no state");
        perf::start(&cfg, 77, 1, "plugin", "M", 1000.0, std::ptr::null_mut(), no_book);

        let mut db = com::db::open(&cfg).unwrap();
        let record = |db: &mut Box<dyn Store>| {
            let rows = db.config_list(Some(PERF_KIND)).unwrap();
            rows.first().map(|r| serde_json::from_value::<Perf>(r.body.clone()).unwrap())
        };
        for _ in 0..100 {
            if record(&mut db).is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(200));

        let saves = std::ptr::dangling_mut::<c_void>();
        let buy = |saves| unsafe { perf::collect_fill(saves, 77, c"AAPL".as_ptr(), 5.0, 10.0, 0) };
        buy(saves);
        assert_eq!(record(&mut db).unwrap().trades.len(), 0, "not recorded before the state is");
        unsafe { saved(std::ptr::null_mut(), 77, c"holding 5".as_ptr()) };
        let state = |db: &mut Box<dyn Store>| db.config_get(KIND, "77").unwrap().map(|r| r.body["text"].as_str().unwrap().to_owned());
        assert_eq!(state(&mut db).as_deref(), Some("holding 5"));
        assert_eq!(record(&mut db).unwrap().trades.len(), 1);

        // Stopped for good: nothing of its state stays, not even from a wake that was still running.
        forget(77, true);
        assert_eq!(state(&mut db), None);
        buy(saves);
        unsafe { saved(std::ptr::null_mut(), 77, c"holding 10".as_ptr()) };
        assert_eq!(state(&mut db), None);
    }
}
