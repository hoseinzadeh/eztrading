//! The order server: the one program that places bots' real orders.
//!
//! * Every order is written to the database **before** it is sent, under an id that is never
//!   reused. If it can't be written, it isn't sent.
//! * A request repeated with the same number is the same order: it is never sent twice.
//! * A job server takes charge of a bot with `Attach`; from then on every earlier holder of that
//!   bot is refused (a fencing token), so two copies of a bot can't both trade.
//! * A lost reply, or a restart half way, leaves an order `unknown`; it is asked about at the
//!   brokerage by its id until it is found, or is certainly not there.
//! * The limits of each connection, the kill switch and who may use which account are enforced
//!   here, outside the strategy and outside the job server.

use com::db::Store;
use com::orders::{OrderRep, OrderReq, OrderView};
use ezt_broker::{Broker, ConnectionSpec, Environment, Guarded, KillSwitch, Kind, Order, OrderRequest, OrderState, Side, Tif};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub mod serve;

/// The record kinds: one per bot, one per order, and the ledger's own id.
pub const BOT_KIND: &str = "order_bot";
pub const ORDER_KIND: &str = "order";
const LEDGER_KIND: &str = "order_ledger";
/// The longest a request waits for a fill. A wake that orders blocks this long at most, well
/// inside the job server's time limit for a wake.
const MAX_WAIT: Duration = Duration::from_secs(3);
/// An order the brokerage says it doesn't have is given up this long after it was sent: a
/// brokerage may list an order a little after accepting it.
pub const GIVE_UP_AFTER: Duration = Duration::from_secs(60);

pub type Resolve = Arc<dyn Fn(&ezt_broker::CredentialRef) -> Option<String> + Send + Sync>;

/// One brokerage account bots may trade on, and who may use it.
struct Account {
    spec: ConnectionSpec,
    users: Vec<u32>,
    /// Opened when first needed. One order at a time per account, so that the limits are checked
    /// against what is really there.
    broker: Mutex<Option<Guarded<Box<dyn Broker>>>>,
    /// How often its unfinished orders are asked about, and when they last were.
    pace: Mutex<(Duration, Option<Instant>)>,
}

pub struct Config {
    accounts: HashMap<String, Arc<Account>>,
}

impl Config {
    /// `{"mappings": {name: mapping}, "connections": [{..a connection.., "users": [1]}]}`.
    /// A live (real money) connection is refused unless `allow_live`.
    pub fn parse(text: &str, allow_live: bool) -> Result<Config, String> {
        let doc: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
        let mappings = doc.get("mappings").cloned().unwrap_or_else(|| json!({}));
        let load = |name: &str| mappings.get(name).cloned().ok_or_else(|| "not in `mappings`".to_string());
        let mut accounts = HashMap::new();
        for entry in doc.get("connections").and_then(Value::as_array).ok_or("`connections` must be a list")? {
            let mut entry = entry.clone();
            let users = entry.as_object_mut().and_then(|o| o.remove("users")).ok_or("every connection needs `users`: who may trade on it")?;
            let users: Vec<u32> = serde_json::from_value(users).map_err(|e| format!("`users`: {e}"))?;
            let spec = ConnectionSpec::load(&entry, &load)?;
            if spec.environment() == Environment::Live {
                if !allow_live {
                    return Err(format!("`{}` trades real money: start with --allow-live to permit that", spec.name()));
                }
                spec.limits().complete_for_live().map_err(|e| format!("`{}`: {e}", spec.name()))?;
            }
            let name = spec.name().to_owned();
            if accounts.insert(name.clone(), Arc::new(Account { spec, users, broker: Mutex::new(None), pace: Mutex::new((Duration::ZERO, None)) })).is_some() {
                return Err(format!("two connections are called `{name}`"));
            }
        }
        Ok(Config { accounts })
    }

    pub fn describe(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .accounts
            .values()
            .map(|a| {
                let money = if a.spec.environment() == Environment::Live { "REAL MONEY" } else { "paper" };
                format!("{} ({money}, users {:?})", a.spec.name(), a.users)
            })
            .collect();
        out.sort();
        out
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Bot {
    /// Goes up with every attach: the fencing token.
    epoch: u64,
    /// Goes up with every new bot given this number.
    incarnation: u64,
    user: u32,
    connection: String,
}

/// An order as recorded.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub run: u32,
    pub incarnation: u64,
    pub user: u32,
    pub connection: String,
    pub client_id: String,
    pub broker_id: Option<String>,
    /// Unix seconds.
    pub created: u64,
    #[serde(flatten)]
    pub view: OrderView,
}

type Key = (u32, u64, u64);

struct Ledger {
    db: Box<dyn Store>,
    /// Starts every order id, so two platforms sharing a brokerage account can't collide.
    instance: String,
    bots: HashMap<u32, Bot>,
    orders: BTreeMap<Key, Record>,
    /// Changed since it was last written (the database was away).
    dirty: HashSet<Key>,
    /// Being sent right now: the reconciler leaves it alone.
    sending: HashSet<Key>,
}

impl Ledger {
    fn put(&mut self, kind: &str, name: &str, body: &Value) -> Result<(), String> {
        let mut tries = 0;
        loop {
            match self.db.config_put(kind, name, body, None) {
                Ok(_) => return Ok(()),
                Err(_) if tries < 2 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(50));
                    let _ = self.db.ping();
                }
                Err(e) => return Err(format!("the database can't be written: {e}")),
            }
        }
    }

    fn save_bot(&mut self, run: u32, bot: &Bot) -> Result<(), String> {
        let body = serde_json::to_value(bot).map_err(|e| e.to_string())?;
        self.put(BOT_KIND, &run.to_string(), &body)?;
        self.bots.insert(run, bot.clone());
        Ok(())
    }

    fn write(&mut self, key: Key) -> Result<(), String> {
        let Some(rec) = self.orders.get(&key) else { return Ok(()) };
        let body = serde_json::to_value(rec).map_err(|e| e.to_string())?;
        match self.put(ORDER_KIND, &format!("{}.{}.{}", key.0, key.1, key.2), &body) {
            Ok(()) => {
                self.dirty.remove(&key);
                Ok(())
            }
            Err(e) => {
                self.dirty.insert(key);
                Err(e)
            }
        }
    }

    fn of_bot(&self, run: u32, incarnation: u64, from_seq: u64) -> Vec<OrderView> {
        self.orders.range((run, incarnation, from_seq)..=(run, incarnation, u64::MAX)).map(|(_, r)| r.view.clone()).collect()
    }

    /// The bot behind `run`, if `epoch` still holds it.
    fn holder(&self, run: u32, epoch: u64) -> Result<Bot, OrderRep> {
        match self.bots.get(&run) {
            Some(b) if b.epoch == epoch => Ok(b.clone()),
            _ => Err(OrderRep::Stale),
        }
    }

    /// All that has filled of the bot's orders, bought and sold added up.
    fn filled(&self, run: u32, incarnation: u64) -> f64 {
        self.orders.range((run, incarnation, 0)..=(run, incarnation, u64::MAX)).fold(0.0, |a, (_, r)| a + r.view.filled)
    }

    /// What the bot holds of `symbol` through its own orders, less what it is already selling.
    fn free_to_sell(&self, run: u32, incarnation: u64, symbol: &str) -> f64 {
        self.orders
            .range((run, incarnation, 0)..=(run, incarnation, u64::MAX))
            .filter(|(_, r)| r.view.symbol == symbol)
            .map(|(_, r)| match (r.view.buy, r.view.done()) {
                (true, _) => r.view.filled,
                (false, true) => -r.view.filled,
                (false, false) => -r.view.qty,
            })
            .fold(0.0, |a, b| a + b)
    }
}

/// Takes in what the brokerage says about an order. What has filled never goes down.
fn apply(view: &mut OrderView, o: &Order) {
    view.filled = o.filled_qty.max(view.filled);
    if o.avg_price > 0.0 {
        view.price = o.avg_price;
    }
    view.state = match o.state {
        OrderState::Open | OrderState::PartiallyFilled => "working",
        OrderState::Filled => "filled",
        OrderState::Rejected => "rejected",
        OrderState::Canceled | OrderState::Expired => "canceled",
    }
    .into();
    view.message = o.message.clone();
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn refused(why: impl Into<String>) -> OrderRep {
    OrderRep::Refused { why: why.into() }
}

pub struct Service {
    config: Config,
    ledger: Mutex<Ledger>,
    /// An order's record changed.
    changed: Condvar,
    resolve: Resolve,
    kill: KillSwitch,
    /// While this file exists nothing is bought.
    halt_file: Option<PathBuf>,
    give_up_after: Duration,
}

impl Service {
    /// Reads the ledger back from the database.
    pub fn open(config: Config, mut db: Box<dyn Store>, resolve: Resolve, halt_file: Option<&Path>) -> Result<Service, String> {
        let read = |e| format!("could not read the order ledger: {e}");
        let instance = match db.config_get(LEDGER_KIND, "instance").map_err(read)? {
            Some(r) => r.body.as_str().ok_or("the ledger's id is damaged")?.to_owned(),
            None => {
                let seed = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()) ^ u128::from(std::process::id()) << 64;
                let id = format!("{:08x}", (seed as u64 ^ (seed >> 64) as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32);
                db.config_put(LEDGER_KIND, "instance", &json!(id), None).map_err(|e| format!("could not start the order ledger: {e}"))?;
                id
            }
        };
        let mut bots = HashMap::new();
        for r in db.config_list(Some(BOT_KIND)).map_err(read)? {
            // A record that can't be read must not be taken for no record: orders could repeat.
            let run = r.name.parse().map_err(|_| format!("the ledger's bot `{}` is damaged", r.name))?;
            bots.insert(run, serde_json::from_value(r.body).map_err(|e| format!("the ledger's bot {run} is damaged: {e}"))?);
        }
        let mut orders = BTreeMap::new();
        for r in db.config_list(Some(ORDER_KIND)).map_err(read)? {
            let rec: Record = serde_json::from_value(r.body).map_err(|e| format!("the ledger's order {} is damaged: {e}", r.name))?;
            orders.insert((rec.run, rec.incarnation, rec.view.seq), rec);
        }
        Ok(Service {
            config,
            ledger: Mutex::new(Ledger { db, instance, bots, orders, dirty: HashSet::new(), sending: HashSet::new() }),
            changed: Condvar::new(),
            resolve,
            kill: KillSwitch::default(),
            halt_file: halt_file.map(Path::to_owned),
            give_up_after: GIVE_UP_AFTER,
        })
    }

    /// For tests: how soon an order the brokerage doesn't have is given up.
    pub fn give_up_after(mut self, d: Duration) -> Self {
        self.give_up_after = d;
        self
    }

    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn with_broker<T>(&self, connection: &str, f: impl FnOnce(&mut Guarded<Box<dyn Broker>>) -> ezt_broker::Result<T>) -> ezt_broker::Result<T> {
        let account = self.config.accounts.get(connection).ok_or_else(|| ezt_broker::BrokerError::blocked(format!("there is no connection `{connection}`")))?;
        let mut slot = account.broker.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            let broker = account.spec.connect(&*self.resolve)?;
            let mut guarded = Guarded::new(broker, account.spec.limits().clone(), self.kill.clone()).map_err(ezt_broker::BrokerError::blocked)?;
            account.pace.lock().unwrap_or_else(|p| p.into_inner()).0 = guarded.share_reads();
            *slot = Some(guarded);
        }
        let guarded = slot.as_mut().expect("just opened");
        let out = f(guarded);
        for note in guarded.drain_notes() {
            println!("{connection}: {note}");
        }
        out
    }

    pub fn handle(&self, req: OrderReq) -> OrderRep {
        match self.halt_file.as_deref() {
            Some(f) if f.exists() => self.kill.trip(),
            _ => self.kill.reset(),
        }
        match req {
            OrderReq::Attach { run, user, connection, fresh, holder } => self.attach(run, user, connection, fresh, &holder),
            OrderReq::Place { run, epoch, seq, symbol, buy, qty, applied, wait_ms } => {
                self.place(run, epoch, seq, symbol, buy, qty, applied, Duration::from_millis(wait_ms).min(MAX_WAIT))
            }
            OrderReq::Orders { run, epoch, from_seq } => {
                let ledger = self.ledger();
                match ledger.holder(run, epoch) {
                    Ok(bot) => OrderRep::Orders { orders: ledger.of_bot(run, bot.incarnation, from_seq) },
                    Err(e) => e,
                }
            }
            OrderReq::Detach { run, epoch } => self.detach(run, epoch),
        }
    }

    fn attach(&self, run: u32, user: u32, connection: String, fresh: bool, holder: &str) -> OrderRep {
        let Some(account) = self.config.accounts.get(&connection) else {
            return refused(format!("the order server has no connection `{connection}`"));
        };
        if !account.users.contains(&user) {
            return refused(format!("user {user} may not trade on `{connection}`"));
        }
        let mut ledger = self.ledger();
        let old = ledger.bots.get(&run).cloned();
        if let (Some(b), false) = (&old, fresh) {
            if b.connection != connection || b.user != user {
                return refused(format!("bot {run} is recorded with another account"));
            }
        }
        let epoch = old.as_ref().map_or(0, |b| b.epoch) + 1;
        let incarnation = old.as_ref().map_or(0, |b| b.incarnation) + u64::from(fresh || old.is_none());
        let bot = Bot { epoch, incarnation, user, connection };
        if let Err(e) = ledger.save_bot(run, &bot) {
            return OrderRep::Error { why: e };
        }
        let orders = ledger.of_bot(run, incarnation, 0);
        let next_seq = orders.iter().map(|o| o.seq + 1).max().unwrap_or(0);
        println!("bot {run} of user {user} trades on `{}`, held by {holder} (turn {epoch})", bot.connection);
        OrderRep::Attached { epoch, next_seq, orders }
    }

    #[allow(clippy::too_many_arguments)]
    fn place(&self, run: u32, epoch: u64, seq: u64, symbol: String, buy: bool, qty: f64, applied: f64, wait: Duration) -> OrderRep {
        if !(qty.is_finite() && qty > 0.0) || symbol.is_empty() || symbol.len() > 32 || !symbol.chars().all(|c| c.is_ascii_alphanumeric() || ".-/".contains(c)) {
            return refused("an order needs a symbol and a positive quantity");
        }
        // Checked and recorded in one step, so two requests can't both pass the checks.
        let (key, connection, request) = {
            let mut ledger = self.ledger();
            let bot = match ledger.holder(run, epoch) {
                Ok(b) => b,
                Err(e) => return e,
            };
            let key = (run, bot.incarnation, seq);
            if let Some(r) = ledger.orders.get(&key) {
                return if r.view.symbol == symbol && r.view.buy == buy {
                    OrderRep::Order { order: r.view.clone() }
                } else {
                    refused(format!("order number {seq} was already used for another order"))
                };
            }
            let working = ledger.orders.range((run, bot.incarnation, 0)..=(run, bot.incarnation, u64::MAX)).find(|(_, r)| r.view.symbol == symbol && !r.view.done());
            if let Some((_, r)) = working {
                return refused(format!("an order for {symbol} is already {} (number {})", r.view.state, r.view.seq));
            }
            // A fill the bot hasn't been told of yet would make it order the same thing again.
            if ledger.filled(run, bot.incarnation) > applied + 1e-6 {
                return refused("an earlier order's fill has not reached the bot yet");
            }
            // Selling what the bot holds is always allowed, whatever else is wrong.
            if buy && self.kill.is_tripped() {
                return refused("the kill switch is on (buying is stopped; selling still works)");
            }
            if !buy {
                let free = ledger.free_to_sell(run, bot.incarnation, &symbol);
                if qty > free + 1e-9 {
                    return refused(format!("the bot holds {free} {symbol} to sell, not {qty}"));
                }
            }
            let client_id = format!("ez{}-{run}-{}-{seq}", ledger.instance, bot.incarnation);
            let view = OrderView { seq, symbol: symbol.clone(), buy, qty, filled: 0.0, price: 0.0, state: "sending".into(), message: String::new() };
            let rec = Record { run, incarnation: bot.incarnation, user: bot.user, connection: bot.connection.clone(), client_id: client_id.clone(), broker_id: None, created: now(), view };
            ledger.orders.insert(key, rec);
            if let Err(e) = ledger.write(key) {
                // Not recorded, so not sent.
                ledger.orders.remove(&key);
                ledger.dirty.remove(&key);
                return refused(e);
            }
            ledger.sending.insert(key);
            let side = if buy { Side::Buy } else { Side::Sell };
            (key, bot.connection, OrderRequest { symbol, side, qty, kind: Kind::Market, tif: Tif::Day, client_id })
        };

        let started = Instant::now();
        // The id was made for this request and recorded just now, so it was never sent.
        let result = self.with_broker(&connection, |b| b.place_new_order(&request));

        let mut ledger = self.ledger();
        ledger.sending.remove(&key);
        let Some(rec) = ledger.orders.get_mut(&key) else { return refused("the order's record is gone") };
        match result {
            Ok(o) => {
                rec.broker_id = Some(o.id.clone());
                apply(&mut rec.view, &o);
            }
            Err(e) if e.kind == ezt_broker::ErrorKind::Unavailable => {
                rec.view.state = "unknown".into();
                rec.view.message = e.message;
            }
            Err(e) => {
                rec.view.state = "rejected".into();
                rec.view.message = e.message;
            }
        }
        let view = rec.view.clone();
        println!("bot {run} order {seq}: {} {} {} is {} {}", if buy { "buy" } else { "sell" }, view.qty, view.symbol, view.state, view.message);
        if let Err(e) = ledger.write(key) {
            // It happened all the same; it is written when the database is back.
            eprintln!("bot {run} order {seq}: {e}");
        }
        // Give a market order a moment to fill, so the bot usually knows at once.
        // The reconciler asks, for all waiting orders together.
        let left = wait.saturating_sub(started.elapsed());
        let (ledger, _) = self.changed.wait_timeout_while(ledger, left, |l| l.orders.get(&key).is_some_and(|r| !r.view.done())).unwrap_or_else(|p| p.into_inner());
        OrderRep::Order { order: ledger.orders.get(&key).map_or(view, |r| r.view.clone()) }
    }

    fn detach(&self, run: u32, epoch: u64) -> OrderRep {
        let (incarnation, connection, working) = {
            let mut ledger = self.ledger();
            let mut bot = match ledger.holder(run, epoch) {
                Ok(b) => b,
                Err(e) => return e,
            };
            bot.epoch += 1;
            if let Err(e) = ledger.save_bot(run, &bot) {
                return OrderRep::Error { why: e };
            }
            let working: Vec<(Key, String)> = ledger
                .orders
                .range((run, bot.incarnation, 0)..=(run, bot.incarnation, u64::MAX))
                .filter(|(_, r)| !r.view.done())
                .filter_map(|(k, r)| r.broker_id.clone().map(|id| (*k, id)))
                .collect();
            (bot.incarnation, bot.connection, working)
        };
        for (key, id) in working {
            match self.with_broker(&connection, |b| b.cancel_order(&id)) {
                Ok(o) => self.update(key, &o),
                Err(e) => eprintln!("bot {run}: order {} could not be cancelled and may still fill: {e}", key.2),
            }
        }
        OrderRep::Orders { orders: self.ledger().of_bot(run, incarnation, 0) }
    }

    fn update(&self, key: Key, o: &Order) {
        let mut ledger = self.ledger();
        let Some(rec) = ledger.orders.get_mut(&key) else { return };
        let before = rec.view.clone();
        rec.broker_id = Some(o.id.clone());
        apply(&mut rec.view, o);
        if rec.view != before {
            println!("bot {} order {}: {} of {} {} filled, {}", key.0, key.2, rec.view.filled, rec.view.qty, rec.view.symbol, rec.view.state);
            if let Err(e) = ledger.write(key) {
                eprintln!("bot {} order {}: {e}", key.0, key.2);
            }
            self.changed.notify_all();
        }
    }

    /// Asks the brokerage about the orders that are not finished, and writes what could not be
    /// written before. Run a few times a second: each account is asked as often as its request
    /// limit allows, once for all its orders together.
    pub fn reconcile(&self) {
        let mut open: BTreeMap<String, Vec<(Key, Record)>> = BTreeMap::new();
        {
            let mut ledger = self.ledger();
            let dirty: Vec<Key> = ledger.dirty.iter().copied().collect();
            for key in dirty {
                let _ = ledger.write(key);
            }
            for (k, r) in ledger.orders.iter().filter(|(k, r)| !r.view.done() && !ledger.sending.contains(k)) {
                open.entry(r.connection.clone()).or_default().push((*k, r.clone()));
            }
        }
        for (connection, orders) in open {
            if let Some(account) = self.config.accounts.get(&connection) {
                let mut pace = account.pace.lock().unwrap_or_else(|p| p.into_inner());
                if pace.1.is_some_and(|last| last.elapsed() < pace.0) {
                    continue;
                }
                pace.1 = Some(Instant::now());
            }
            let listed = match self.with_broker(&connection, |b| b.listed_orders()) {
                Ok(l) => l,
                Err(e) if e.kind == ezt_broker::ErrorKind::Unsupported => Vec::new(),
                Err(e) => {
                    eprintln!("{connection}: {} orders are waiting: {e}", orders.len());
                    continue;
                }
            };
            let by_id: HashMap<&str, &Order> = listed.iter().map(|o| (o.id.as_str(), o)).collect();
            let by_client: HashMap<&str, &Order> = listed.iter().map(|o| (o.client_id.as_str(), o)).collect();
            for (key, rec) in orders {
                let seen = match &rec.broker_id {
                    Some(id) => by_id.get(id.as_str()),
                    None => by_client.get(rec.client_id.as_str()),
                };
                // One the list leaves out (from an earlier day, say) is asked about by itself.
                let found = match (seen, &rec.broker_id) {
                    (Some(o), _) => Ok(Some((*o).clone())),
                    (None, Some(id)) => self.with_broker(&connection, |b| b.order(id)).map(Some),
                    (None, None) => self.with_broker(&connection, |b| b.find_by_client_id(&rec.client_id)),
                };
                self.settle(key, &rec, found);
            }
        }
    }

    fn settle(&self, key: Key, rec: &Record, found: ezt_broker::Result<Option<Order>>) {
        match found {
            Ok(Some(o)) => self.update(key, &o),
            Ok(None) if now().saturating_sub(rec.created) >= self.give_up_after.as_secs() => {
                let mut ledger = self.ledger();
                if let Some(r) = ledger.orders.get_mut(&key) {
                    r.view.state = "rejected".into();
                    r.view.message = "it never reached the brokerage".into();
                    println!("bot {} order {}: never reached the brokerage", key.0, key.2);
                    let _ = ledger.write(key);
                    self.changed.notify_all();
                }
            }
            Ok(None) => {}
            Err(e) => eprintln!("bot {} order {}: {e}", key.0, key.2),
        }
    }
}
