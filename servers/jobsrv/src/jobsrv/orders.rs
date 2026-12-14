//! Real orders for brokered bots, placed through the order server (`ordersrv`).
//!
//! The bot's runtime calls [`place`] on its own thread; the order server says what traded, and
//! only that goes on the bot's account. An order that fills later is applied by a background
//! thread. What keeps a bot from trading twice:
//!
//! * Its orders are numbered, and the order server sends each number once.
//! * The record of which orders the bot's saved state includes is written with that state. After
//!   a restart, a trade the state doesn't include is replayed: the bot's next order like it gets
//!   that trade instead of sending a new one (if none does, it goes on the account as it is).
//! * While the state can't be saved, the bot orders nothing.
//! * Another job server taking charge of the bot shuts this one out.

use com::net::RunId;
use com::orders::{OrderClient, OrderRep, OrderReq, OrderView};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// The record kind of a bot's orders, named by its number.
pub const KIND: &str = "bot_orders";
/// How long the bot's thread waits for its order to fill (well inside the time limit of a wake).
const WAIT_MS: u64 = 2000;
const POLL_EVERY: Duration = Duration::from_secs(1);

/// The runtime's `ezt_machine_fill`.
pub type MachineFillFn = unsafe extern "C" fn(machine: *mut c_void, sym: *const c_char, shares: f64, price: f64);
/// The runtime's `ezt_next_brokered`.
pub type NextBrokeredFn = unsafe extern "C" fn(brokered: c_int);
/// The runtime's `ezt_next_replay`.
pub type NextReplayFn = unsafe extern "C" fn(id: u64, sym: *const c_char, shares: f64, price: f64);
/// The runtime's `ezt_machine_replay`.
pub type MachineReplayFn = unsafe extern "C" fn(machine: *mut c_void, id: u64, sym: *const c_char, shares: f64, price: f64);
type ReplayedFn = unsafe extern "C" fn(ctx: *mut c_void, run: u32, id: u64);
/// The runtime's `ezt_set_replayed_hook`.
pub type SetReplayedFn = unsafe extern "C" fn(f: Option<ReplayedFn>, ctx: *mut c_void);
type OrderFn = unsafe extern "C" fn(*mut c_void, u32, *const c_char, c_int, f64, f64, *mut f64, *mut f64) -> c_int;
/// The runtime's `ezt_set_order_hook`.
pub type SetOrderFn = unsafe extern "C" fn(f: Option<OrderFn>, ctx: *mut c_void);

/// A plugin's runtime can place real orders (plugins built before this can't).
#[derive(Clone, Copy)]
pub struct Hooks {
    pub next_brokered: NextBrokeredFn,
    pub next_replay: NextReplayFn,
    pub fill: MachineFillFn,
    pub replay: MachineReplayFn,
}

/// What of an order is on the bot's account: the shares, and what they cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Seen {
    qty: f64,
    value: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Saved {
    seen: BTreeMap<u64, Seen>,
}

/// A trade waiting for the bot to order it again.
struct Replaying {
    seen: Seen,
    symbol: String,
    shares: f64,
    price: f64,
}

struct Bot {
    epoch: u64,
    next_seq: u64,
    /// What has been put on the account so far (saved or not).
    seen: BTreeMap<u64, Seen>,
    /// What the saved state includes.
    saved: Saved,
    /// Trades waiting for the bot to order them again, by order number.
    replaying: BTreeMap<u64, Replaying>,
    /// Orders that may still fill.
    open: BTreeSet<u64>,
    /// Orders from before the restart still open then: what fills of them is replayed.
    owed: BTreeSet<u64>,
    /// Being placed right now: the background thread leaves them alone.
    placing: BTreeSet<u64>,
    /// The state could not be saved.
    unsaved: bool,
    /// Another job server has taken the bot over.
    stale: bool,
    hooks: Hooks,
}

struct Handle {
    bot: Mutex<Bot>,
    /// Held while the running machine is used from outside its own threads.
    machine: Mutex<Option<usize>>,
}

impl Handle {
    fn lock(&self) -> MutexGuard<'_, Bot> {
        self.bot.lock().unwrap_or_else(|p| p.into_inner())
    }
}

static CLIENT: OnceLock<OrderClient> = OnceLock::new();

fn bots() -> MutexGuard<'static, HashMap<u32, Arc<Handle>>> {
    static BOTS: OnceLock<Mutex<HashMap<u32, Arc<Handle>>>> = OnceLock::new();
    BOTS.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner())
}

fn bot(run: u32) -> Option<Arc<Handle>> {
    bots().get(&run).cloned()
}

thread_local! {
    /// Changes to what a saved state includes, made on this thread and not yet saved.
    static PENDING: RefCell<Vec<(u32, u64, Seen)>> = const { RefCell::new(Vec::new()) };
}

fn pending(run: u32, seq: u64, seen: Seen) {
    PENDING.with(|p| p.borrow_mut().push((run, seq, seen)));
}

/// Where orders go. Without this no bot can be given a brokerage account.
pub fn connect(addr: &str, token: &str) {
    if CLIENT.set(OrderClient::new(addr, token)).is_ok() {
        std::thread::spawn(|| loop {
            std::thread::sleep(POLL_EVERY);
            poll();
        });
    }
}

pub fn available() -> bool {
    CLIENT.get().is_some()
}

fn call(req: OrderReq) -> Result<OrderRep, String> {
    let client = CLIENT.get().ok_or("this job server has no order server (start it with --ordersrv)")?;
    client.call(req).map_err(|e| format!("the order server at {} can't be reached: {e}", client.addr()))
}

fn note(run: u32, text: &str) {
    println!("Bot {run}: {text}");
    super::logs::note(run, text);
}

fn signed(buy: bool, x: f64) -> f64 {
    if buy {
        x
    } else {
        -x
    }
}

/// The part of `order` that is not on the account yet, as (shares, price), and counts it in.
fn unseen(seen: &mut Seen, order: &OrderView) -> Option<(f64, f64)> {
    let qty = order.filled - seen.qty;
    if qty <= 1e-9 {
        return None;
    }
    let value = order.price * order.filled;
    let price = if seen.qty <= 1e-9 { order.price } else { (value - seen.value) / qty };
    *seen = Seen { qty: order.filled, value };
    Some((qty, price))
}

/// Takes charge of a brokered bot before its machine is built. `saved` is the record written
/// with its saved state. The trades the state does not have are handed to the runtime.
pub fn attach(run: RunId, user: u32, connection: &str, fresh: bool, saved: Option<Value>, hooks: Hooks) -> Result<(), String> {
    let saved: Saved = match saved {
        Some(v) if !fresh => serde_json::from_value(v).map_err(|e| format!("the record of its orders is damaged: {e}"))?,
        _ => Saved::default(),
    };
    let holder = format!("job server {}", std::process::id());
    let reply = call(OrderReq::Attach { run, user, connection: connection.to_owned(), fresh, holder })?;
    let (epoch, next_seq, orders) = match reply {
        OrderRep::Attached { epoch, next_seq, orders } => (epoch, next_seq, orders),
        OrderRep::Refused { why } | OrderRep::Error { why } => return Err(why),
        other => return Err(format!("the order server answered {other:?}")),
    };
    let mut b = Bot {
        epoch,
        next_seq,
        seen: saved.seen.clone(),
        saved,
        replaying: BTreeMap::new(),
        open: BTreeSet::new(),
        owed: BTreeSet::new(),
        placing: BTreeSet::new(),
        unsaved: false,
        stale: false,
        hooks,
    };
    for o in &orders {
        if !o.done() {
            b.open.insert(o.seq);
            if !b.saved.seen.contains_key(&o.seq) {
                b.owed.insert(o.seq);
            }
        }
        let mut seen = b.seen.get(&o.seq).copied().unwrap_or_default();
        if let (Some((qty, price)), Ok(sym)) = (unseen(&mut seen, o), CString::new(o.symbol.as_str())) {
            b.seen.insert(o.seq, seen);
            b.replaying.insert(o.seq, Replaying { seen, symbol: o.symbol.clone(), shares: signed(o.buy, qty), price });
            unsafe { (hooks.next_replay)(o.seq, sym.as_ptr(), signed(o.buy, qty), price) };
            note(run, &format!("order {} ({} {} {}) traded after the bot's state was saved", o.seq, if o.buy { "buy" } else { "sell" }, qty, o.symbol));
        }
    }
    bots().insert(run, Arc::new(Handle { bot: Mutex::new(b), machine: Mutex::new(None) }));
    Ok(())
}

/// The runtime's hook: a replayed trade is on the account.
///
/// # Safety
/// Called by the runtime.
pub unsafe extern "C" fn replayed(_ctx: *mut c_void, run: u32, seq: u64) {
    let Some(h) = bot(run) else { return };
    let replayed = h.lock().replaying.remove(&seq);
    if let Some(r) = replayed {
        note(run, &format!("the trade of order {seq} is on the account; it was not sent again"));
        pending(run, seq, r.seen);
    }
}

/// The machine is built: late fills can reach it.
pub fn watch(run: u32, machine: *mut c_void) {
    if let Some(h) = bot(run) {
        *h.machine.lock().unwrap_or_else(|p| p.into_inner()) = Some(machine as usize);
    }
}

/// The runtime's order hook. Runs on the bot's thread; returns as `sml::place_order` does.
///
/// # Safety
/// `sym` must be a NUL-terminated string, `filled` and `price` valid to write.
pub unsafe extern "C" fn place(_ctx: *mut c_void, run: u32, sym: *const c_char, buy: c_int, wanted: f64, allowed: f64, filled: *mut f64, price: *mut f64) -> c_int {
    const TRADED: c_int = 1;
    const NOTHING: c_int = 0;
    if sym.is_null() || filled.is_null() || price.is_null() {
        return NOTHING;
    }
    let symbol = CStr::from_ptr(sym).to_string_lossy().into_owned();
    let buy = buy != 0;
    let side = if buy { "buy" } else { "sell" };
    let Some(h) = bot(run) else { return NOTHING };
    let (epoch, seq, qty, applied) = {
        let mut b = h.lock();
        if b.stale {
            return NOTHING;
        }
        if b.unsaved {
            note(run, &format!("not ordering ({side} {wanted} {symbol}): the bot's state can't be saved"));
            return NOTHING;
        }
        let qty = wanted.min(allowed);
        if !(qty > 0.0) {
            return NOTHING;
        }
        let seq = b.next_seq;
        b.next_seq += 1;
        b.placing.insert(seq);
        (b.epoch, seq, qty, b.seen.values().map(|s| s.qty).sum::<f64>())
    };
    let reply = call(OrderReq::Place { run, epoch, seq, symbol: symbol.clone(), buy, qty, applied, wait_ms: WAIT_MS });
    let mut b = h.lock();
    b.placing.remove(&seq);
    match reply {
        Ok(OrderRep::Order { order }) => {
            if !order.done() {
                b.open.insert(seq);
                note(run, &format!("{side} {qty} {symbol}: {} at the brokerage", order.state));
            } else if order.state != "filled" {
                note(run, &format!("{side} {qty} {symbol} was {}: {}", order.state, order.message));
            }
            let mut seen = b.seen.get(&seq).copied().unwrap_or_default();
            let new = unseen(&mut seen, &order);
            b.seen.insert(seq, seen);
            pending(run, seq, seen);
            match new {
                Some((q, p)) => {
                    *filled = q;
                    *price = p;
                    TRADED
                }
                None => NOTHING,
            }
        }
        Ok(OrderRep::Refused { why }) => {
            note(run, &format!("{side} {qty} {symbol} was not sent: {why}"));
            NOTHING
        }
        Ok(OrderRep::Stale) => {
            b.stale = true;
            note(run, "another job server has taken this bot over: it orders nothing more here");
            NOTHING
        }
        Ok(other) => {
            note(run, &format!("{side} {qty} {symbol}: the order server answered {other:?}"));
            b.open.insert(seq);
            NOTHING
        }
        Err(e) => {
            // It may have got there: ask until we know.
            note(run, &format!("{side} {qty} {symbol}: {e}; asking what became of it"));
            b.open.insert(seq);
            NOTHING
        }
    }
}

/// Applies the fills of orders that were still open.
pub fn poll() {
    let all: Vec<(u32, Arc<Handle>)> = bots().iter().map(|(r, h)| (*r, h.clone())).collect();
    for (run, h) in all {
        let (epoch, from_seq) = {
            let b = h.lock();
            match b.open.first() {
                Some(first) if !b.stale => (b.epoch, *first),
                _ => continue,
            }
        };
        match call(OrderReq::Orders { run, epoch, from_seq }) {
            Ok(OrderRep::Orders { orders }) => apply(run, &h, &orders),
            Ok(OrderRep::Stale) => h.lock().stale = true,
            Ok(other) => eprintln!("Bot {run}: the order server answered {other:?}"),
            Err(e) => eprintln!("Bot {run}: {e}"),
        }
    }
}

fn apply(run: u32, h: &Handle, orders: &[OrderView]) {
    let machine = h.machine.lock().unwrap_or_else(|p| p.into_inner());
    let Some(machine) = *machine else { return };
    for o in orders {
        let (late, replay, hooks) = {
            let mut b = h.lock();
            if !b.open.contains(&o.seq) || b.placing.contains(&o.seq) {
                continue;
            }
            let mut seen = b.seen.get(&o.seq).copied().unwrap_or_default();
            let late = unseen(&mut seen, o);
            let replay = b.owed.contains(&o.seq);
            if late.is_some() {
                if replay {
                    b.seen.insert(o.seq, seen);
                    let (qty, price) = late.unwrap_or_default();
                    b.replaying.insert(o.seq, Replaying { seen, symbol: o.symbol.clone(), shares: signed(o.buy, qty), price });
                } else {
                    pending(run, o.seq, seen);
                }
            }
            if o.done() {
                b.open.remove(&o.seq);
                b.owed.remove(&o.seq);
                if o.state != "filled" {
                    note(run, &format!("order {} for {} was {}: {}", o.seq, o.symbol, o.state, o.message));
                }
            }
            (late.map(|l| (l, seen)), replay, b.hooks)
        };
        let (Some(((qty, price), seen)), Ok(sym)) = (late, CString::new(o.symbol.as_str())) else { continue };
        let machine = machine as *mut c_void;
        unsafe {
            if replay {
                (hooks.replay)(machine, o.seq, sym.as_ptr(), signed(o.buy, qty), price)
            } else {
                // Puts it on the account and saves the state, which takes what is pending above.
                (hooks.fill)(machine, sym.as_ptr(), signed(o.buy, qty), price)
            }
        }
        if !replay {
            // Only now: until the account has it, an order decided without it is refused.
            h.lock().seen.insert(o.seq, seen);
        }
    }
}

/// Called on the thread that saves bot `run`'s state: the record to write with the state, taking
/// in what happened on this thread. `None` for a bot without real orders.
pub fn with_state(run: u32) -> Option<Value> {
    let h = bot(run)?;
    let changes: Vec<(u64, Seen)> = PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let (mine, others): (Vec<_>, Vec<_>) = p.drain(..).partition(|(r, _, _)| *r == run);
        *p = others;
        mine.into_iter().map(|(_, seq, seen)| (seq, seen)).collect()
    });
    let mut b = h.lock();
    b.saved.seen.extend(changes);
    serde_json::to_value(&b.saved).ok()
}

/// The record as it stands, for a save that no wake of the bot is behind.
pub fn record(run: u32) -> Option<Value> {
    serde_json::to_value(&bot(run)?.lock().saved).ok()
}

/// Whether the latest save of the bot's state failed: it orders nothing until one works.
pub fn set_unsaved(run: u32, unsaved: bool) {
    if let Some(h) = bot(run) {
        h.lock().unsaved = unsaved;
    }
}

pub fn is_unsaved(run: u32) -> bool {
    bot(run).is_some_and(|h| h.lock().unsaved)
}

/// The bot is being stopped for good: cancel its working orders and take in what did fill.
/// Call after it has been halted, while its machine is still there.
pub fn close(run: u32) {
    let Some(h) = bot(run) else { return };
    let epoch = h.lock().epoch;
    match call(OrderReq::Detach { run, epoch }) {
        Ok(OrderRep::Orders { orders }) => {
            {
                let mut b = h.lock();
                b.open = orders.iter().filter(|o| b.open.contains(&o.seq) || !b.seen.contains_key(&o.seq)).map(|o| o.seq).collect();
                b.placing.clear();
            }
            apply(run, &h, &orders);
            take_in_replays(run, &h);
            for o in orders.iter().filter(|o| !o.done()) {
                note(run, &format!("order {} for {} could not be cancelled and may still fill: check the account", o.seq, o.symbol));
            }
        }
        Ok(OrderRep::Stale) => {}
        Ok(other) => eprintln!("Bot {run}: the order server answered {other:?}"),
        Err(e) => eprintln!("Bot {run}: {e}; its working orders were not cancelled: check the account"),
    }
}

/// A bot being stopped won't order these again: they go on its account, so its history has them.
fn take_in_replays(run: u32, h: &Handle) {
    let machine = h.machine.lock().unwrap_or_else(|p| p.into_inner());
    let Some(machine) = *machine else { return };
    let (left, hooks) = {
        let mut b = h.lock();
        (std::mem::take(&mut b.replaying), b.hooks)
    };
    for (seq, r) in left {
        let Ok(sym) = CString::new(r.symbol) else { continue };
        pending(run, seq, r.seen);
        unsafe { (hooks.fill)(machine as *mut c_void, sym.as_ptr(), r.shares, r.price) };
    }
}

/// Stops following the bot (stopped, or about to be started again).
pub fn forget(run: u32) {
    let h = bots().remove(&run);
    if let Some(h) = h {
        *h.machine.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}
