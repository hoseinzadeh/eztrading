//! The order server against a stand-in brokerage: nothing here reaches a real one.

use com::db::{DbConfig, Store};
use com::orders::{OrderClient, OrderRep, OrderReq, OrderView};
use ezt_broker::fake::{FakeServer, Flavor};
use ordersrv::{serve, Config, Resolve, Service};
use serde_json::{json, Value};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

struct Setup {
    broker: FakeServer,
    dir: tempfile::TempDir,
    limits: Value,
    environment: &'static str,
    per_minute: Value,
}

impl Setup {
    fn new() -> Setup {
        let broker = FakeServer::start(Flavor::Alpaca, "key", "acct", 100_000.0);
        broker.price("AAPL", 10.0);
        broker.price("MSFT", 20.0);
        Setup { broker, dir: tempfile::tempdir().unwrap(), limits: json!({}), environment: "paper", per_minute: Value::Null }
    }

    fn config(&self, allow_live: bool) -> Result<Config, String> {
        let file: Value = serde_json::from_str(include_str!("../../../examples/brokers/alpaca.json")).unwrap();
        let mut mapping = file["configs"].as_array().unwrap().iter().find(|r| r["kind"] == "broker_mapping").unwrap()["body"].clone();
        if !self.per_minute.is_null() {
            mapping["environments"]["paper"]["per_minute"] = self.per_minute.clone();
        }
        let mut connection = json!({
            "name": "test", "mapping": "alpaca", "environment": self.environment, "users": [1],
            "credentials": {"key_id": "K", "secret_key": "S"}, "limits": self.limits,
        });
        if self.environment == "paper" {
            connection["base_url"] = self.broker.url().into();
        }
        Config::parse(&json!({"mappings": {"alpaca": mapping}, "connections": [connection]}).to_string(), allow_live)
    }

    fn db(&self) -> Box<dyn Store> {
        let url = format!("sqlite://{}/ez.db", self.dir.path().display());
        com::db::open(&DbConfig::from_url(&url).unwrap().normalized().unwrap()).unwrap()
    }

    fn service(&self) -> Service {
        let resolve: Resolve = Arc::new(|_| Some("key".into()));
        let halt = self.dir.path().join("halt");
        Service::open(self.config(false).unwrap(), self.db(), resolve, Some(&halt)).unwrap()
    }

    fn held(&self, symbol: &str) -> f64 {
        self.broker.positions().iter().filter(|p| p.symbol == symbol).map(|p| p.qty).sum()
    }

    fn orders_sent(&self) -> usize {
        self.broker.requests().iter().filter(|r| *r == "POST /v2/orders").count()
    }
}

fn attach(s: &Service, run: u32, fresh: bool) -> (u64, u64, Vec<OrderView>) {
    match s.handle(OrderReq::Attach { run, user: 1, connection: "test".into(), fresh, holder: "test".into() }) {
        OrderRep::Attached { epoch, next_seq, orders } => (epoch, next_seq, orders),
        other => panic!("{other:?}"),
    }
}

fn place(s: &Service, run: u32, epoch: u64, seq: u64, symbol: &str, buy: bool, qty: f64) -> OrderRep {
    // as a job server that has been told of every fill
    let applied = match s.handle(OrderReq::Orders { run, epoch, from_seq: 0 }) {
        OrderRep::Orders { orders } => orders.iter().map(|o| o.filled).sum(),
        _ => 0.0,
    };
    s.handle(OrderReq::Place { run, epoch, seq, symbol: symbol.into(), buy, qty, applied, wait_ms: 500 })
}

fn order(r: OrderRep) -> OrderView {
    match r {
        OrderRep::Order { order } => order,
        other => panic!("{other:?}"),
    }
}

fn why(r: OrderRep) -> String {
    match r {
        OrderRep::Refused { why } => why,
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_order_sent_twice_is_placed_once() {
    let t = Setup::new();
    let s = t.service();
    let (epoch, next, _) = attach(&s, 7, true);
    assert_eq!(next, 0);
    let first = order(place(&s, 7, epoch, 0, "AAPL", true, 5.0));
    assert_eq!((first.state.as_str(), first.filled, first.price), ("filled", 5.0, 10.0));
    assert_eq!(order(place(&s, 7, epoch, 0, "AAPL", true, 5.0)), first);
    assert_eq!((t.orders_sent(), t.held("AAPL")), (1, 5.0));
    assert!(why(place(&s, 7, epoch, 0, "MSFT", true, 1.0)).contains("already used"));
}

#[test]
fn only_the_latest_holder_of_a_bot_may_trade_for_it() {
    let t = Setup::new();
    let s = t.service();
    let (old, ..) = attach(&s, 7, true);
    order(place(&s, 7, old, 0, "AAPL", true, 5.0));
    let (new, next, orders) = attach(&s, 7, false);
    assert!(new > old);
    assert_eq!((next, orders.len()), (1, 1));
    assert_eq!(place(&s, 7, old, 1, "AAPL", true, 5.0), OrderRep::Stale);
    assert_eq!(s.handle(OrderReq::Detach { run: 7, epoch: old }), OrderRep::Stale);
    order(place(&s, 7, new, 1, "AAPL", true, 1.0));
    assert_eq!(t.held("AAPL"), 6.0);
    // a new bot that is given the same number starts its own orders
    let (_, next, orders) = attach(&s, 7, true);
    assert_eq!((next, orders.len()), (0, 0));
}

#[test]
fn a_lost_reply_is_followed_up_and_never_sent_again() {
    let t = Setup::new();
    let s = t.service();
    let (epoch, ..) = attach(&s, 1, true);
    t.broker.lose_next_reply();
    let o = order(place(&s, 1, epoch, 0, "AAPL", true, 3.0));
    // the adapter finds it by its id at once, or the reconciler does
    s.reconcile();
    let o = order(place(&s, 1, epoch, o.seq, "AAPL", true, 3.0));
    assert_eq!((o.state.as_str(), o.filled), ("filled", 3.0));
    assert_eq!((t.orders_sent(), t.held("AAPL")), (1, 3.0));
}

#[test]
fn while_an_order_may_exist_no_other_is_sent_and_a_restart_finds_it() {
    let t = Setup::new();
    let s = t.service();
    let (epoch, ..) = attach(&s, 1, true);
    order(place(&s, 1, epoch, 0, "MSFT", true, 1.0));
    // the brokerage goes away: the order and the question about it both fail
    t.broker.fail_next(50);
    let o = order(place(&s, 1, epoch, 1, "AAPL", true, 3.0));
    assert!(o.state == "unknown" || o.state == "rejected", "{o:?}");
    if o.state == "unknown" {
        assert!(why(place(&s, 1, epoch, 2, "AAPL", true, 3.0)).contains("already unknown"));
    }
    t.broker.fail_next(0);
    drop(s);
    // a restarted order server reads the ledger, asks, and finds it never got there
    let s = t.service().give_up_after(Duration::ZERO);
    s.reconcile();
    let (_, next, orders) = attach(&s, 1, false);
    assert_eq!(next, 2);
    assert_eq!((orders[0].state.as_str(), orders[1].state.as_str()), ("filled", "rejected"), "{orders:?}");
    assert_eq!(t.held("AAPL"), 0.0);
}

#[test]
fn a_bot_sells_only_what_it_bought_and_the_switches_stop_buying() {
    let t = Setup::new();
    let s = t.service();
    let (a, ..) = attach(&s, 1, true);
    let (b, ..) = attach(&s, 2, true);
    order(place(&s, 1, a, 0, "AAPL", true, 5.0));
    assert!(why(place(&s, 2, b, 0, "AAPL", false, 5.0)).contains("holds 0"));
    std::fs::write(t.dir.path().join("halt"), "").unwrap();
    assert!(why(place(&s, 2, b, 1, "AAPL", true, 1.0)).contains("kill switch"));
    assert_eq!(order(place(&s, 1, a, 1, "AAPL", false, 5.0)).state, "filled");
    std::fs::remove_file(t.dir.path().join("halt")).unwrap();
    assert_eq!(order(place(&s, 2, b, 2, "AAPL", true, 1.0)).state, "filled");
}

#[test]
fn limits_and_accounts_are_enforced_here() {
    let mut t = Setup::new();
    t.limits = json!({"max_order_value": 100.0});
    let s = t.service();
    let (epoch, ..) = attach(&s, 1, true);
    let o = order(place(&s, 1, epoch, 0, "AAPL", true, 50.0));
    assert_eq!(o.state, "rejected");
    assert!(o.message.contains("above the limit"), "{o:?}");
    assert_eq!(t.orders_sent(), 0);
    let other = s.handle(OrderReq::Attach { run: 2, user: 9, connection: "test".into(), fresh: true, holder: "test".into() });
    assert!(why(other).contains("may not trade"));

    t.environment = "live";
    assert!(t.config(false).err().unwrap().contains("--allow-live"));
    assert!(t.config(true).err().unwrap().contains("max_position_value"));
}

#[test]
fn nothing_is_sent_that_could_not_be_recorded() {
    let t = Setup::new();
    let s = t.service();
    let (epoch, ..) = attach(&s, 1, true);
    // another program holds the database for longer than the order server waits
    let lock = rusqlite::Connection::open(t.dir.path().join("ez.db")).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert!(why(place(&s, 1, epoch, 0, "AAPL", true, 1.0)).contains("database"));
    assert_eq!(t.orders_sent(), 0);
    lock.execute_batch("ROLLBACK").unwrap();
    assert_eq!(order(place(&s, 1, epoch, 0, "AAPL", true, 1.0)).state, "filled");
}

#[test]
fn requests_need_the_token() {
    let t = Setup::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let service = Arc::new(t.service());
    std::thread::spawn(move || serve::serve(service, listener, "the-right-token-123".into()));
    let ask = OrderReq::Attach { run: 1, user: 1, connection: "test".into(), fresh: true, holder: "test".into() };
    let wrong = OrderClient::new(addr.clone(), "a-wrong-token-12345");
    assert!(matches!(wrong.call(ask.clone()), Ok(OrderRep::Error { .. })));
    let right = OrderClient::new(addr, "the-right-token-123");
    assert!(matches!(right.call(ask.clone()), Ok(OrderRep::Attached { .. })));
    // the connection is used again
    assert!(matches!(right.call(ask), Ok(OrderRep::Attached { epoch: 2, .. })));
}

/// Many bots ordering at once must not cost the brokerage many reads each.
#[test]
fn many_bots_share_what_is_read_from_the_brokerage() {
    const BOTS: u32 = 300;
    let t = Setup::new();
    let s = Arc::new(t.service());
    let epochs: Vec<u64> = (0..BOTS).map(|run| attach(&s, run, true).0).collect();
    let started = std::time::Instant::now();
    let threads: Vec<_> = epochs
        .into_iter()
        .enumerate()
        .map(|(run, epoch)| {
            let s = s.clone();
            std::thread::spawn(move || order(place(&s, run as u32, epoch, 0, "AAPL", true, 1.0)))
        })
        .collect();
    let states: Vec<String> = threads.into_iter().map(|x| x.join().unwrap().state).collect();
    let requests = t.broker.requests();
    let reads = requests.iter().filter(|r| r.starts_with("GET")).count();
    println!("{BOTS} bots: {} orders sent, {reads} reads, {:?}", t.orders_sent(), started.elapsed());
    assert!(states.iter().all(|x| x == "filled"), "{states:?}");
    assert_eq!((t.orders_sent(), t.held("AAPL")), (BOTS as usize, f64::from(BOTS)));
    assert!(reads < BOTS as usize / 2, "{reads} reads for {BOTS} orders");
}

#[test]
fn the_brokerages_request_limit_is_kept_and_leaves_room_to_sell() {
    let mut t = Setup::new();
    t.per_minute = json!({"orders": 10, "reads": 600, "quotes": 600});
    let s = t.service();
    let (epoch, ..) = attach(&s, 1, true);
    let mut bought = 0;
    for seq in 0..12 {
        let symbol = if seq % 2 == 0 { "AAPL" } else { "MSFT" };
        let o = order(place(&s, 1, epoch, seq, symbol, true, 1.0));
        if o.state == "filled" {
            bought += 1;
        } else {
            assert!(o.state == "rejected" && o.message.contains("10 requests a minute"), "{o:?}");
        }
    }
    assert_eq!((bought, t.orders_sent()), (9, 9), "buys leave a tenth of the limit");
    let o = order(place(&s, 1, epoch, 12, "AAPL", false, 1.0));
    assert_eq!((o.state.as_str(), t.orders_sent()), ("filled", 10), "{o:?}");
}

/// The order server dies after recording an order and before sending it.
#[test]
fn an_order_recorded_but_never_sent_is_given_up_after_a_restart() {
    let t = Setup::new();
    let (epoch, ..) = attach(&t.service(), 1, true);
    let record = json!({"run": 1, "incarnation": 1, "user": 1, "connection": "test", "client_id": "ez0-1-1-0", "broker_id": null, "created": 0,
        "seq": 0, "symbol": "AAPL", "buy": true, "qty": 1.0, "filled": 0.0, "price": 0.0, "state": "sending", "message": ""});
    t.db().config_put("order", "1.1.0", &record, None).unwrap();
    let s = t.service().give_up_after(Duration::ZERO);
    s.reconcile();
    let o = order(place(&s, 1, epoch, 0, "AAPL", true, 1.0));
    assert_eq!((o.state.as_str(), o.message.as_str()), ("rejected", "it never reached the brokerage"));
    assert_eq!(order(place(&s, 1, epoch, 1, "AAPL", true, 1.0)).state, "filled", "the bot can trade again");
}

#[test]
fn an_order_decided_without_an_earlier_fill_is_refused() {
    let t = Setup::new();
    let s = t.service();
    let (epoch, ..) = attach(&s, 1, true);
    order(place(&s, 1, epoch, 0, "AAPL", true, 2.0));
    // the job server never heard that it filled, and the bot wants to buy again
    let stale = OrderReq::Place { run: 1, epoch, seq: 1, symbol: "AAPL".into(), buy: true, qty: 2.0, applied: 0.0, wait_ms: 500 };
    assert!(why(s.handle(stale)).contains("has not reached the bot"));
    assert_eq!((t.orders_sent(), t.held("AAPL")), (1, 2.0));
}

/// The server setup's starting file must stay readable, and its copy of the mapping current.
#[test]
fn the_servers_starting_accounts_file_is_current() {
    let text = include_str!("../../../deploy/accounts.server.json");
    Config::parse(text, false).unwrap();
    let ours: Value = serde_json::from_str(text).unwrap();
    let example: Value = serde_json::from_str(include_str!("../../../examples/brokers/tradier.json")).unwrap();
    let mapping = &example["configs"].as_array().unwrap().iter().find(|r| r["kind"] == "broker_mapping").unwrap()["body"];
    assert_eq!(&ours["mappings"]["tradier"], mapping);
}

/// Shares sold by hand at the brokerage: the bot keeps asking to sell what is gone.
#[test]
fn a_bot_selling_what_is_gone_does_not_use_up_the_reads() {
    use ezt_broker::{Broker, ConnectionSpec, Kind, OrderRequest, RestBroker, Side, Tif};
    let t = Setup::new();
    let s = t.service();
    let (epoch, ..) = attach(&s, 1, true);
    order(place(&s, 1, epoch, 0, "AAPL", true, 1.0));
    let file: Value = serde_json::from_str(include_str!("../../../examples/brokers/alpaca.json")).unwrap();
    let mapping = file["configs"].as_array().unwrap().iter().find(|r| r["kind"] == "broker_mapping").unwrap()["body"].clone();
    let doc = json!({"name": "hand", "mapping": "alpaca", "environment": "paper", "base_url": t.broker.url(), "credentials": {"key_id": "K", "secret_key": "S"}});
    let spec = ConnectionSpec::load(&doc, &|_| Ok(mapping.clone())).unwrap();
    let mut hand = RestBroker::connect(&spec, &|_| Some("key".into())).unwrap();
    hand.place_order(&OrderRequest { symbol: "AAPL".into(), side: Side::Sell, qty: 1.0, kind: Kind::Market, tif: Tif::Day, client_id: "by-hand".into() }).unwrap();
    let reads = || t.broker.requests().iter().filter(|r| *r == "GET /v2/positions").count();
    std::thread::sleep(Duration::from_millis(250));
    let before = reads();
    for seq in 1..21 {
        assert_eq!(order(place(&s, 1, epoch, seq, "AAPL", false, 1.0)).state, "rejected");
    }
    assert!(reads() - before <= 4, "{} reads for 20 refused sells", reads() - before);
}

#[test]
fn a_failing_brokerage_is_not_asked_again_for_every_order() {
    let t = Setup::new();
    let s = t.service();
    let (epoch, ..) = attach(&s, 1, true);
    order(place(&s, 1, epoch, 0, "AAPL", true, 1.0));
    std::thread::sleep(Duration::from_millis(250));
    let before = t.broker.requests().len();
    t.broker.fail_next(1000);
    for seq in 1..21 {
        order(place(&s, 1, epoch, seq, "AAPL", false, 1.0));
    }
    let asked = t.broker.requests().len() - before;
    assert!(asked <= 8, "{asked} requests for 20 orders while the brokerage was down");
}
