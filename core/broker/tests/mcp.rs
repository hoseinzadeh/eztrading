//! The example Robinhood setup (`examples/brokers/robinhood.json`) against the stand-in
//! MCP brokerage. It shows that the adapter and the file agree with the *descriptions* of
//! that service the stand-in was written from; the real service was never called.

use ezt_broker::fake_mcp::FakeMcp;
use ezt_broker::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

mod common;

/// The example mapping with a test environment at the stand-in; everything else as shipped.
fn spec(server: &FakeMcp, change: impl FnOnce(&mut Value)) -> ConnectionSpec {
    let mut m = common::mapping("robinhood");
    m["environments"]["paper"] = json!({ "base_url": server.url() });
    change(&mut m);
    let v = json!({ "name": "rh", "mapping": m, "environment": "paper", "credentials": { "account": { "value": "ACC1" } } });
    ConnectionSpec::parse(&v).unwrap()
}

/// Keeps one token and gets another when it is refused, like a kept sign-in.
struct Kept {
    now: Mutex<String>,
    renewals: AtomicUsize,
    renew: Box<dyn Fn() -> Option<String> + Send + Sync>,
}

impl TokenSource for Kept {
    fn token(&self, stale: Option<&str>) -> Result<String> {
        let mut now = self.now.lock().unwrap();
        if stale == Some(now.as_str()) {
            self.renewals.fetch_add(1, Ordering::SeqCst);
            *now = (self.renew)().ok_or_else(|| BrokerError::new(ErrorKind::Auth, "the sign-in has ended"))?;
        }
        Ok(now.clone())
    }
}

fn kept(first: String, renew: impl Fn() -> Option<String> + Send + Sync + 'static) -> Arc<Kept> {
    Arc::new(Kept { now: Mutex::new(first), renewals: AtomicUsize::new(0), renew: Box::new(renew) })
}

fn open(s: &ConnectionSpec, tokens: Arc<Kept>) -> Box<dyn Broker> {
    s.connect_with(&|r| if let CredentialRef::Value(v) = r { Some(v.clone()) } else { None }, Some(tokens)).unwrap()
}

fn start() -> (Arc<FakeMcp>, Box<dyn Broker>) {
    let server = Arc::new(FakeMcp::start("ACC1", 10_000.0));
    server.price("ACME", 50.0);
    let again = server.clone();
    let b = open(&spec(&server, |_| {}), kept(server.grant(), move || Some(again.grant())));
    (server, b)
}

fn req(side: Side, qty: f64, kind: Kind, id: &str) -> OrderRequest {
    OrderRequest { symbol: "ACME".into(), side, qty, kind, tif: Tif::Day, client_id: id.into() }
}

fn orders_sent(s: &FakeMcp) -> usize {
    s.calls().iter().filter(|c| *c == "place_equity_order").count()
}

#[test]
fn a_bot_can_read_the_account_and_trade() {
    for stream in [false, true] {
        let (server, mut b) = start();
        server.stream(stream);
        let a = b.account().unwrap();
        assert_eq!((a.cash, a.equity, a.buying_power, a.currency.as_str()), (10_000.0, 10_000.0, 10_000.0, "USD"));
        assert!(b.positions().unwrap().is_empty());
        let q = b.quote("ACME").unwrap();
        assert_eq!((q.bid, q.ask, q.last), (49.99, 50.01, 50.0));
        assert!(b.quote("NOPE").unwrap_err().message.contains("no quote"));

        let o = b.place_order(&req(Side::Buy, 1.23456789, Kind::Market, "run-1:1")).unwrap();
        assert_eq!((o.state, o.client_id.as_str(), o.filled_qty), (OrderState::Filled, "run-1:1", 1.234567));
        let sent = server.last_order();
        assert_eq!(sent["quantity"], "1.234567");
        assert_eq!(sent["time_in_force"], "gfd");
        let id = sent["ref_id"].as_str().unwrap().to_owned();
        assert!(id.len() == 36 && id.as_bytes()[14] == b'5', "{id}");
        assert_eq!(b.positions().unwrap()[0].qty, 1.234567);

        let rest = b.place_order(&req(Side::Buy, 3.0, Kind::Limit { limit: 45.0 }, "run-1:2")).unwrap();
        assert_ne!(server.last_order()["ref_id"], id.as_str());
        assert_eq!((rest.state, rest.kind), (OrderState::Open, Kind::Limit { limit: 45.0 }));
        assert_eq!(b.open_orders().unwrap().len(), 1);
        assert_eq!(b.cancel_order(&rest.id).unwrap().state, OrderState::Canceled);
        assert!(b.open_orders().unwrap().is_empty());

        let stop = b.place_order(&req(Side::Sell, 1.0, Kind::Stop { stop: 40.0 }, "run-1:3")).unwrap();
        assert_eq!((stop.kind, stop.side), (Kind::Stop { stop: 40.0 }, Side::Sell));
    }
}

#[test]
fn what_the_account_cannot_do_is_refused_before_anything_is_sent() {
    let (server, mut b) = start();
    let e = b.place_order(&req(Side::Sell, 1.0, Kind::Market, "s:1")).unwrap_err();
    assert!(e.message.contains("short sale"), "{e}");
    let e = b.place_order(&req(Side::Buy, 0.0000001, Kind::Market, "s:2")).unwrap_err();
    assert!(e.message.contains("smallest part"), "{e}");
    let e = b.place_order(&OrderRequest { symbol: "SPY270115C00500000".into(), ..req(Side::Buy, 1.0, Kind::Market, "s:3") }).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unsupported);
    assert_eq!(orders_sent(&server), 0);
}

#[test]
fn a_lost_reply_leaves_the_order_unknown_and_it_is_never_sent_twice() {
    let (server, mut b) = start();
    server.lose_next_reply();
    let e = b.place_order(&req(Side::Buy, 2.0, Kind::Market, "l:1")).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unavailable);
    assert!(e.message.contains("may or may not have been placed"), "{e}");
    assert_eq!(orders_sent(&server), 1);
    // It was placed: the account shows it, on the same connection.
    assert_eq!(b.positions().unwrap()[0].qty, 2.0);
    // This brokerage is not known to give our id back, so nobody claims the order isn't there.
    assert_eq!(b.find_by_client_id("l:1").unwrap_err().kind, ErrorKind::Unsupported);
}

#[test]
fn a_tools_failure_words_decide_whether_an_order_is_refused_or_unknown() {
    let (server, mut b) = start();
    server.fail_next(1, "Not enough buying power");
    b.account().unwrap_err();
    server.fail_next(1, "request timed out");
    assert!(b.account().is_ok(), "a read is tried again");
    b.positions().unwrap();
    // `sides` reads the positions first, so the failure must hit the order itself.
    let e = b.place_order(&req(Side::Buy, 1000.0, Kind::Market, "f:1")).unwrap_err();
    assert_eq!((e.kind, e.message.as_str()), (ErrorKind::Rejected, "Not enough buying power"));
    let mut direct = open(&spec(&server, |m| { m.as_object_mut().unwrap().remove("sides"); }), kept(server.grant(), || None));
    server.fail_next(1, "upstream timeout");
    let before = orders_sent(&server);
    let e = direct.place_order(&req(Side::Buy, 1.0, Kind::Market, "f:2")).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unavailable, "{e}");
    assert_eq!(orders_sent(&server), before + 1);
}

#[test]
fn an_expired_token_is_renewed_and_an_ended_sign_in_says_so() {
    let server = Arc::new(FakeMcp::start("ACC1", 10_000.0));
    server.price("ACME", 50.0);
    let (again, first) = (server.clone(), server.grant());
    let tokens = kept(first.clone(), move || Some(again.grant()));
    let mut b = open(&spec(&server, |_| {}), tokens.clone());
    b.account().unwrap();
    server.expire();
    // The order meets the refused token itself: nothing was taken, so it goes out again, once.
    let o = b.place_order(&req(Side::Buy, 1.0, Kind::Market, "t:1")).unwrap();
    assert_eq!((o.state, tokens.renewals.load(Ordering::SeqCst), server.positions()[0].qty), (OrderState::Filled, 1, 1.0));

    let mut b = open(&spec(&server, |_| {}), kept(first.clone(), || None));
    let e = b.account().unwrap_err();
    assert_eq!((e.kind, e.message.as_str()), (ErrorKind::Auth, "the sign-in has ended"));
    let same = first.clone();
    let mut b = open(&spec(&server, |_| {}), kept(first.clone(), move || Some(same.clone())));
    let e = b.account().unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth);
    assert!(e.message.contains("sign in again") && !e.message.contains(&first), "{e}");
    // Without anything that keeps a sign-in, the connection does not open.
    assert_eq!(spec(&server, |_| {}).connect(&|_| Some("ACC1".into())).err().unwrap().kind, ErrorKind::Auth);
}

#[test]
fn an_ended_session_is_opened_again() {
    let (server, mut b) = start();
    b.account().unwrap();
    server.end_sessions();
    b.account().unwrap();
    server.end_sessions();
    b.place_order(&req(Side::Buy, 1.0, Kind::Market, "e:1")).unwrap();
    assert_eq!(server.positions()[0].qty, 1.0);
}

#[test]
fn no_order_goes_out_while_the_tools_do_not_fit() {
    let (server, mut b) = start();
    assert_eq!(b.check_tools().unwrap().unwrap(), "7 tools offered, all 6 that are used fit");
    let bought = b.place_order(&req(Side::Buy, 1.0, Kind::Limit { limit: 40.0 }, "c:0")).unwrap();
    server.change_order_tool();
    let mut b = open(&spec(&server, |_| {}), kept(server.grant(), || None));
    let e = b.check_tools().unwrap_err();
    assert!(e.message.contains("also needs `purpose`"), "{e}");
    let before = orders_sent(&server);
    let e = b.place_order(&req(Side::Buy, 1.0, Kind::Market, "c:1")).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Blocked);
    assert!(e.message.contains("nothing was sent"), "{e}");
    assert_eq!(orders_sent(&server), before);
    // Reading and cancelling still work.
    b.account().unwrap();
    assert_eq!(b.cancel_order(&bought.id).unwrap().state, OrderState::Canceled);

    let mut b = open(&spec(&server, |m| m["quote"]["tool"] = json!("get_quotes")), kept(server.grant(), || None));
    assert!(b.quote("ACME").unwrap_err().message.contains("no tool `get_quotes`"));
    let mut b = open(&spec(&server, |m| m["account"]["arguments"]["who"] = json!("me")), kept(server.grant(), || None));
    assert!(b.account().unwrap_err().message.contains("takes no `who`"));
}

#[test]
fn an_unreachable_server_leaves_no_doubt_about_an_order() {
    let (server, _) = start();
    let s = spec(&server, |m| { m.as_object_mut().unwrap().remove("sides"); m["timeout_secs"] = json!(2); });
    let mut b = open(&s, kept(server.grant(), || None));
    drop(server);
    std::thread::sleep(std::time::Duration::from_millis(50));
    let e = b.place_order(&req(Side::Buy, 1.0, Kind::Market, "u:1")).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Blocked, "{e}");
    assert!(e.message.starts_with("nothing was sent"), "{e}");
}

#[test]
fn long_lists_are_read_to_their_end() {
    let (server, mut b) = start();
    server.page_size(2);
    for i in 0..5 {
        b.place_order(&req(Side::Buy, 1.0, Kind::Limit { limit: 10.0 + i as f64 }, &format!("p:{i}"))).unwrap();
        let s = format!("SYM{i}");
        server.price(&s, 10.0);
        b.place_order(&OrderRequest { symbol: s, ..req(Side::Buy, 1.0, Kind::Market, &format!("q:{i}")) }).unwrap();
    }
    assert_eq!(b.open_orders().unwrap().len(), 5);
    assert_eq!(b.positions().unwrap().len(), 5);
}

#[test]
fn an_answer_that_is_not_understood_is_not_an_empty_account() {
    let (server, _) = start();
    let mut b = open(&spec(&server, |m| m["positions"]["at"] = json!("data.holdings")), kept(server.grant(), || None));
    let e = b.positions().unwrap_err();
    assert!(e.message.contains("not understood"), "{e}");
}

#[test]
fn a_mapping_says_either_paths_or_tools() {
    let bad = |change: &dyn Fn(&mut Value)| {
        let mut m = common::mapping("robinhood");
        change(&mut m);
        Mapping::parse(&m).unwrap_err()
    };
    assert!(bad(&|m| m["account"]["path"] = json!("/x")).contains("called by `tool`"));
    assert!(bad(&|m| { m["account"].as_object_mut().unwrap().remove("tool"); }).contains("`account.tool` is needed"));
    assert!(bad(&|m| m["account"]["query"] = json!({ "a": "b" })).contains("`arguments`"));
    assert!(bad(&|m| m["quote"]["cursor"] = json!({ "send": "c", "next": "n" })).contains("go on from a cursor"));
    assert!(bad(&|m| m["account"]["arguments"] = json!({ "a": "{nope}" })).contains("nope"));
    let mut t = common::mapping("tradier");
    t["account"]["tool"] = json!("x");
    assert!(Mapping::parse(&t).unwrap_err().contains("is for an MCP server"));
    let mut t = common::mapping("tradier");
    t["sign_in"] = json!({});
    assert!(Mapping::parse(&t).unwrap_err().contains("is for an MCP server"));
    // What a form is made from: a sign-in, the account number, and real money only.
    let s = Mapping::parse(&common::mapping("robinhood")).unwrap().settings_schema();
    assert_eq!((s["sign_in"].as_bool(), s["fields"][0]["key"].as_str(), s["environments"].as_array().map(Vec::len)), (Some(true), Some("sign_in"), Some(1)));
}
