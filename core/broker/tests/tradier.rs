//! The example Tradier mapping (in `examples/brokers/tradier.json`), driven by the
//! generic adapter, against a local stand-in that speaks Tradier's
//! request and reply shapes (form-encoded orders, indexed leg fields,
//! `{"orders":{"order": ...}}` lists that may be an object or `"null"`).
//! No real keys and no network: everything runs on 127.0.0.1.

use ezt_broker::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

const TOKEN: &str = "sandbox-token-1234";
const ACCOUNT: &str = "VA000001";

#[derive(Default)]
struct State {
    positions: BTreeMap<String, (f64, f64)>, // symbol -> (qty, cost basis)
    quotes: BTreeMap<String, (f64, f64, f64)>, // bid, ask, last
    /// Contract sizes and expiry dates reported with option quotes.
    contracts: BTreeMap<String, (f64, String)>,
    orders: Vec<Value>,
    /// Every request: "METHOD /path?query body".
    log: Vec<String>,
    /// Accept the next order but answer 503 (the reply is lost).
    lose_reply: bool,
    /// Make every placed order come back with this status.
    status: Option<String>,
}

struct Mock {
    url: String,
    st: Arc<Mutex<State>>,
}

impl Mock {
    fn start() -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let st: Arc<Mutex<State>> = Arc::default();
        let s2 = st.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let st = s2.clone();
                std::thread::spawn(move || handle(conn, st));
            }
        });
        Mock { url, st }
    }
    fn quote(&self, sym: &str, bid: f64, ask: f64, last: f64) {
        self.st.lock().unwrap().quotes.insert(sym.into(), (bid, ask, last));
    }
    fn hold(&self, sym: &str, qty: f64, cost: f64) {
        self.st.lock().unwrap().positions.insert(sym.into(), (qty, cost));
    }
    fn log(&self) -> Vec<String> {
        self.st.lock().unwrap().log.clone()
    }
    fn posts(&self) -> Vec<BTreeMap<String, String>> {
        self.log().iter().filter(|l| l.starts_with("POST")).map(|l| form(l.split_once(' ').unwrap().1.split_once(' ').map_or("", |x| x.1))).collect()
    }
    fn contract(&self, sym: &str, size: f64, expiry: &str) {
        self.st.lock().unwrap().contracts.insert(sym.into(), (size, expiry.into()));
    }
    fn connection(&self) -> ConnectionSpec {
        let v = json!({"name": "t", "mapping": "tradier", "credentials": {"token": "TRADIER_TOKEN", "account": "TRADIER_ACCOUNT"}, "base_url": self.url});
        ConnectionSpec::load(&v, &|api| Ok(mapping(api))).unwrap()
    }
    fn broker(&self) -> RestBroker {
        RestBroker::connect(&self.connection(), &env_only(&env)).unwrap()
    }
}

mod common;
use common::mapping;

fn env(n: &str) -> Option<String> {
    match n {
        "TRADIER_TOKEN" => Some(TOKEN.into()),
        "TRADIER_ACCOUNT" => Some(ACCOUNT.into()),
        _ => None,
    }
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap_or(b'?'));
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn form(s: &str) -> BTreeMap<String, String> {
    s.split('&').filter(|p| !p.is_empty()).filter_map(|p| p.split_once('=')).map(|(k, v)| (unescape(k), unescape(v))).collect()
}

fn listed(items: Vec<Value>, outer: &str, inner: &str) -> Value {
    match items.len() {
        0 => json!({ outer: "null" }),
        1 => json!({ outer: { inner: items[0] } }),
        _ => json!({ outer: { inner: items } }),
    }
}

fn handle(mut s: TcpStream, st: Arc<Mutex<State>>) {
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut first = String::new();
    if r.read_line(&mut first).is_err() {
        return;
    }
    let mut headers = BTreeMap::new();
    loop {
        let mut l = String::new();
        r.read_line(&mut l).unwrap();
        if l.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_owned());
        }
    }
    let len: usize = headers.get("content-length").and_then(|x| x.parse().ok()).unwrap_or(0);
    let mut body = vec![0; len];
    r.read_exact(&mut body).unwrap();
    let body = String::from_utf8_lossy(&body).into_owned();
    let mut parts = first.split_whitespace();
    let (method, target) = (parts.next().unwrap_or("").to_owned(), parts.next().unwrap_or("").to_owned());
    let (path, query) = target.split_once('?').map_or((target.clone(), String::new()), |(a, b)| (a.to_owned(), b.to_owned()));
    let (code, reply) = route(&st, &method, &path, &form(&query), &body, headers.get("authorization").map(String::as_str));
    st.lock().unwrap().log.push(format!("{method} {target} {body}"));
    let text = reply.to_string();
    let _ = write!(s, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
}

fn route(st: &Arc<Mutex<State>>, method: &str, path: &str, query: &BTreeMap<String, String>, body: &str, auth: Option<&str>) -> (u16, Value) {
    if auth != Some(&format!("Bearer {TOKEN}")) {
        return (401, json!("Invalid Access Token"));
    }
    let mut f = st.lock().unwrap();
    let acct = format!("/v1/accounts/{ACCOUNT}");
    match (method, path) {
        ("GET", "/v1/markets/quotes") => {
            let sym = query.get("symbols").cloned().unwrap_or_default();
            match f.quotes.get(&sym) {
                Some((b, a, l)) => {
                    let mut q = json!({"symbol": sym, "bid": b, "ask": a, "last": l});
                    if let Some((size, expiry)) = f.contracts.get(&sym) {
                        q["contract_size"] = json!(size);
                        q["expiration_date"] = json!(expiry);
                    }
                    (200, json!({"quotes": {"quote": q}}))
                }
                None => (200, json!({"quotes": {"unmatched_symbols": {"symbol": sym}}})),
            }
        }
        ("GET", "/v1/markets/options/expirations") => match query.get("symbol").map(String::as_str) {
            Some("SPY") => (200, json!({"expirations": {"date": ["2025-01-17", "2025-02-21", "2025-01-10"]}})),
            Some("ONE") => (200, json!({"expirations": {"date": "2025-01-17"}})),
            _ => (200, json!({"expirations": "null"})),
        },
        ("GET", "/v1/markets/options/strikes") => match (query.get("symbol").map(String::as_str), query.get("expiration").map(String::as_str)) {
            (Some("SPY"), Some("2025-01-17")) => (200, json!({"strikes": {"strike": [490.0, 495.0, 500.0, 505.0, 510.0]}})),
            _ => (200, json!({"strikes": "null"})),
        },
        ("GET", "/v1/markets/options/chains") => match (query.get("symbol").map(String::as_str), query.get("expiration").map(String::as_str), query.get("greeks").map(String::as_str)) {
            (Some("SPY"), Some("2025-01-17"), Some("true")) => (
                200,
                json!({"options": {"option": [
                    {"symbol": "SPY250117P00500000", "strike": 500.0, "option_type": "put", "bid": 4.1, "ask": 4.3, "last": 4.2, "volume": 120, "open_interest": 3400, "contract_size": 100, "expiration_date": "2025-01-17",
                     "greeks": {"delta": -0.48, "gamma": 0.03, "theta": -0.21, "vega": 0.35, "mid_iv": 0.182, "smv_vol": 0.18}},
                    {"symbol": "SPY250117C00500000", "strike": 500.0, "option_type": "call", "bid": 5.0, "ask": 5.2, "last": 5.1, "volume": 300, "open_interest": 5100, "contract_size": 100, "expiration_date": "2025-01-17",
                     "greeks": {"delta": 0.52, "gamma": 0.03, "theta": -0.22, "vega": 0.35, "mid_iv": 0.179}},
                    {"symbol": "SPY250117C00495000", "strike": 495.0, "option_type": "call", "bid": 8.0, "ask": 8.4, "last": 0, "volume": 0, "open_interest": 10, "contract_size": 100, "expiration_date": "2025-01-17", "greeks": null}
                ]}}),
            ),
            (Some("ONE"), Some("2025-01-17"), _) => (200, json!({"options": {"option": {"symbol": "ONE250117C00010000", "strike": 10.0, "option_type": "call", "bid": 1.0, "ask": 1.1, "last": 1.05}}})),
            _ => (200, json!({"options": "null"})),
        },
        ("GET", p) if p == format!("{acct}/balances") => (
            200,
            json!({"balances": {"total_cash": 10000.0, "total_equity": 12000.0, "account_type": "margin", "margin": {"stock_buying_power": 20000.0, "option_buying_power": 10000.0}}}),
        ),
        ("GET", p) if p == format!("{acct}/positions") => {
            let items = f.positions.iter().map(|(s, (q, c))| json!({"symbol": s, "quantity": q, "cost_basis": c, "id": 1})).collect();
            (200, listed(items, "positions", "position"))
        }
        ("GET", p) if p == format!("{acct}/orders") => {
            let with_tags = query.get("includeTags").map(String::as_str) == Some("true");
            let items = f.orders.iter().map(|o| if with_tags { o.clone() } else { let mut o = o.clone(); o.as_object_mut().unwrap().remove("tag"); o }).collect();
            // Like Tradier: 25 to a page unless asked for more, and `"null"` past the end.
            let size = query.get("limit").and_then(|x| x.parse().ok()).unwrap_or(25usize);
            let page = query.get("page").and_then(|x| x.parse().ok()).unwrap_or(1usize);
            let items: Vec<Value> = items;
            (200, listed(items.into_iter().skip((page - 1) * size).take(size).collect(), "orders", "order"))
        }
        ("POST", p) if p == format!("{acct}/orders") => {
            let b = form(body);
            let id = 1000 + f.orders.len() as u64;
            let legs: Vec<Value> = (0..4)
                .filter_map(|i| b.get(&format!("option_symbol[{i}]")).map(|s| json!({"option_symbol": s, "side": b[&format!("side[{i}]")], "quantity": b[&format!("quantity[{i}]")].parse::<f64>().unwrap()})))
                .collect();
            let status = f.status.clone().unwrap_or_else(|| if b.get("type").map(String::as_str) == Some("market") { "filled".into() } else { "open".into() });
            let mut order = json!({
                "id": id, "type": b.get("type"), "symbol": b.get("symbol"), "side": b.get("side").cloned().unwrap_or_else(|| "buy".into()),
                "quantity": b.get("quantity").map_or(1.0, |q| q.parse::<f64>().unwrap()), "status": status, "duration": b.get("duration"),
                "price": b.get("price").map(|p| p.parse::<f64>().unwrap()), "avg_fill_price": 0.0, "exec_quantity": 0.0,
                "class": b.get("class"), "tag": b.get("tag"),
            });
            if let Some(os) = b.get("option_symbol") {
                order["option_symbol"] = os.clone().into();
            }
            if !legs.is_empty() {
                order["leg"] = legs.into();
                order["num_legs"] = order["leg"].as_array().unwrap().len().into();
            }
            if status == "rejected" {
                order["reason_description"] = "Order rejected by the exchange".into();
            }
            f.orders.push(order);
            if std::mem::take(&mut f.lose_reply) {
                return (503, json!({"fault": {"faultstring": "gateway timeout"}}));
            }
            (200, json!({"order": {"id": id, "status": "ok", "partner_id": "x"}}))
        }
        ("GET", p) if p.starts_with(&format!("{acct}/orders/")) => {
            let id: u64 = p.rsplit('/').next().unwrap().parse().unwrap();
            match f.orders.iter().find(|o| o["id"] == id) {
                Some(o) => (200, json!({"order": o})),
                None => (404, json!({"errors": {"error": ["Order not found"]}})),
            }
        }
        ("DELETE", p) if p.starts_with(&format!("{acct}/orders/")) => {
            let id: u64 = p.rsplit('/').next().unwrap().parse().unwrap();
            match f.orders.iter_mut().find(|o| o["id"] == id) {
                Some(o) => {
                    o["status"] = "canceled".into();
                    (200, json!({"order": {"id": id, "status": "ok"}}))
                }
                None => (400, json!({"errors": {"error": ["Order not found"]}})),
            }
        }
        _ => (404, json!({"fault": {"faultstring": "not found"}})),
    }
}

fn req(symbol: &str, side: Side, qty: f64, kind: Kind, id: &str) -> OrderRequest {
    OrderRequest { symbol: symbol.into(), side, qty, kind, tif: Tif::Day, client_id: id.into() }
}

const CALL: &str = "SPY250117C00500000";
const CALL2: &str = "SPY250117C00510000";
const PUT: &str = "SPY250117P00450000";

#[test]
fn reads_balances_positions_and_quotes_in_tradier_shapes() {
    let m = Mock::start();
    m.hold("AAPL", 10.0, 1500.0);
    m.hold(CALL, 2.0, 640.0);
    m.quote(CALL, 3.1, 3.3, 0.0);
    let mut b = m.broker();
    let a = b.account().unwrap();
    assert_eq!((a.cash, a.equity, a.buying_power), (10000.0, 12000.0, 20000.0));
    let p = b.positions().unwrap();
    let opt = p.iter().find(|p| p.symbol == CALL).unwrap();
    assert_eq!(opt.avg_cost, 3.2, "cost basis is per contract of 100");
    assert_eq!(p.iter().find(|p| p.symbol == "AAPL").unwrap().avg_cost, 150.0);
    let q = b.quote(CALL).unwrap();
    assert_eq!((q.bid, q.ask, q.last), (3.1, 3.3, 3.2), "no last trade: the mid is used");
    assert_eq!(b.quote("NOPE").unwrap_err().kind, ErrorKind::Rejected);
    assert!(b.open_orders().unwrap().is_empty());
    assert!(m.log().iter().all(|l| l.starts_with("GET")));
}

#[test]
fn equity_and_single_option_orders_use_tradier_fields_and_infer_open_or_close() {
    let m = Mock::start();
    m.hold("AAPL", 10.0, 1500.0);
    m.hold(PUT, 1.0, 200.0);
    let mut b = m.broker();
    let o = b.place_order(&req("AAPL", Side::Sell, 10.0, Kind::Limit { limit: 151.234 }, "dep-1")).unwrap();
    // the price is sent rounded to cents, and the order shows what Tradier holds
    assert_eq!((o.state, o.client_id.as_str(), o.kind), (OrderState::Open, "dep-1", Kind::Limit { limit: 151.23 }));
    b.place_order(&req(CALL, Side::Buy, 2.0, Kind::Market, "dep-2")).unwrap();
    b.place_order(&req(PUT, Side::Sell, 1.0, Kind::Stop { stop: 1.5 }, "dep-3")).unwrap();
    let posts = m.posts();
    assert_eq!(posts.len(), 3);
    let want = |i: usize, pairs: &[(&str, &str)]| {
        for (k, v) in pairs {
            assert_eq!(posts[i].get(*k).map(String::as_str), Some(*v), "post {i} field {k}: {:?}", posts[i]);
        }
    };
    want(0, &[("class", "equity"), ("symbol", "AAPL"), ("side", "sell"), ("quantity", "10"), ("type", "limit"), ("price", "151.23"), ("duration", "day"), ("tag", "dep-1")]);
    assert!(!posts[0].contains_key("option_symbol"));
    want(1, &[("class", "option"), ("symbol", "SPY"), ("option_symbol", CALL), ("side", "buy_to_open"), ("quantity", "2"), ("type", "market")]);
    want(2, &[("class", "option"), ("option_symbol", PUT), ("side", "sell_to_close"), ("type", "stop"), ("stop", "1.5")]);
    // Fractional shares are rounded down to whole ones (never up).
    b.place_order(&req("AAPL", Side::Buy, 5.7, Kind::Market, "dep-4")).unwrap();
    assert_eq!(m.posts()[3]["quantity"], "5");
    assert!(b.drain_notes().iter().any(|n| n.contains("rounded down to 5")));
    // Refused before anything is sent: fractional contracts or less than a share, short stock, crossing through zero.
    for bad in [req(CALL, Side::Buy, 1.5, Kind::Market, "x1"), req("AAPL", Side::Buy, 0.4, Kind::Market, "x0"), req("MSFT", Side::Sell, 1.0, Kind::Market, "x2"), req(PUT, Side::Sell, 3.0, Kind::Market, "x3")] {
        assert_eq!(b.place_order(&bad).unwrap_err().kind, ErrorKind::Rejected, "{bad:?}");
    }
    assert_eq!(m.posts().len(), 4);
}

#[test]
fn spreads_send_indexed_legs_with_a_net_price() {
    let m = Mock::start();
    let mut b = m.broker();
    let spread = MultiLegRequest {
        underlying: "SPY".into(),
        legs: vec![Leg::new(CALL, Side::Buy, 1.0), Leg::new(CALL2, Side::Sell, 1.0)],
        price: NetPrice::Debit { price: 2.35 },
        tif: Tif::Gtc,
        client_id: "dep-7".into(),
    };
    let o = b.place_multileg(&spread).unwrap();
    assert_eq!((o.symbol.as_str(), o.kind, o.tif, o.legs.len(), o.client_id.as_str()), ("SPY", Kind::Limit { limit: 2.35 }, Tif::Gtc, 2, "dep-7"));
    let p = &m.posts()[0];
    for (k, v) in [
        ("class", "multileg"), ("symbol", "SPY"), ("type", "debit"), ("price", "2.35"), ("duration", "gtc"), ("tag", "dep-7"),
        ("option_symbol[0]", CALL), ("side[0]", "buy_to_open"), ("quantity[0]", "1"),
        ("option_symbol[1]", CALL2), ("side[1]", "sell_to_open"), ("quantity[1]", "1"),
    ] {
        assert_eq!(p.get(k).map(String::as_str), Some(v), "{k}: {p:?}");
    }
    // Closing the same spread later flips both sides to *_to_close.
    m.hold(CALL, 1.0, 500.0);
    m.hold(CALL2, -1.0, -260.0);
    let close = MultiLegRequest {
        legs: vec![Leg::new(CALL, Side::Sell, 1.0), Leg::new(CALL2, Side::Buy, 1.0)],
        price: NetPrice::Credit { price: 4.0 },
        client_id: "dep-8".into(),
        ..spread
    };
    b.place_multileg(&close).unwrap();
    let p = &m.posts()[1];
    assert_eq!((p["type"].as_str(), p["side[0]"].as_str(), p["side[1]"].as_str()), ("credit", "sell_to_close", "buy_to_close"));
}

#[test]
fn a_repeated_client_id_is_found_instead_of_placed_twice() {
    let m = Mock::start();
    let mut b = m.broker();
    let first = b.place_order(&req("AAPL", Side::Buy, 1.0, Kind::Limit { limit: 100.0 }, "dep-1")).unwrap();
    // A restart re-runs the half-finished wake-up with the same client id.
    let again = m.broker().place_order(&req("AAPL", Side::Buy, 1.0, Kind::Limit { limit: 100.0 }, "dep-1")).unwrap();
    assert_eq!(first.id, again.id);
    assert_eq!(m.posts().len(), 1);
}

#[test]
fn an_order_past_the_first_page_is_still_found() {
    let m = Mock::start();
    let mut b = m.broker();
    for i in 0..30 {
        b.place_order(&req("AAPL", Side::Buy, 1.0, Kind::Limit { limit: 100.0 }, &format!("dep-{i}"))).unwrap();
    }
    assert_eq!(b.open_orders().unwrap().len(), 30, "Tradier gives 25 unless asked for more");

    let mut small = m.connection();
    for e in [Some(&mut small.mapping.open_orders), small.mapping.order_by_client_id.as_mut()].into_iter().flatten() {
        e.paging.as_mut().unwrap().per_page = 7;
    }
    let mut b = RestBroker::connect(&small, &env_only(&env)).unwrap();
    assert_eq!(b.open_orders().unwrap().len(), 30);
    b.place_order(&req("AAPL", Side::Buy, 1.0, Kind::Limit { limit: 100.0 }, "dep-29")).unwrap();
    assert_eq!(m.posts().len(), 30, "the last order was found, not sent again");
}

#[test]
fn a_lost_reply_is_recovered_by_tag_and_never_resent() {
    let m = Mock::start();
    m.st.lock().unwrap().lose_reply = true;
    let mut b = m.broker();
    let o = b.place_order(&req("AAPL", Side::Buy, 1.0, Kind::Limit { limit: 100.0 }, "dep-9")).unwrap();
    assert_eq!((o.client_id.as_str(), o.state), ("dep-9", OrderState::Open));
    assert_eq!(m.posts().len(), 1, "the POST is never retried");
}

#[test]
fn rejections_after_acceptance_show_as_rejected_orders() {
    let m = Mock::start();
    m.st.lock().unwrap().status = Some("rejected".into());
    let mut b = m.broker();
    let o = b.place_order(&req("AAPL", Side::Buy, 1.0, Kind::Market, "dep-1")).unwrap();
    assert_eq!((o.state, o.message.as_str()), (OrderState::Rejected, "Order rejected by the exchange"));
}

#[test]
fn open_orders_are_only_the_working_ones_and_cancel_reads_back() {
    let m = Mock::start();
    let mut b = m.broker();
    b.place_order(&req("AAPL", Side::Buy, 1.0, Kind::Market, "a")).unwrap(); // fills
    let resting = b.place_order(&req("AAPL", Side::Buy, 1.0, Kind::Limit { limit: 1.0 }, "b")).unwrap();
    let open = b.open_orders().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].client_id, "b");
    assert_eq!(b.cancel_order(&resting.id).unwrap().state, OrderState::Canceled);
    assert!(b.open_orders().unwrap().is_empty());
    assert!(b.cancel_order("1; DROP").is_err());
}

#[test]
fn bad_credentials_are_an_auth_error_and_secrets_never_leak() {
    let m = Mock::start();
    let c = m.connection();
    let mut b = RestBroker::connect(&c, &env_only(&|n| if n == "TRADIER_TOKEN" { Some("wrong-token-999".into()) } else { env(n) })).unwrap();
    let e = b.account().unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth);
    assert!(e.message.contains("sandbox and live tokens differ"), "{}", e.message);
    assert!(!e.message.contains("wrong-token-999"), "{}", e.message);
    let missing = RestBroker::connect(&c, &|_| None).err().unwrap();
    assert!(missing.message.contains("TRADIER_"), "{}", missing.message);
    // an account number that is not one is refused before anything is sent
    let odd = RestBroker::connect(&c, &env_only(&|n| if n == "TRADIER_ACCOUNT" { Some("VA1/../x".into()) } else { env(n) })).err().unwrap();
    assert_eq!(odd.kind, ErrorKind::Auth);
    assert!(!odd.message.contains("VA1/../x"), "{}", odd.message);
    assert!(m.log().iter().all(|l| !l.contains("x")), "{:?}", m.log());
}

#[test]
fn the_guard_prices_options_per_contract_and_blocks_uncovered_shorts() {
    let m = Mock::start();
    m.quote(CALL, 3.0, 3.2, 3.1);
    m.quote(CALL2, 1.0, 1.2, 1.1);
    let limits = Limits { max_order_value: Some(1000.0), max_position_value: Some(5000.0), ..Default::default() };
    let kill = KillSwitch::default();
    let mut g = Guarded::new(m.broker(), limits, kill.clone()).unwrap();
    // 4 contracts x 100 x 3.2 = 1280: over the 1000 limit although "4 x 3.2" looks small.
    assert_eq!(g.place_order(&req(CALL, Side::Buy, 4.0, Kind::Market, "a")).unwrap_err().kind, ErrorKind::Blocked);
    assert!(g.place_order(&req(CALL, Side::Buy, 3.0, Kind::Market, "b")).is_ok());
    // Selling an option the account does not hold would be a naked short.
    assert_eq!(g.place_order(&req(CALL2, Side::Sell, 1.0, Kind::Market, "c")).unwrap_err().kind, ErrorKind::Blocked);
    let spread = |id: &str, short_qty: f64| MultiLegRequest {
        underlying: "SPY".into(),
        legs: vec![Leg::new(CALL, Side::Buy, 1.0), Leg::new(CALL2, Side::Sell, short_qty)],
        price: NetPrice::Debit { price: 2.0 },
        tif: Tif::Day,
        client_id: id.into(),
    };
    // 1x2 ratio: one short call is uncovered.
    assert!(g.place_multileg(&spread("d", 2.0)).unwrap_err().message.contains("uncovered"));
    // A covered vertical: worst case 10 wide x 100 = 1000, within the limit.
    assert!(g.place_multileg(&spread("e", 1.0)).is_ok());
    kill.trip();
    assert!(g.place_multileg(&spread("f", 1.0)).unwrap_err().message.contains("kill switch"));
    assert_eq!(m.posts().len(), 2, "blocked orders never reach Tradier");
}

#[test]
fn the_example_files_parse_as_tradier_connections() {
    for (file, env_names, environment) in [
        ("tradier.json:tradier-sandbox", vec!["TRADIER_ACCOUNT", "TRADIER_TOKEN"], Environment::Paper),
        ("tradier-live.json.example:tradier-live", vec!["TRADIER_LIVE_ACCOUNT", "TRADIER_LIVE_TOKEN"], Environment::Live),
    ] {
        let (f, name) = file.split_once(':').unwrap();
        let v = common::connection(f, name);
        let c = ConnectionSpec::load(&v, &|api| Ok(mapping(api))).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert!(c.mapping.api == "tradier" && c.supports_options() && c.mapping.supports_multileg());
        assert_eq!((c.env_names(), c.environment()), (env_names.iter().map(|s| s.to_string()).collect::<Vec<_>>(), environment));
        assert!(c.limits().max_order_value.is_some() && c.limits().max_position_value.is_some());
        let host = if environment == Environment::Live { "api.tradier.com" } else { "sandbox.tradier.com" };
        assert_eq!(c.hosts(), [host]);
    }
}

#[test]
fn contract_sizes_and_expiries_come_from_the_brokerage() {
    let m = Mock::start();
    // an adjusted contract: 150 shares, not 100
    m.quote(CALL, 3.0, 3.2, 3.1);
    m.contract(CALL, 150.0, "2025-01-17");
    m.quote("SPY", 499.0, 501.0, 500.0);
    let mut b = m.broker();
    let q = b.quote(CALL).unwrap();
    assert_eq!((q.contract_size, q.expires_at.as_deref(), q.multiplier()), (Some(150.0), Some("2025-01-17"), 150.0));
    let s = b.quote("SPY").unwrap();
    assert_eq!((s.contract_size, s.multiplier()), (None, 1.0));
    // average cost per unit uses the reported size: 2 contracts that cost 900 in total cost 3 each
    m.hold(CALL, 2.0, 900.0);
    let p = b.positions().unwrap();
    assert_eq!(p[0].avg_cost, 3.0);
    // the guard values an order with it: 3 x 150 x 3.2 = 1440, over a 1000 limit (3 x 100 x 3.2 = 960 would pass)
    let limits = Limits { max_order_value: Some(1000.0), ..Default::default() };
    let mut g = Guarded::new(m.broker(), limits, KillSwitch::default()).unwrap();
    assert_eq!(g.place_order(&req(CALL, Side::Buy, 3.0, Kind::Limit { limit: 3.2 }, "adj")).unwrap_err().kind, ErrorKind::Blocked);
}

#[test]
fn expirations_and_strikes_come_from_the_option_endpoints() {
    let m = Mock::start();
    let mut b = m.broker();
    let e = b.option_expirations("SPY").unwrap();
    assert_eq!(e, ["2025-01-17", "2025-02-21", "2025-01-10"]);
    assert_eq!(b.option_expirations("ONE").unwrap(), ["2025-01-17"], "a single date is not a list");
    assert!(b.option_expirations("NONE").unwrap().is_empty());
    assert_eq!(b.option_strikes("SPY", "2025-01-17").unwrap(), [490.0, 495.0, 500.0, 505.0, 510.0]);
    assert!(b.option_strikes("SPY", "2025-01-24").unwrap().is_empty());
    assert_eq!(b.option_strikes("SPY", "soon").unwrap_err().kind, ErrorKind::Rejected);
    assert_eq!(b.option_expirations("SPY&x=1").unwrap_err().kind, ErrorKind::Rejected);
    let target = options::days_from_civil(2025, 1, 12);
    let mut strikes = |exp: &str| b.option_strikes("SPY", exp);
    let o = options::choose("SPY", options::Right::Call, 502.0, target, &e, &mut strikes).unwrap();
    assert_eq!(o.occ(), "SPY250117C00500000");
    let log = m.log();
    assert!(log.iter().any(|l| l.starts_with("GET /v1/markets/options/strikes?") && l.contains("symbol=SPY") && l.contains("expiration=2025-01-17")), "{log:?}");
    assert!(log.iter().all(|l| l.starts_with("GET")));
}

#[test]
fn the_option_chain_comes_from_one_request_with_greeks() {
    let m = Mock::start();
    let mut b = m.broker();
    let chain = b.option_chain("SPY", "2025-01-17").unwrap();
    let syms: Vec<&str> = chain.iter().map(|q| q.symbol.as_str()).collect();
    assert_eq!(syms, ["SPY250117C00495000", "SPY250117C00500000", "SPY250117P00500000"], "sorted by strike, calls first");
    let call = &chain[1];
    assert_eq!((call.right, call.strike, call.bid, call.ask, call.volume, call.open_interest), (options::Right::Call, 500.0, 5.0, 5.2, Some(300.0), Some(5100.0)));
    assert_eq!((call.iv, call.greeks.unwrap().delta, call.greeks_source.as_str()), (Some(0.179), 0.52, "broker"));
    assert_eq!(chain[2].greeks.unwrap().theta, -0.21);
    // No greeks from the brokerage: none are made up here.
    assert_eq!((chain[0].iv, chain[0].greeks, chain[0].last, chain[0].greeks_source.as_str()), (None, None, 0.0, ""));
    // A lone contract is still a chain; nothing listed is an empty one.
    assert_eq!(b.option_chain("ONE", "2025-01-17").unwrap().len(), 1);
    assert!(b.option_chain("NONE", "2025-01-17").unwrap().is_empty());
    assert_eq!(b.option_chain("SPY", "soon").unwrap_err().kind, ErrorKind::Rejected);
    assert!(m.log().iter().any(|l| l.starts_with("GET /v1/markets/options/chains?") && l.contains("greeks=true")));
}

/// A mapping saved before `option_chain` existed builds the chain one quote at a time. A
/// contract with no bid, ask or last is left out; it must not fail the whole chain.
#[test]
fn a_chain_built_from_quotes_skips_contracts_with_no_price() {
    let m = Mock::start();
    m.quote("SPY250117C00500000", 5.0, 5.2, 5.1);
    m.quote("SPY250117P00500000", 0.0, 0.0, 0.0); // listed, but nobody bids, offers or trades it
    let v = json!({"name": "t", "mapping": "tradier", "credentials": {"token": "TRADIER_TOKEN", "account": "TRADIER_ACCOUNT"}, "base_url": m.url});
    let mut old = mapping("tradier");
    old.as_object_mut().unwrap().remove("option_chain");
    let conn = ConnectionSpec::load(&v, &|_| Ok(old.clone())).unwrap();
    let mut b = RestBroker::connect(&conn, &env_only(&env)).unwrap();
    let chain = b.option_chain("SPY", "2025-01-17").unwrap();
    let syms: Vec<&str> = chain.iter().map(|q| q.symbol.as_str()).collect();
    assert_eq!(syms, ["SPY250117C00500000"]);
    assert!(m.log().iter().all(|l| !l.contains("/options/chains")), "the one-request chain must not be used");
}
