//! A stand-in brokerage that is reached over MCP and opened with a browser sign-in,
//! for tests and `ezt-fakebroker --flavor mcp`.
//!
//! Its tools have the names and shapes third parties describe for Robinhood's trading
//! server. It is an *imitation written from public descriptions*: it is not that service,
//! and passing against it does not show that the real one behaves the same.
//!
//! Its sign-in page asks nobody anything: it sends the browser straight back.

use crate::fake::{cannot_fund, every_order, pairs, read, Req};
use crate::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const MCP: &str = "/mcp/trading";

#[derive(Default)]
struct Odd {
    /// Place the next order, then break the connection off without a reply.
    lose_reply: bool,
    /// Answer the next N tool calls with this failure.
    fail_text: Option<(u32, String)>,
    /// Answer as an event stream, with a notice before the answer.
    stream: bool,
    /// The order tool wants one more argument than it used to.
    changed_order_tool: bool,
    /// Accept only a sign-in that returns to this computer.
    only_local: bool,
    /// The sign-in page says no.
    refuse: bool,
    no_pkce: bool,
}

struct State {
    account: String,
    paper: PaperBroker,
    odd: Odd,
    sessions: BTreeSet<String>,
    counter: u64,
    clients: BTreeMap<String, Vec<String>>,
    /// code -> (client, redirect, challenge, resource)
    codes: BTreeMap<String, (String, String, String, String)>,
    access: BTreeSet<String>,
    refresh: BTreeSet<String>,
    /// Tools called, in order.
    log: Vec<String>,
    /// The arguments of the last order.
    last_order: Value,
    page: usize,
}

pub struct FakeMcp {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
}

impl FakeMcp {
    pub fn start(account: &str, cash: f64) -> FakeMcp {
        Self::start_on("127.0.0.1:0", account, cash)
    }

    pub fn start_on(bind: &str, account: &str, cash: f64) -> FakeMcp {
        let listener = TcpListener::bind(bind).expect("bind");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(State {
            account: account.into(),
            paper: PaperBroker::new(cash, 0.0),
            odd: Odd::default(),
            sessions: BTreeSet::new(),
            counter: 0,
            clients: BTreeMap::new(),
            codes: BTreeMap::new(),
            access: BTreeSet::new(),
            refresh: BTreeSet::new(),
            log: vec![],
            last_order: Value::Null,
            page: 50,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (st, sp) = (state.clone(), stop.clone());
        std::thread::spawn(move || {
            while !sp.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((s, _)) => {
                        let st = st.clone();
                        std::thread::spawn(move || {
                            let _ = handle(s, addr, &st);
                        });
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        });
        FakeMcp { addr, stop, state }
    }

    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    /// The address of the MCP server.
    pub fn url(&self) -> String {
        format!("http://{}{MCP}", self.addr)
    }
    pub fn price(&self, symbol: &str, price: f64) {
        self.with(|s| s.paper.set_price(symbol, price));
    }
    pub fn bar(&self, symbol: &str, open: f64, high: f64, low: f64, close: f64) {
        self.with(|s| s.paper.on_bar(&BTreeMap::from([(symbol.to_owned(), Candle { open, high, low, close })])));
    }
    pub fn positions(&self) -> Vec<Position> {
        self.with(|s| s.paper.positions().unwrap())
    }
    /// The tools called so far.
    pub fn calls(&self) -> Vec<String> {
        self.with(|s| s.log.clone())
    }
    pub fn last_order(&self) -> Value {
        self.with(|s| s.last_order.clone())
    }
    /// A token as a finished sign-in would give one.
    pub fn grant(&self) -> String {
        self.with(|s| s.tokens().0)
    }
    /// Access tokens stop working, as they do after a while; refresh tokens still do.
    pub fn expire(&self) {
        self.with(|s| s.access.clear());
    }
    /// The user takes the permission back at the brokerage.
    pub fn revoke(&self) {
        self.with(|s| {
            s.access.clear();
            s.refresh.clear();
        });
    }
    pub fn end_sessions(&self) {
        self.with(|s| s.sessions.clear());
    }
    pub fn lose_next_reply(&self) {
        self.with(|s| s.odd.lose_reply = true);
    }
    pub fn fail_next(&self, n: u32, text: &str) {
        self.with(|s| s.odd.fail_text = Some((n, text.into())));
    }
    pub fn stream(&self, on: bool) {
        self.with(|s| s.odd.stream = on);
    }
    pub fn change_order_tool(&self) {
        self.with(|s| s.odd.changed_order_tool = true);
    }
    pub fn only_local(&self) {
        self.with(|s| s.odd.only_local = true);
    }
    pub fn refuse_sign_in(&self, on: bool) {
        self.with(|s| s.odd.refuse = on);
    }
    pub fn without_pkce(&self) {
        self.with(|s| s.odd.no_pkce = true);
    }
    pub fn page_size(&self, n: usize) {
        self.with(|s| s.page = n);
    }
}

impl Drop for FakeMcp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl State {
    fn new_id(&mut self, what: &str) -> String {
        self.counter += 1;
        format!("{what}-{:04}-stand-in", self.counter)
    }
    fn tokens(&mut self) -> (String, String) {
        let (a, r) = (self.new_id("tok-access"), self.new_id("tok-refresh"));
        self.access.insert(a.clone());
        self.refresh.insert(r.clone());
        (a, r)
    }
}

struct Reply {
    code: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

fn reply(code: u16, v: Value) -> Reply {
    Reply { code, headers: vec![("Content-Type", "application/json".into())], body: if v.is_null() { String::new() } else { v.to_string() } }
}

fn handle(mut s: TcpStream, addr: SocketAddr, st: &Mutex<State>) -> std::io::Result<()> {
    let req = read(&s)?;
    // `None`: the connection breaks off.
    let Some(r) = route(&mut st.lock().unwrap(), &format!("http://{addr}"), &req) else { return Ok(()) };
    let head: String = r.headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    write!(s, "HTTP/1.1 {} X\r\n{head}Content-Length: {}\r\nConnection: close\r\n\r\n{}", r.code, r.body.len(), r.body)
}

fn base64url(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..=c.len() {
            out.push(A[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    out
}

fn percent(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn route(st: &mut State, base: &str, r: &Req) -> Option<Reply> {
    let get = |k: &str| r.query.get(k).cloned().unwrap_or_default();
    Some(match (r.method.as_str(), r.path.as_str()) {
        ("GET", "/.well-known/oauth-protected-resource/mcp/trading") => reply(200, json!({ "resource": format!("{base}{MCP}"), "authorization_servers": [format!("{base}/auth")], "scopes_supported": ["trade"] })),
        ("GET", "/.well-known/oauth-authorization-server/auth") => {
            let mut v = json!({
                "issuer": format!("{base}/auth"), "authorization_endpoint": format!("{base}/auth/authorize"), "token_endpoint": format!("{base}/auth/token"),
                "registration_endpoint": format!("{base}/auth/register"), "code_challenge_methods_supported": ["S256"],
                "grant_types_supported": ["authorization_code", "refresh_token"], "token_endpoint_auth_methods_supported": ["none"],
            });
            if st.odd.no_pkce {
                v.as_object_mut().unwrap().remove("code_challenge_methods_supported");
            }
            reply(200, v)
        }
        ("POST", "/auth/register") => {
            let b: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
            let uris: Vec<String> = b["redirect_uris"].as_array().into_iter().flatten().filter_map(|u| u.as_str().map(str::to_owned)).collect();
            if uris.is_empty() || (st.odd.only_local && uris.iter().any(|u| !crate::mapping::is_local(u))) {
                return Some(reply(400, json!({ "error": "invalid_redirect_uri", "error_description": "only addresses on this computer are accepted" })));
            }
            let id = st.new_id("client");
            st.clients.insert(id.clone(), uris.clone());
            reply(201, json!({ "client_id": id, "redirect_uris": uris, "token_endpoint_auth_method": "none" }))
        }
        ("GET", "/auth/authorize") => {
            let (client, redirect) = (get("client_id"), get("redirect_uri"));
            if !st.clients.get(&client).is_some_and(|u| u.contains(&redirect)) {
                return Some(reply(400, json!({ "error": "invalid_request" })));
            }
            let ok = get("response_type") == "code" && get("code_challenge_method") == "S256" && get("resource") == format!("{base}{MCP}");
            let answer = if st.odd.refuse {
                "error=access_denied".to_owned()
            } else if !ok {
                "error=invalid_request".to_owned()
            } else {
                let code = st.new_id("code");
                st.codes.insert(code.clone(), (client, redirect.clone(), get("code_challenge"), get("resource")));
                format!("code={}", percent(&code))
            };
            let to = format!("{redirect}?{answer}&state={}&iss={}", percent(&get("state")), percent(&format!("{base}/auth")));
            Reply { code: 302, headers: vec![("Location", to)], body: String::new() }
        }
        ("POST", "/auth/token") => {
            let b = pairs(&r.body);
            let f = |k: &str| b.get(k).cloned().unwrap_or_default();
            let granted = match f("grant_type").as_str() {
                "authorization_code" => st.codes.remove(&f("code")).is_some_and(|(client, redirect, challenge, resource)| {
                    client == f("client_id") && redirect == f("redirect_uri") && resource == f("resource") && challenge == base64url(&Sha256::digest(f("code_verifier").as_bytes()))
                }),
                // Each refresh token works once.
                "refresh_token" => st.clients.contains_key(&f("client_id")) && st.refresh.remove(&f("refresh_token")),
                _ => false,
            };
            if !granted {
                return Some(reply(400, json!({ "error": "invalid_grant" })));
            }
            let (access, refresh) = st.tokens();
            reply(200, json!({ "access_token": access, "refresh_token": refresh, "token_type": "Bearer", "expires_in": 3600 }))
        }
        ("POST", MCP) => {
            let token = r.headers.get("authorization").and_then(|a| a.strip_prefix("Bearer ")).unwrap_or("");
            if !st.access.contains(token) {
                let ask = format!("Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource{MCP}\", scope=\"trade\"");
                return Some(Reply { code: 401, headers: vec![("WWW-Authenticate", ask)], body: String::new() });
            }
            return mcp(st, r);
        }
        _ => reply(404, json!({ "error": "not found" })),
    })
}

fn mcp(st: &mut State, r: &Req) -> Option<Reply> {
    let m: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
    let method = m["method"].as_str().unwrap_or("");
    let answer = |st: &State, v: Value, extra: Option<(&'static str, String)>| {
        let mut full = json!({ "jsonrpc": "2.0", "id": m["id"] });
        full.as_object_mut().unwrap().extend(v.as_object().cloned().unwrap_or_default());
        let mut out = reply(200, full.clone());
        if st.odd.stream {
            let notice = json!({ "jsonrpc": "2.0", "method": "notifications/message", "params": { "level": "info", "data": "working on it" } });
            out = Reply { code: 200, headers: vec![("Content-Type", "text/event-stream".into())], body: format!(": hello\n\nevent: message\ndata: {notice}\n\nid: 7\ndata: {full}\n\n") };
        }
        out.headers.extend(extra);
        out
    };
    if method == "initialize" {
        let id = st.new_id("session");
        st.sessions.insert(id.clone());
        let v = json!({ "result": { "protocolVersion": m["params"]["protocolVersion"], "capabilities": { "tools": {} }, "serverInfo": { "name": "stand-in", "version": "1" } } });
        return Some(answer(st, v, Some(("Mcp-Session-Id", id))));
    }
    if !r.headers.get("mcp-session-id").is_some_and(|s| st.sessions.contains(s)) {
        return Some(reply(404, Value::Null));
    }
    if !r.headers.contains_key("mcp-protocol-version") {
        return Some(reply(400, json!({ "message": "MCP-Protocol-Version is missing" })));
    }
    Some(match method {
        "notifications/initialized" => reply(202, Value::Null),
        // In two pages, so that reading only the first one shows.
        "tools/list" => {
            let all = tools(st);
            let (page, next) = if m["params"]["cursor"] == "2" { (&all[4..], None) } else { (&all[..4], Some("2")) };
            let mut v = json!({ "result": { "tools": page } });
            if let Some(n) = next {
                v["result"]["nextCursor"] = json!(n);
            }
            answer(st, v, None)
        }
        "tools/call" => {
            let (name, args) = (m["params"]["name"].as_str().unwrap_or("").to_owned(), m["params"]["arguments"].clone());
            st.log.push(name.clone());
            if let Some((n, text)) = st.odd.fail_text.take() {
                if n > 1 {
                    st.odd.fail_text = Some((n - 1, text.clone()));
                }
                return Some(answer(st, json!({ "result": { "isError": true, "content": [{ "type": "text", "text": text }] } }), None));
            }
            let Some(schema) = tools(st).into_iter().find(|t| t["name"] == name.as_str()).map(|t| t["inputSchema"].clone()) else {
                return Some(answer(st, json!({ "error": { "code": -32602, "message": format!("unknown tool {name}") } }), None));
            };
            let result = match bad_argument(&schema, &args) {
                Some(why) => Err(why),
                None => call(st, &name, &args),
            };
            if name == "place_equity_order" && std::mem::take(&mut st.odd.lose_reply) {
                return None;
            }
            let v = match result {
                // As text, the way the real server is said to answer.
                Ok(data) => json!({ "result": { "content": [{ "type": "text", "text": json!({ "data": data, "guide": "Show this to the user." }).to_string() }] } }),
                Err(why) => json!({ "result": { "isError": true, "content": [{ "type": "text", "text": why }] } }),
            };
            answer(st, v, None)
        }
        other => answer(st, json!({ "error": { "code": -32601, "message": format!("no method {other}") } }), None),
    })
}

fn tools(st: &State) -> Vec<Value> {
    let s = || json!({ "type": "string" });
    let tool = |name: &str, props: Value, required: &[&str]| json!({ "name": name, "description": "stand-in", "inputSchema": { "type": "object", "properties": props, "required": required, "additionalProperties": false } });
    let mut order = json!({
        "account_number": s(), "symbol": s(), "side": { "type": "string", "enum": ["buy", "sell"] }, "type": { "type": "string", "enum": ["market", "limit", "stop_market", "stop_limit"] },
        "quantity": s(), "dollar_amount": s(), "limit_price": s(), "stop_price": s(), "time_in_force": { "type": "string", "enum": ["gfd", "gtc"] }, "market_hours": s(), "ref_id": s(),
    });
    let mut needs = vec!["account_number", "symbol", "side", "type"];
    if st.odd.changed_order_tool {
        order["purpose"] = s();
        needs.push("purpose");
    }
    vec![
        tool("get_accounts", json!({}), &[]),
        tool("get_portfolio", json!({ "account_number": s() }), &["account_number"]),
        tool("get_equity_positions", json!({ "account_number": s(), "cursor": s() }), &["account_number"]),
        tool("get_equity_quotes", json!({ "symbols": { "type": "array", "items": s() } }), &["symbols"]),
        tool("get_equity_orders", json!({ "account_number": s(), "order_id": s(), "states": { "type": "array", "items": s() }, "symbol": s(), "cursor": s() }), &["account_number"]),
        tool("place_equity_order", order, &needs),
        tool("cancel_equity_order", json!({ "account_number": s(), "order_id": s() }), &["account_number", "order_id"]),
    ]
}

fn bad_argument(schema: &Value, args: &Value) -> Option<String> {
    let args = args.as_object()?;
    for need in schema["required"].as_array()? {
        if !args.contains_key(need.as_str()?) {
            return Some(format!("missing {need}"));
        }
    }
    for (k, v) in args {
        let p = &schema["properties"][k];
        let right = match p["type"].as_str() {
            Some("string") => v.is_string(),
            Some("array") => v.is_array(),
            _ => false,
        };
        if !right || p["enum"].as_array().is_some_and(|e| !e.contains(v)) {
            return Some(format!("bad value for {k}"));
        }
    }
    None
}

fn state(o: &Order) -> &'static str {
    match o.state {
        OrderState::Open => "confirmed",
        OrderState::Canceled => "cancelled",
        s => s.as_str(),
    }
}

fn order_view(o: &Order) -> Value {
    let (kind, limit, stop) = match o.kind {
        Kind::Market => ("market", None, None),
        Kind::Limit { limit } => ("limit", Some(limit.to_string()), None),
        Kind::Stop { stop } => ("stop_market", None, Some(stop.to_string())),
    };
    json!({
        "id": o.id, "symbol": o.symbol, "side": o.side.as_str(), "type": kind, "state": state(o), "quantity": o.qty.to_string(), "cumulative_quantity": o.filled_qty.to_string(),
        "average_price": (o.filled_qty > 0.0).then(|| o.avg_price.to_string()), "price": limit, "stop_price": stop, "time_in_force": if o.tif == Tif::Gtc { "gtc" } else { "gfd" }, "market_hours": "regular_hours",
    })
}

/// One page of `items` from where `cursor` says, and the cursor of the next page.
fn page(items: Vec<Value>, args: &Value, size: usize) -> (Vec<Value>, Option<String>) {
    let from: usize = args["cursor"].as_str().and_then(|c| c.strip_prefix("at=")).and_then(|c| c.parse().ok()).unwrap_or(0);
    let next = (from + size < items.len()).then(|| format!("at={}", from + size));
    (items.into_iter().skip(from).take(size).collect(), next)
}

fn call(st: &mut State, name: &str, a: &Value) -> std::result::Result<Value, String> {
    let s = |k: &str| a[k].as_str().unwrap_or("").to_owned();
    if a.get("account_number").is_some_and(|x| *x != st.account.as_str()) {
        return Err("no such account".into());
    }
    Ok(match name {
        "get_portfolio" => {
            let x = st.paper.account().unwrap();
            json!({ "cash": x.cash.to_string(), "total_value": x.equity.to_string(), "currency": "USD", "buying_power": { "buying_power": x.buying_power.to_string() } })
        }
        "get_equity_positions" => {
            let all = st.paper.positions().unwrap().iter().map(|p| json!({ "symbol": p.symbol, "quantity": p.qty.to_string(), "average_buy_price": p.avg_cost.to_string(), "shares_available_for_sells": p.qty.to_string() })).collect();
            let (positions, next) = page(all, a, st.page);
            json!({ "positions": positions, "next_cursor": next })
        }
        "get_equity_quotes" => {
            let mut out = vec![];
            for sym in a["symbols"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                if let Ok(q) = st.paper.quote(sym) {
                    out.push(json!({ "quote": { "symbol": sym, "last_trade_price": q.last.to_string(), "bid_price": (q.bid - 0.01).to_string(), "ask_price": (q.ask + 0.01).to_string(), "state": "active" } }));
                }
            }
            json!({ "results": out })
        }
        "get_equity_orders" => {
            let states: Vec<&str> = a["states"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let mut all = every_order(&mut st.paper);
            all.reverse();
            let all = all.iter().filter(|o| (states.is_empty() || states.contains(&state(o))) && a.get("order_id").map_or(true, |id| *id == o.id.as_str())).map(order_view).collect();
            let (orders, next) = page(all, a, st.page);
            json!({ "orders": orders, "next_cursor": next })
        }
        "place_equity_order" => {
            st.last_order = a.clone();
            let n = |k: &str| a[k].as_str().and_then(|x| x.parse::<f64>().ok());
            let kind = match s("type").as_str() {
                "market" => Kind::Market,
                "limit" => Kind::Limit { limit: n("limit_price").ok_or("missing limit_price")? },
                "stop_market" => Kind::Stop { stop: n("stop_price").ok_or("missing stop_price")? },
                other => return Err(format!("order type {other} is not supported")),
            };
            let qty = n("quantity").ok_or("missing quantity")?;
            if qty.fract() != 0.0 && kind != Kind::Market {
                return Err("fractional shares only trade as market orders".into());
            }
            let req = OrderRequest { symbol: s("symbol"), side: if s("side") == "sell" { Side::Sell } else { Side::Buy }, qty, kind, tif: if s("time_in_force") == "gtc" { Tif::Gtc } else { Tif::Day }, client_id: s("ref_id") };
            if cannot_fund(&mut st.paper, &req) {
                return Err("Not enough buying power".into());
            }
            match st.paper.place_order(&req) {
                Ok(o) if o.state != OrderState::Rejected => json!({ "order": order_view(&o) }),
                Ok(o) => return Err(format!("order rejected: {}", o.message)),
                Err(e) => return Err(e.message),
            }
        }
        "cancel_equity_order" => match st.paper.cancel_order(&s("order_id")) {
            Ok(_) => json!({ "cancelled": true }),
            Err(e) => return Err(e.message),
        },
        other => return Err(format!("{other} is not part of the stand-in")),
    })
}
