//! AI for the bots a job server runs.
//!
//! The AI connections are the ones in the platform database (the same records and keys Studio's
//! Settings, `ezt-db import` and `ezt-agent --db-url` use). Every bot gets its own answer chain:
//! [`Live`] calls within the connection's limits unless the bot's kill switch is on, and every
//! answer (or failure) is saved in the database's `ai_answers` table under `bot <id>`, so a
//! backtest or a rerun can replay it.
//!
//! The chain reaches the bot's machine through the plugin's runtime: [`EngineHooks::prepare`]
//! hands it over (with the bot's bar size and kill switch) right before the machine is built, on
//! the same thread. Plugins built before per-run settings existed don't have the hook; their bots
//! run with AI calls using their fallbacks and the engine's default bar size.

use com::db::DbConfig;
use com::libc;
use com::net::{BotOptions, RunId};
use ezt_inference::db::DbInference;
use ezt_inference::engine::{AskFn, EngineBridge};
use ezt_inference::runtime::{Inference, Live, Recording};
use ezt_inference::Registry;
use std::ffi::{c_int, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The AI side of the job server.
pub struct AiHost {
    registry: Arc<Registry>,
    db: Option<Arc<DbInference>>,
    /// Chains of stopped bots: a machine that is being stopped may still be in a call, so its
    /// chain is kept until the server exits.
    retired: Vec<Box<EngineBridge>>,
}

/// One bot's chain and kill switch.
pub struct RunAi {
    stopped: Arc<AtomicBool>,
    bridge: Box<EngineBridge>,
}

impl RunAi {
    pub fn set_stopped(&self, stopped: bool) {
        self.stopped.store(stopped, Ordering::SeqCst);
    }

    #[cfg(test)]
    fn answer(&self, conn: &str, prompt: &str) -> (c_int, String) {
        self.bridge.answer(conn, &ezt_inference::Prompt { system: String::new(), prompt: prompt.into() })
    }
}

impl AiHost {
    /// The connections in the database `db` (keys need its master key).
    pub fn open(workspace: &Path, db: &DbConfig) -> Result<Self, String> {
        let (registry, store) =
            ezt_inference::db::open_registry(workspace, Some(db), Arc::new(|n: &str| std::env::var(n).ok()))?;
        Ok(Self::new(Arc::new(registry), store))
    }

    pub fn new(registry: Arc<Registry>, db: Option<Arc<DbInference>>) -> Self {
        AiHost { registry, db, retired: vec![] }
    }

    /// Where the connections are kept and which ones there are, for the log.
    pub fn describe(&self) -> String {
        let names: Vec<String> = self.registry.connections().into_iter().map(|c| c.name).collect();
        if names.is_empty() {
            format!("AI connections are kept in {} (none set up yet)", self.registry.storage())
        } else {
            format!("AI connections are kept in {}: {}", self.registry.storage(), names.join(", "))
        }
    }

    /// A new chain for bot `run_id`.
    pub fn for_run(&self, run_id: RunId, options: &BotOptions) -> RunAi {
        let stopped = Arc::new(AtomicBool::new(options.ai_stopped));
        let flag = stopped.clone();
        let live = Live { registry: self.registry.clone(), stopped: Arc::new(move || flag.load(Ordering::SeqCst)) };
        let chain: Box<dyn Inference> = match &self.db {
            Some(db) => Box::new(Recording { inner: live, sink: db.answers(&format!("bot {run_id}")).sink() }),
            None => Box::new(live),
        };
        RunAi { stopped, bridge: EngineBridge::new(chain) }
    }

    /// A bot was stopped: no more calls, but its chain stays valid.
    pub fn retire(&mut self, run: RunAi) {
        run.set_stopped(true);
        self.retired.push(run.bridge);
    }
}

type NextFn = unsafe extern "C" fn(ask: Option<AskFn>, ctx: *mut c_void, ai_stopped: c_int, bar_seconds: f64);
type CalendarFn = unsafe extern "C" fn(days: *const std::ffi::c_char);
type SetStoppedFn = unsafe extern "C" fn(machine: *mut c_void, stopped: c_int);
type RunIdFn = unsafe extern "C" fn(id: u32);
type LogFn = unsafe extern "C" fn(ctx: *mut c_void, level: c_int, line: *const std::ffi::c_char);
type SetLogFn = unsafe extern "C" fn(f: Option<LogFn>, ctx: *mut c_void);
type CapitalFn = unsafe extern "C" fn(capital: f64);
type FillFn = unsafe extern "C" fn(ctx: *mut c_void, run: u32, sym: *const std::ffi::c_char, shares: f64, price: f64, ts: i64);
/// The runtime's `ezt_machine_halt`.
pub type HaltFn = unsafe extern "C" fn(machine: *mut c_void, wait_ms: std::ffi::c_uint) -> c_int;
type SetFillFn = unsafe extern "C" fn(f: Option<FillFn>, ctx: *mut c_void);

/// The per-run hooks of one loaded plugin's runtime.
#[derive(Clone, Copy, Default)]
pub struct EngineHooks {
    next: Option<NextFn>,
    calendar: Option<CalendarFn>,
    set_stopped: Option<SetStoppedFn>,
    run_id: Option<RunIdFn>,
    capital: Option<CapitalFn>,
    book: Option<super::perf::BookFn>,
    state: Option<super::state::StateHooks>,
    halt: Option<HaltFn>,
    orders: Option<super::orders::Hooks>,
}

/// The days of a bot's trading calendar, from a month ago to some years ahead. The bot gets them
/// anew whenever it starts.
fn trading_days(options: &BotOptions) -> Option<std::ffi::CString> {
    const DAY: i64 = 86_400;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let schedule = options.schedule().ok()??;
    std::ffi::CString::new(schedule.table(now - 31 * DAY, now + 5 * 366 * DAY)).ok()
}

impl EngineHooks {
    /// Looks the hooks up in a plugin library opened with `dlopen`.
    ///
    /// # Safety
    /// `dl` must be a live handle from `dlopen` (or null).
    pub unsafe fn load(dl: *mut c_void) -> Self {
        if dl.is_null() {
            return Self::default();
        }
        let sym = |name: &[u8]| {
            let p = libc::dlsym(dl, name.as_ptr() as *const libc::c_char);
            (!p.is_null()).then_some(p)
        };
        // Collect what bots print, so it can be read per bot.
        if let Some(p) = sym(b"ezt_set_log\0") {
            std::mem::transmute::<*mut c_void, SetLogFn>(p)(Some(super::logs::collect), std::ptr::null_mut());
        }
        // Keep a bot's state the moment it trades or changes state.
        let mut saves = std::ptr::null_mut();
        if let Some(p) = sym(b"ezt_set_saved_hook\0") {
            std::mem::transmute::<*mut c_void, super::state::SetSavedFn>(p)(Some(super::state::saved), std::ptr::null_mut());
            saves = std::ptr::dangling_mut::<c_void>();
        }
        // Collect the bots' fills, so their performance can be recorded.
        if let Some(p) = sym(b"ezt_set_fill_hook\0") {
            std::mem::transmute::<*mut c_void, SetFillFn>(p)(Some(super::perf::collect_fill), saves);
        }
        // Bots with a brokerage account place their orders through this server.
        if let Some(p) = sym(b"ezt_set_order_hook\0") {
            std::mem::transmute::<*mut c_void, super::orders::SetOrderFn>(p)(Some(super::orders::place), std::ptr::null_mut());
        }
        if let Some(p) = sym(b"ezt_set_replayed_hook\0") {
            std::mem::transmute::<*mut c_void, super::orders::SetReplayedFn>(p)(Some(super::orders::replayed), std::ptr::null_mut());
        }
        let orders = || {
            sym(b"ezt_set_order_hook\0")?;
            Some(super::orders::Hooks {
                next_brokered: std::mem::transmute::<*mut c_void, super::orders::NextBrokeredFn>(sym(b"ezt_next_brokered\0")?),
                next_replay: std::mem::transmute::<*mut c_void, super::orders::NextReplayFn>(sym(b"ezt_next_replay\0")?),
                replay: std::mem::transmute::<*mut c_void, super::orders::MachineReplayFn>(sym(b"ezt_machine_replay\0")?),
                fill: std::mem::transmute::<*mut c_void, super::orders::MachineFillFn>(sym(b"ezt_machine_fill\0")?),
            })
        };
        let state = || {
            Some(super::state::StateHooks {
                next: std::mem::transmute::<*mut c_void, super::state::NextFn>(sym(b"ezt_next_snapshot\0")?),
                snapshot: std::mem::transmute::<*mut c_void, super::state::SnapshotFn>(sym(b"ezt_machine_snapshot\0")?),
                history_save: std::mem::transmute::<*mut c_void, super::state::HistorySaveFn>(sym(b"ezt_history_save\0")?),
                history_load: std::mem::transmute::<*mut c_void, super::state::HistoryLoadFn>(sym(b"ezt_history_load\0")?),
            })
        };
        EngineHooks {
            orders: orders(),
            state: state(),
            halt: sym(b"ezt_machine_halt\0").map(|p| std::mem::transmute::<*mut c_void, HaltFn>(p)),
            capital: sym(b"ezt_next_capital\0").map(|p| std::mem::transmute::<*mut c_void, CapitalFn>(p)),
            book: sym(b"ezt_machine_book\0").map(|p| std::mem::transmute::<*mut c_void, super::perf::BookFn>(p)),
            run_id: sym(b"ezt_next_run_id\0").map(|p| std::mem::transmute::<*mut c_void, RunIdFn>(p)),
            next: sym(b"ezt_next_machine\0").map(|p| std::mem::transmute::<*mut c_void, NextFn>(p)),
            calendar: sym(b"ezt_next_calendar\0").map(|p| std::mem::transmute::<*mut c_void, CalendarFn>(p)),
            set_stopped: sym(b"ezt_machine_ai_set_stopped\0").map(|p| std::mem::transmute::<*mut c_void, SetStoppedFn>(p)),
        }
    }

    /// The plugin's runtime takes per-run settings.
    pub fn available(&self) -> bool {
        self.next.is_some()
    }

    /// Hands the next machine built on this thread its AI chain, kill switch, bar size and trading
    /// calendar. Call it
    /// right before launching the machine, on the same thread. `false` if the plugin can't take it.
    pub fn prepare(&self, ai: &RunAi, options: &BotOptions) -> bool {
        let Some(next) = self.next else { return false };
        let ask: AskFn = EngineBridge::ask;
        if let (Some(f), Some(days)) = (self.calendar, trading_days(options)) {
            unsafe { f(days.as_ptr()) };
        }
        unsafe { next(Some(ask), ai.bridge.ctx(), options.ai_stopped as c_int, options.bar_seconds.unwrap_or(0.0)) };
        true
    }

    /// Tells the runtime the number of the next machine built on this thread, which it
    /// puts on that bot's log lines.
    pub fn number(&self, run_id: RunId) {
        if let Some(f) = self.run_id {
            unsafe { f(run_id) };
        }
    }

    /// The plugin's runtime keeps each bot's account (capital, cash, holdings, fills).
    pub fn tracks_accounts(&self) -> bool {
        self.capital.is_some() && self.book.is_some()
    }

    /// The runtime's reader of a bot's account.
    pub fn book(&self) -> Option<super::perf::BookFn> {
        self.book
    }

    /// How to stop a bot's trading before the bot is stopped.
    pub fn halt(&self) -> Option<HaltFn> {
        self.halt
    }

    /// The plugin can place real orders.
    pub fn orders(&self) -> Option<super::orders::Hooks> {
        self.orders
    }

    /// The plugin can save and load a bot's state.
    pub fn state(&self) -> Option<super::state::StateHooks> {
        self.state
    }

    /// Gives the next machine built on this thread its starting capital.
    pub fn capital(&self, capital: f64) {
        if let Some(f) = self.capital {
            unsafe { f(capital) };
        }
    }

    /// Turns a running machine's kill switch on or off in its runtime, so a stopped bot doesn't
    /// even reach the host. `false` if the plugin can't.
    ///
    /// # Safety
    /// `machine` must be a live machine of this plugin.
    pub unsafe fn set_stopped(&self, machine: *mut c_void, stopped: bool) -> bool {
        let Some(f) = self.set_stopped else { return false };
        f(machine, stopped as c_int);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ezt_inference::engine::{ANSWERED, FAILED};
    use serde_json::json;

    fn host(dir: &Path) -> (AiHost, Arc<DbInference>) {
        let url = format!("sqlite://{}/ez.db", dir.display());
        let cfg = DbConfig::from_url(&url).unwrap().normalized().unwrap();
        let db = Arc::new(DbInference::new(com::db::open(&cfg).unwrap(), None, url, "no key".into()));
        let registry = Arc::new(Registry::new(db.clone(), db.clone(), Arc::new(|_: &str| None)));
        (AiHost::new(registry, Some(db.clone())), db)
    }

    #[test]
    fn a_bot_gets_the_days_of_its_calendar() {
        let days = |hours: &str| trading_days(&BotOptions { calendar: Some(json!({ "time_zone": "UTC", "hours": [hours] }).to_string()), ..Default::default() });
        let table = days("24 hours").unwrap().into_string().unwrap();
        // from a month ago, so that a bot that is behind still has them, to some years ahead
        assert!((1850..1900).contains(&table.lines().count()), "{}", table.lines().count());
        assert!(days("nine to five").is_none());
        assert!(trading_days(&BotOptions::default()).is_none());
    }

    #[test]
    fn each_bot_has_its_own_kill_switch_and_its_calls_are_saved() {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, db) = host(dir.path());
        assert!(host.describe().contains("none set up yet"));
        let a = host.for_run(1, &BotOptions::default());
        let b = host.for_run(2, &BotOptions { ai_stopped: true, ..Default::default() });

        // No connection is set up: the call fails (the strategy uses its fallback) and the failure is saved.
        let (st, why) = a.answer("", "mood?");
        assert_eq!(st, FAILED);
        assert!(why.contains("no default AI connection"), "{why}");
        let (st, why) = b.answer("", "mood?");
        assert_eq!(st, FAILED);
        assert!(why.contains("kill switch"), "{why}");
        b.set_stopped(false);
        assert!(!b.answer("", "mood?").1.contains("kill switch"));
        a.set_stopped(true);
        assert!(a.answer("", "mood?").1.contains("kill switch"));

        assert_eq!(db.answers("bot 1").calls().unwrap().len(), 2);
        assert_eq!(db.answers("bot 2").calls().unwrap().len(), 2);
        assert!(db.answers("bot 2").calls().unwrap()[0].error.as_deref().unwrap().contains("kill switch"));

        host.retire(a);
        assert_eq!(host.retired.len(), 1);
    }

    #[test]
    fn a_connection_in_the_database_answers_a_bot() {
        let dir = tempfile::tempdir().unwrap();
        let (host, db) = host(dir.path());
        // A local model server stand-in that always answers "buy".
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for s in server.incoming().take(1) {
                let mut s = s.unwrap();
                let mut buf = vec![0u8; 65536];
                let _ = s.read(&mut buf);
                let body = json!({"message": {"content": "buy"}, "prompt_eval_count": 3, "eval_count": 1}).to_string();
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            }
        });
        let reg = Registry::new(db.clone(), db.clone(), Arc::new(|_: &str| None));
        reg.import(&serde_json::from_str(include_str!("../../../../examples/inference-providers/ollama.json")).unwrap()).unwrap();
        reg.import(&json!({"name": "local", "provider": "ollama", "model": "m", "base_url": format!("http://{addr}"), "default": true})).unwrap();
        assert!(host.describe().contains("local"));
        let bot = host.for_run(9, &BotOptions::default());
        assert_eq!(bot.answer("", "mood?"), (ANSWERED, "buy".into()));
        let calls = db.answers("bot 9").calls().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].answer.as_deref(), Some("buy"));
    }
}
