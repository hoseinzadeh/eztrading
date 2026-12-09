//! The mapping-driven adapter against the two stand-in brokerages, using the
//! shipped mappings in `brokers/mappings/` with only the host swapped for the
//! local stand-in (a paper connection's `base_url`).

use ezt_broker::fake::{FakeServer, Flavor};
use ezt_broker::*;
use serde_json::{json, Value};

fn mapping(api: &str) -> Value {
    let text = std::fs::read_to_string(format!("{}/../../brokers/mappings/{api}.json", env!("CARGO_MANIFEST_DIR"))).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// A shipped connection file, pointed at a local stand-in.
fn connection(file: &str, base: &str) -> ConnectionSpec {
    let text = std::fs::read_to_string(format!("{}/../../brokers/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let mut v: Value = serde_json::from_str(&text).unwrap();
    v["base_url"] = base.into();
    ConnectionSpec::load(&v, &|api| Ok(mapping(api))).unwrap()
}

fn env(name: &str) -> Option<String> {
    Some(match name {
        "ALPACA_KEY_ID" => "key-123".into(),
        "ALPACA_SECRET_KEY" => "secret-456".into(),
        "TRADIER_TOKEN" => "tok-abcdef".into(),
        "TRADIER_ACCOUNT" => "ACC1".into(),
        _ => return None,
    })
}

fn connect(c: &ConnectionSpec) -> RestBroker {
    RestBroker::connect(c, &env_only(&env)).unwrap()
}

fn req(side: Side, qty: f64, kind: Kind, id: &str) -> OrderRequest {
    OrderRequest { symbol: "ACME".into(), side, qty, kind, tif: Tif::Gtc, client_id: id.into() }
}

fn both() -> Vec<(FakeServer, RestBroker)> {
    let a = FakeServer::start(Flavor::Alpaca, "key-123", "", 10_000.0);
    let t = FakeServer::start(Flavor::Tradier, "tok-abcdef", "ACC1", 10_000.0);
    let ab = connect(&connection("alpaca-paper.json", &a.url()));
    let tb = connect(&connection("tradier-sandbox.json", &t.url()));
    for s in [&a, &t] {
        s.price("ACME", 50.0);
    }
    vec![(a, ab), (t, tb)]
}

#[test]
fn shipped_connections_parse_and_name_their_credential_sources() {
    for (file, names) in [
        ("alpaca-paper.json", vec!["ALPACA_KEY_ID", "ALPACA_SECRET_KEY"]),
        ("tradier-sandbox.json", vec!["TRADIER_ACCOUNT", "TRADIER_TOKEN"]),
        ("tradier-live.json.example", vec!["TRADIER_LIVE_ACCOUNT", "TRADIER_LIVE_TOKEN"]),
    ] {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(format!("{}/../../brokers/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap()).unwrap();
        let c = ConnectionSpec::load(&v, &|api| Ok(mapping(api))).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert_eq!(c.env_names(), names);
        assert!(c.limits().max_order_value.is_some() && c.limits().max_position_value.is_some());
    }
    // the shipped mappings are also built in, identical to the files
    for (api, _) in ezt_broker::mapping::BUILTIN {
        assert_eq!(ezt_broker::mapping::builtin(api).unwrap(), mapping(api));
        Mapping::parse(&mapping(api)).unwrap();
    }
}

#[test]
fn account_positions_quotes_and_market_orders_on_both_dialects() {
    for (srv, mut b) in both() {
        assert_eq!(b.account().unwrap().cash, 10_000.0);
        assert!(b.positions().unwrap().is_empty());
        let q = b.quote("ACME").unwrap();
        assert!((q.last - 50.0).abs() < 0.02, "{q:?}");
        assert_eq!(q.contract_size, None, "a share has no contract size");
        let o = b.place_order(&req(Side::Buy, 10.0, Kind::Market, "c-1")).unwrap();
        assert_eq!((o.state, o.filled_qty, o.avg_price), (OrderState::Filled, 10.0, 50.0), "{}", b.name());
        assert_eq!(o.client_id, "c-1");
        let ps = b.positions().unwrap();
        assert_eq!((ps.len(), ps[0].qty, ps[0].symbol.as_str(), ps[0].avg_cost), (1, 10.0, "ACME", 50.0));
        assert_eq!(srv.positions()[0].qty, 10.0);
        assert!((b.account().unwrap().cash - 9_500.0).abs() < 1e-6);
        let s = b.place_order(&req(Side::Sell, 10.0, Kind::Market, "c-2")).unwrap();
        assert_eq!(s.state, OrderState::Filled);
        assert!(b.positions().unwrap().is_empty());
    }
}

#[test]
fn resting_orders_are_listed_cancelled_and_filled_by_the_market() {
    for (srv, mut b) in both() {
        let l = b.place_order(&req(Side::Buy, 5.0, Kind::Limit { limit: 45.0 }, "c-lim")).unwrap();
        assert_eq!(l.state, OrderState::Open, "{}", b.name());
        assert_eq!((l.kind, l.tif), (Kind::Limit { limit: 45.0 }, Tif::Gtc));
        let s = b.place_order(&req(Side::Buy, 5.0, Kind::Limit { limit: 44.0 }, "c-lim2")).unwrap();
        assert_eq!(b.open_orders().unwrap().len(), 2);
        assert_eq!(b.cancel_order(&s.id).unwrap().state, OrderState::Canceled);
        let open = b.open_orders().unwrap(); // the cancelled one is listed by Tradier, but is not open
        assert_eq!(open.len(), 1);
        srv.bar("ACME", 50.0, 50.0, 44.0, 46.0);
        let f = b.order(&l.id).unwrap();
        assert_eq!((f.state, f.filled_qty, f.avg_price), (OrderState::Filled, 5.0, 45.0));
        assert!(b.open_orders().unwrap().is_empty());
    }
}

#[test]
fn brokerage_refusals_and_outages_are_told_apart() {
    for (srv, mut b) in both() {
        let e = b.place_order(&req(Side::Buy, 1_000_000.0, Kind::Market, "huge")).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Rejected, "{} {e}", b.name());
        let e = b.place_order(&req(Side::Sell, 1.0, Kind::Market, "none")).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Rejected);
        srv.fail_next(5);
        let e = b.account().unwrap_err();
        assert_eq!(e.kind, ErrorKind::Unavailable);
        srv.fail_next(1);
        assert!(b.account().is_ok(), "a single failed GET is retried");
    }
}

#[test]
fn wrong_credentials_are_an_auth_error_and_secrets_never_leak() {
    let a = FakeServer::start(Flavor::Alpaca, "other-key", "", 1.0);
    let c = connection("alpaca-paper.json", &a.url());
    let mut b = connect(&c);
    let e = b.account().unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth);
    assert!(e.message.contains("paper and live keys differ"), "{e}");
    assert!(!e.message.contains("key-123") && !e.message.contains("secret-456"));
    let missing = RestBroker::connect(&c, &|_| None).err().unwrap();
    assert_eq!(missing.kind, ErrorKind::Auth);
    assert!(missing.message.contains("ALPACA_KEY_ID"), "{missing}");
    assert!(c.missing(&env_only(&env)).is_empty());
    assert_eq!(c.missing(&|_| None).len(), 2);
}

#[test]
fn a_lost_reply_is_recovered_by_client_id_and_never_sent_twice() {
    for (srv, mut b) in both() {
        srv.lose_next_reply();
        let o = b.place_order(&req(Side::Buy, 2.0, Kind::Market, "c-lost")).unwrap();
        assert_eq!((o.state, o.filled_qty), (OrderState::Filled, 2.0), "{}", b.name());
        assert_eq!(srv.positions()[0].qty, 2.0, "placed once, not twice");
        assert_eq!(srv.requests().iter().filter(|r| r.starts_with("POST")).count(), 1);
    }

    // without a lookup the outcome is reported as unknown, never retried blindly
    let t = FakeServer::start(Flavor::Tradier, "tok-abcdef", "ACC1", 10_000.0);
    t.price("ACME", 50.0);
    let mut m = mapping("tradier");
    m.as_object_mut().unwrap().remove("order_by_client_id");
    m["place_order"]["lookup_first"] = false.into();
    m["place_multileg"]["lookup_first"] = false.into();
    let c = ConnectionSpec::parse(&json!({"name": "t", "mapping": m, "credentials": {"token": "TRADIER_TOKEN", "account": "TRADIER_ACCOUNT"}, "base_url": t.url()})).unwrap();
    let mut tb = connect(&c);
    t.lose_next_reply();
    let e = tb.place_order(&req(Side::Buy, 2.0, Kind::Market, "c-lost")).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unavailable);
    assert!(e.message.contains("may or may not"));
    assert_eq!(t.requests().iter().filter(|r| r.starts_with("POST")).count(), 1);
}

#[test]
fn a_guarded_connection_enforces_limits_before_any_request_is_sent() {
    let a = FakeServer::start(Flavor::Alpaca, "key-123", "", 100_000.0);
    a.price("ACME", 50.0);
    let c = connection("alpaca-paper.json", &a.url());
    let mut g = Guarded::new(c.connect(&env_only(&env)).unwrap(), c.limits().clone(), KillSwitch::default()).unwrap();
    let e = g.place_order(&req(Side::Buy, 100.0, Kind::Market, "big")).unwrap_err(); // 5000 > 2000
    assert_eq!(e.kind, ErrorKind::Blocked);
    assert!(a.requests().iter().all(|r| !r.starts_with("POST")));
    assert!(g.place_order(&req(Side::Buy, 10.0, Kind::Market, "ok")).is_ok());
}

#[test]
fn a_mapping_without_options_refuses_them_and_listing_calls() {
    let a = FakeServer::start(Flavor::Alpaca, "key-123", "", 10_000.0);
    let mut b = connect(&connection("alpaca-paper.json", &a.url()));
    let o = OrderRequest { symbol: "SPY250117C00500000".into(), ..req(Side::Buy, 1.0, Kind::Market, "o") };
    assert_eq!(b.place_order(&o).unwrap_err().kind, ErrorKind::Unsupported);
    assert_eq!(b.option_expirations("SPY").unwrap_err().kind, ErrorKind::Unsupported);
    let ml = MultiLegRequest {
        underlying: "SPY".into(),
        legs: vec![Leg::new("SPY250117C00500000", Side::Buy, 1.0), Leg::new("SPY250117C00510000", Side::Sell, 1.0)],
        price: NetPrice::Market,
        tif: Tif::Day,
        client_id: "s".into(),
    };
    assert_eq!(b.place_multileg(&ml).unwrap_err().kind, ErrorKind::Unsupported);
    assert!(a.requests().iter().all(|r| !r.starts_with("POST")));
}
