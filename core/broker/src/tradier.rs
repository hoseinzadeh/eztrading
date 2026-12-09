//! A native adapter for Tradier's brokerage API: shares, single options and
//! multi-leg option spreads.
//!
//! The declarative [`RestBroker`] cannot express options (Tradier needs
//! `buy_to_open`/`sell_to_close` sides and indexed leg fields), so Tradier gets
//! its own small adapter. It is configured by a connection file like any other
//! (`"adapter": "tradier"`, see `docs/tradier.md`); the token and account number
//! come from the environment and never from the file.
//!
//! What it does on top of the plain API:
//!
//! * **Open or close is worked out for you.** A strategy says buy or sell; the
//!   adapter reads the position and sends `buy_to_open`, `sell_to_close`... An
//!   order that would turn a long into a short (or the reverse) in one go is
//!   refused, and so is an equity sell that would open a short sale.
//! * **No duplicate orders.** Every order carries our client id as its Tradier
//!   `tag`. Before placing, the adapter checks whether today's orders already have
//!   that tag (a restart that re-runs a half-finished wake-up then finds the order
//!   instead of placing it twice). After an outage it looks again before reporting
//!   the outcome as unknown.
//! * **Sandbox by default.** A `paper` connection talks to `sandbox.tradier.com` and
//!   can never be pointed at the real-money host; `live` needs its own file plus
//!   the server's live-trading gate.

use crate::options::{is_option, underlying, Leg, MultiLegRequest, NetPrice};
use crate::*;
use reqwest::blocking::Client;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

pub const SANDBOX_URL: &str = "https://sandbox.tradier.com";
pub const LIVE_URL: &str = "https://api.tradier.com";

/// A `brokers/<name>.json` file with `"adapter": "tradier"`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TradierSpec {
    pub name: String,
    /// Always `tradier`.
    pub adapter: String,
    #[serde(default)]
    pub description: String,
    /// `paper` (Tradier sandbox) or `live` (real money).
    pub environment: Environment,
    /// Normally `${TRADIER_TOKEN}`: the access token, read from the environment.
    pub token: String,
    /// Normally `${TRADIER_ACCOUNT}`: the account number, read from the environment.
    pub account: String,
    /// Only for tests against a local stand-in; defaults to the sandbox or live host.
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub limits: Limits,
}

impl TradierSpec {
    pub fn parse(v: &Value) -> std::result::Result<TradierSpec, String> {
        let spec: TradierSpec = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        spec.check()?;
        Ok(spec)
    }

    fn check(&self) -> std::result::Result<(), String> {
        if self.adapter != "tradier" {
            return Err("`adapter` must be `tradier`".into());
        }
        if self.name.trim().is_empty() || !self.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err("`name` must be letters, digits, `-` or `_`".into());
        }
        if self.environment == Environment::Simulated {
            return Err("`environment` must be `paper` (Tradier sandbox) or `live`".into());
        }
        for (what, v) in [("token", &self.token), ("account", &self.account)] {
            if !v.contains("${") {
                return Err(format!("`{what}` must be an environment placeholder such as `${{TRADIER_{}}}`; never put the value in the file", what.to_uppercase()));
            }
        }
        let base = self.base_url();
        let host = base.split("://").nth(1).unwrap_or("").split(['/', ':']).next().unwrap_or("").to_lowercase();
        match self.environment {
            Environment::Live if base != LIVE_URL => return Err(format!("a live Tradier connection must use {LIVE_URL}")),
            Environment::Paper if host == "api.tradier.com" => {
                return Err("a paper connection cannot point at api.tradier.com (real money); use environment `live` for that".into())
            }
            _ => {}
        }
        let local = host == "127.0.0.1" || host == "localhost";
        if !(base.starts_with("https://") || (base.starts_with("http://") && local)) {
            return Err("`base_url` must use https (plain http only for a local test server)".into());
        }
        Ok(())
    }

    pub fn base_url(&self) -> String {
        match (&self.base_url, self.environment) {
            (Some(b), _) => b.trim_end_matches('/').to_owned(),
            (None, Environment::Live) => LIVE_URL.into(),
            (None, _) => SANDBOX_URL.into(),
        }
    }

    pub fn env_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        crate::rest::collect_env(&json!([self.token, self.account]), &mut out);
        out.sort();
        out.dedup();
        out
    }
}

pub struct TradierBroker {
    spec: TradierSpec,
    token: String,
    account: String,
    base: String,
    client: Option<Client>,
    notes: Vec<String>,
}

impl TradierBroker {
    /// Build a connection from a parsed file; `env` supplies `${NAME}` placeholders
    /// (only in `token` and `account`).
    pub fn connect(raw: &Value, env: &dyn Fn(&str) -> Option<String>) -> Result<TradierBroker> {
        let spec = TradierSpec::parse(raw).map_err(|e| BrokerError::rejected(format!("invalid Tradier connection: {e}")))?;
        let mut secrets = Vec::new();
        let resolve = |s: &str, secrets: &mut Vec<String>| -> Result<String> {
            let v = crate::rest::resolve_env(&json!(s), env, secrets).map_err(|e| BrokerError::new(ErrorKind::Auth, e))?;
            Ok(v.as_str().unwrap_or_default().trim().to_owned())
        };
        let token = resolve(&spec.token, &mut secrets)?;
        let account = resolve(&spec.account, &mut secrets)?;
        if account.is_empty() || !account.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(BrokerError::new(ErrorKind::Auth, "the Tradier account number must be letters and digits only"));
        }
        let base = spec.base_url();
        Ok(TradierBroker { spec, token, account, base, client: None, notes: Vec::new() })
    }

    pub fn spec(&self) -> &TradierSpec {
        &self.spec
    }

    fn redact(&self, mut s: String) -> String {
        for sec in [&self.token, &self.account] {
            if !sec.is_empty() {
                s = s.replace(sec.as_str(), "***");
            }
        }
        s
    }

    fn client(&mut self) -> Result<Client> {
        if self.client.is_none() {
            let t = Duration::from_secs(self.spec.timeout_secs.unwrap_or(15).clamp(1, 120));
            let c = Client::builder()
                .timeout(t)
                .connect_timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("ezt-broker/0.1")
                .build()
                .map_err(|e| BrokerError::unavailable(format!("http client: {e}")))?;
            self.client = Some(c);
        }
        Ok(self.client.clone().unwrap())
    }

    fn acct(&self, rest: &str) -> String {
        format!("/v1/accounts/{}{rest}", self.account)
    }

    /// One exchange with Tradier. Reads are retried once on an outage; writes never are.
    fn send(&mut self, method: Method, path: &str, query: &[(&str, String)], form: Option<&[(String, String)]>) -> Result<Value> {
        let url = format!("{}{path}", self.base);
        let attempts = if method == Method::GET { 2 } else { 1 };
        let mut last = BrokerError::unavailable("no attempt made");
        for _ in 0..attempts {
            let client = self.client()?;
            let mut rq = client.request(method.clone(), &url).bearer_auth(&self.token).header("Accept", "application/json");
            if !query.is_empty() {
                rq = rq.query(query);
            }
            if let Some(f) = form {
                rq = rq.form(f);
            }
            let resp = match rq.send() {
                Ok(r) => r,
                Err(e) => {
                    last = BrokerError::unavailable(self.redact(format!("cannot reach Tradier: {}", e.without_url())));
                    continue;
                }
            };
            let status = resp.status();
            let raw = resp.text().unwrap_or_default();
            let parsed: Value = if raw.trim().is_empty() { Value::Null } else { serde_json::from_str(&raw).unwrap_or(Value::String(raw.clone())) };
            if status.is_success() {
                return Ok(parsed);
            }
            let detail = self.redact(error_text(&parsed, &raw));
            let err = match status.as_u16() {
                401 | 403 => BrokerError::new(ErrorKind::Auth, format!("{status}: {detail} (check the token, and that it belongs to this environment: sandbox and live tokens differ)")),
                429 | 500..=599 => BrokerError::unavailable(format!("{status}: {detail}")),
                _ => BrokerError::rejected(detail),
            };
            if err.kind == ErrorKind::Unavailable {
                last = err;
                continue;
            }
            return Err(err);
        }
        Err(last)
    }

    fn get(&mut self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        self.send(Method::GET, path, query, None)
    }

    fn held(&mut self, symbol: &str) -> Result<f64> {
        Ok(self.positions()?.iter().filter(|p| p.symbol == symbol).map(|p| p.qty).sum())
    }

    /// Today's orders (and open GTC ones), with their tags.
    fn all_orders(&mut self) -> Result<Vec<Value>> {
        let reply = self.get(&self.acct("/orders"), &[("includeTags", "true".into())])?;
        Ok(list(reply.get("orders").and_then(|o| o.get("order"))))
    }

    /// An order we already placed under this client id, if Tradier has one.
    fn find_tagged(&mut self, tag: &str) -> Result<Option<Order>> {
        let found = self.all_orders()?.into_iter().find(|o| o.get("tag").and_then(text).as_deref() == Some(tag));
        found.map(|o| parse_order(&o)).transpose()
    }

    /// Place a form; returns the order as Tradier reports it right after.
    fn submit(&mut self, client_id: &str, form: Vec<(String, String)>) -> Result<Order> {
        let tag = tag_of(client_id);
        if let Some(existing) = self.find_tagged(&tag)? {
            self.notes.push(format!("order {client_id} was already placed (Tradier order {}); not sending it again", existing.id));
            return Ok(Order { client_id: client_id.to_owned(), ..existing });
        }
        let sent = self.send(Method::POST, &self.acct("/orders"), &[], Some(&form));
        let reply = match sent {
            Ok(r) => r,
            Err(e) if e.kind == ErrorKind::Unavailable => {
                // Unknown outcome: it may have been accepted. Look before giving up.
                if let Ok(Some(o)) = self.find_tagged(&tag) {
                    return Ok(Order { client_id: client_id.to_owned(), ..o });
                }
                return Err(BrokerError::unavailable(format!("{} (the order may or may not have been placed; client id {client_id})", e.message)));
            }
            Err(e) => return Err(e),
        };
        let id = reply.pointer("/order/id").and_then(text).ok_or_else(|| BrokerError::unavailable(format!("Tradier's reply has no order id: {}", short(&reply))))?;
        // Tradier answers 200 before its own checks finish; read the order back for its real state.
        match self.order(&id) {
            Ok(o) => Ok(Order { client_id: client_id.to_owned(), ..o }),
            Err(e) => {
                self.notes.push(format!("order {id} placed, but reading it back failed: {e}"));
                Err(BrokerError::unavailable(format!("order {id} was placed but its state could not be read ({e}); client id {client_id}")))
            }
        }
    }
}

fn short(v: &Value) -> String {
    v.to_string().chars().take(200).collect()
}

/// Tradier tags allow letters, digits and `-`, up to 255 characters.
fn tag_of(client_id: &str) -> String {
    client_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).take(255).collect()
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn number(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|x: &f64| x.is_finite())
}

/// Tradier answers a list as an array, a single object, or `"null"`.
fn list(v: Option<&Value>) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a.clone(),
        Some(o @ Value::Object(_)) => vec![o.clone()],
        _ => Vec::new(),
    }
}

/// A list of plain values: an array, one value, or `"null"`/missing (none).
fn scalars(v: Option<&Value>) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a.clone(),
        Some(Value::String(s)) if s == "null" => Vec::new(),
        Some(x @ (Value::String(_) | Value::Number(_))) => vec![x.clone()],
        _ => Vec::new(),
    }
}

fn check_root(underlying: &str) -> Result<()> {
    if underlying.is_empty() || underlying.len() > 10 || !underlying.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '/') {
        return Err(BrokerError::rejected(format!("`{underlying}` is not a symbol")));
    }
    Ok(())
}

fn error_text(parsed: &Value, raw: &str) -> String {
    let errs = list(parsed.pointer("/errors/error")).iter().chain(parsed.pointer("/errors/error").filter(|e| e.is_string())).filter_map(text).collect::<Vec<_>>();
    if !errs.is_empty() {
        return errs.join("; ").chars().take(300).collect();
    }
    for p in ["/fault/faultstring", "/error", "/message"] {
        if let Some(t) = parsed.pointer(p).and_then(text) {
            return t.chars().take(300).collect();
        }
    }
    raw.chars().take(200).collect()
}

fn state_of(raw: &str) -> (OrderState, String) {
    let s = match raw.to_lowercase().as_str() {
        "open" | "pending" | "ok" | "submitted" | "calculated" | "accepted_for_bidding" | "held" => OrderState::Open,
        "partially_filled" => OrderState::PartiallyFilled,
        "filled" => OrderState::Filled,
        "canceled" | "cancelled" => OrderState::Canceled,
        "expired" => OrderState::Expired,
        "rejected" | "error" => OrderState::Rejected,
        other => return (OrderState::Open, format!("unrecognised Tradier status `{other}`")),
    };
    (s, String::new())
}

fn side_of(raw: &str) -> Side {
    if raw.starts_with("sell") {
        Side::Sell
    } else {
        Side::Buy
    }
}

fn parse_order(v: &Value) -> Result<Order> {
    let id = v.get("id").and_then(text).ok_or_else(|| BrokerError::unavailable(format!("Tradier order without an id: {}", short(v))))?;
    let g = |k: &str| v.get(k).and_then(text).unwrap_or_default();
    let (state, mut message) = state_of(&g("status"));
    if let Some(why) = v.get("reason_description").and_then(text).filter(|s| !s.is_empty()) {
        message = why;
    }
    let price = number(v.get("price"));
    let kind = match g("type").as_str() {
        "limit" | "debit" | "credit" => Kind::Limit { limit: price.unwrap_or(0.0) },
        "stop" => Kind::Stop { stop: number(v.get("stop_price")).or(price).unwrap_or(0.0) },
        _ => Kind::Market,
    };
    let legs: Vec<Leg> = list(v.get("leg"))
        .iter()
        .map(|l| Leg {
            symbol: l.get("option_symbol").and_then(text).or_else(|| l.get("symbol").and_then(text)).unwrap_or_default(),
            side: side_of(&l.get("side").and_then(text).unwrap_or_default()),
            qty: number(l.get("quantity")).unwrap_or(0.0),
            price: number(l.get("avg_fill_price")).unwrap_or(0.0),
        })
        .collect();
    let side = match g("type").as_str() {
        "credit" => Side::Sell,
        "debit" => Side::Buy,
        _ => side_of(&g("side")),
    };
    Ok(Order {
        id,
        client_id: g("tag"),
        symbol: v.get("option_symbol").and_then(text).filter(|s| !s.is_empty()).unwrap_or_else(|| g("symbol")),
        side,
        qty: number(v.get("quantity")).unwrap_or(0.0),
        kind,
        tif: if g("duration") == "gtc" { Tif::Gtc } else { Tif::Day },
        state,
        filled_qty: number(v.get("exec_quantity")).unwrap_or(0.0),
        avg_price: number(v.get("avg_fill_price")).unwrap_or(0.0),
        fees: 0.0,
        message,
        legs,
    })
}

/// The Tradier side for buying or selling `qty` when the account holds `held`.
/// Never flips a position from long to short (or back) in one order.
fn tradier_side(symbol: &str, side: Side, qty: f64, held: f64) -> Result<&'static str> {
    let option = is_option(symbol);
    let eps = 1e-9;
    match side {
        Side::Buy if held >= -eps => Ok(if option { "buy_to_open" } else { "buy" }),
        Side::Buy if -held >= qty - eps => Ok(if option { "buy_to_close" } else { "buy_to_cover" }),
        Side::Sell if held >= qty - eps => Ok(if option { "sell_to_close" } else { "sell" }),
        Side::Sell if held <= eps && option => Ok("sell_to_open"),
        Side::Sell if held <= eps => Err(BrokerError::rejected(format!("selling {qty} `{symbol}` would be a short sale; this adapter does not open short stock positions"))),
        _ => Err(BrokerError::rejected(format!(
            "{} {qty} `{symbol}` would cross from {held} through zero; close the position first, then open the new one",
            side.as_str()
        ))),
    }
}

fn whole(qty: f64, what: &str) -> Result<String> {
    if !(qty.is_finite() && qty >= 1.0 && qty.fract() == 0.0) {
        return Err(BrokerError::rejected(format!("Tradier needs a whole number of {what}, not {qty}")));
    }
    Ok(format!("{}", qty as u64))
}

fn price_text(x: f64) -> String {
    format!("{}", (x * 100.0).round() / 100.0)
}

impl Broker for TradierBroker {
    fn name(&self) -> &str {
        &self.spec.name
    }

    fn environment(&self) -> Environment {
        self.spec.environment
    }

    fn account(&mut self) -> Result<Account> {
        let reply = self.get(&self.acct("/balances"), &[])?;
        let b = reply.get("balances").ok_or_else(|| BrokerError::unavailable(format!("Tradier's balances reply is not understood: {}", short(&reply))))?;
        let cash = number(b.get("total_cash")).ok_or_else(|| BrokerError::unavailable("Tradier's balances have no total_cash"))?;
        let equity = number(b.get("total_equity")).unwrap_or(cash);
        // Margin, pattern-day-trader and cash accounts report buying power in different places.
        let buying_power = number(b.pointer("/margin/stock_buying_power"))
            .or_else(|| number(b.pointer("/pdt/stock_buying_power")))
            .or_else(|| number(b.pointer("/cash/cash_available")))
            .unwrap_or(cash);
        Ok(Account { cash, equity, buying_power, currency: "USD".into() })
    }

    fn positions(&mut self) -> Result<Vec<Position>> {
        let reply = self.get(&self.acct("/positions"), &[])?;
        let mut out = Vec::new();
        for p in list(reply.get("positions").and_then(|p| p.get("position"))) {
            let Some(symbol) = p.get("symbol").and_then(text) else { continue };
            let qty = number(p.get("quantity")).unwrap_or(0.0);
            if qty.abs() < 1e-12 {
                continue;
            }
            let cost = number(p.get("cost_basis")).unwrap_or(0.0);
            let mult = crate::options::multiplier(&symbol);
            out.push(Position { avg_cost: (cost / (qty * mult)).abs(), market_value: 0.0, symbol, qty });
        }
        Ok(out)
    }

    fn quote(&mut self, symbol: &str) -> Result<Quote> {
        let reply = self.get("/v1/markets/quotes", &[("symbols", symbol.to_owned()), ("greeks", "false".into())])?;
        let Some(q) = list(reply.pointer("/quotes/quote")).into_iter().find(|q| q.get("symbol").and_then(text).as_deref() == Some(symbol)) else {
            return Err(BrokerError::rejected(format!("Tradier has no quote for `{symbol}`")));
        };
        let bid = number(q.get("bid")).filter(|x| *x > 0.0);
        let ask = number(q.get("ask")).filter(|x| *x > 0.0);
        let last = number(q.get("last")).filter(|x| *x > 0.0).or_else(|| bid.zip(ask).map(|(b, a)| (b + a) / 2.0));
        let Some(last) = last else {
            return Err(BrokerError::unavailable(format!("no price for `{symbol}` in Tradier's quote")));
        };
        Ok(Quote { symbol: symbol.into(), bid: bid.unwrap_or(last), ask: ask.unwrap_or(last), last })
    }

    fn find_by_client_id(&mut self, client_id: &str) -> Result<Option<Order>> {
        // Tradier lists today's orders and open GTC ones, so an older filled order is
        // not found; callers that must not send twice treat "none" from here as final
        // only for today.
        let tag = tag_of(client_id);
        self.find_tagged(&tag)
    }

    fn place_order(&mut self, req: &OrderRequest) -> Result<Order> {
        let option = is_option(&req.symbol);
        // Tradier trades whole shares. A strategy sized in fractions gets the whole part
        // (rounding down never buys or sells more than asked); contracts must be exact.
        let mut req_qty = req.qty;
        if !option && req_qty.is_finite() && req_qty.fract() != 0.0 && req_qty >= 1.0 {
            req_qty = req_qty.floor();
            self.notes.push(format!("{} {} `{}` rounded down to {req_qty}: Tradier trades whole shares", req.side.as_str(), req.qty, req.symbol));
        }
        let qty = whole(req_qty, if option { "contracts" } else { "shares" })?;
        let held = self.held(&req.symbol)?;
        let side = tradier_side(&req.symbol, req.side, req_qty, held)?;
        let mut form: Vec<(String, String)> = vec![("class".into(), if option { "option" } else { "equity" }.into())];
        form.push(("symbol".into(), underlying(&req.symbol)));
        if option {
            form.push(("option_symbol".into(), req.symbol.clone()));
        }
        form.push(("side".into(), side.into()));
        form.push(("quantity".into(), qty));
        match req.kind {
            Kind::Market => form.push(("type".into(), "market".into())),
            Kind::Limit { limit } => {
                form.push(("type".into(), "limit".into()));
                form.push(("price".into(), price_text(limit)));
            }
            Kind::Stop { stop } => {
                form.push(("type".into(), "stop".into()));
                form.push(("stop".into(), price_text(stop)));
            }
        }
        form.push(("duration".into(), if req.tif == Tif::Gtc { "gtc" } else { "day" }.into()));
        form.push(("tag".into(), tag_of(&req.client_id)));
        let o = self.submit(&req.client_id, form)?;
        Ok(Order { kind: req.kind, tif: req.tif, ..o })
    }

    fn place_multileg(&mut self, req: &MultiLegRequest) -> Result<Order> {
        req.validate()?;
        let positions = self.positions()?;
        let held = |s: &str| positions.iter().filter(|p| p.symbol == s).map(|p| p.qty).sum::<f64>();
        let mut form: Vec<(String, String)> = vec![("class".into(), "multileg".into()), ("symbol".into(), req.underlying.clone())];
        match req.price {
            NetPrice::Market => form.push(("type".into(), "market".into())),
            NetPrice::Even => form.push(("type".into(), "even".into())),
            NetPrice::Debit { price } => {
                form.push(("type".into(), "debit".into()));
                form.push(("price".into(), price_text(price)));
            }
            NetPrice::Credit { price } => {
                form.push(("type".into(), "credit".into()));
                form.push(("price".into(), price_text(price)));
            }
        }
        form.push(("duration".into(), if req.tif == Tif::Gtc { "gtc" } else { "day" }.into()));
        for (i, leg) in req.legs.iter().enumerate() {
            let side = tradier_side(&leg.symbol, leg.side, leg.qty, held(&leg.symbol))?;
            form.push((format!("option_symbol[{i}]"), leg.symbol.clone()));
            form.push((format!("side[{i}]"), side.into()));
            form.push((format!("quantity[{i}]"), whole(leg.qty, "contracts")?));
        }
        form.push(("tag".into(), tag_of(&req.client_id)));
        let o = self.submit(&req.client_id, form)?;
        let limit = match req.price {
            NetPrice::Debit { price } | NetPrice::Credit { price } => Kind::Limit { limit: price },
            _ => o.kind,
        };
        let legs = if o.legs.is_empty() { req.legs.clone() } else { o.legs.clone() };
        let qty = if o.qty > 0.0 { o.qty } else { req.legs.iter().map(|l| l.qty).fold(0.0, f64::max) };
        Ok(Order { symbol: req.underlying.clone(), kind: limit, tif: req.tif, legs, qty, ..o })
    }

    fn cancel_order(&mut self, id: &str) -> Result<Order> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            return Err(BrokerError::rejected(format!("`{id}` is not a Tradier order id")));
        }
        self.send(Method::DELETE, &self.acct(&format!("/orders/{id}")), &[], None)?;
        self.order(id)
    }

    fn order(&mut self, id: &str) -> Result<Order> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            return Err(BrokerError::rejected(format!("`{id}` is not a Tradier order id")));
        }
        let reply = self.get(&self.acct(&format!("/orders/{id}")), &[("includeTags", "true".into())])?;
        let o = reply.get("order").ok_or_else(|| BrokerError::unavailable(format!("Tradier's order reply is not understood: {}", short(&reply))))?;
        parse_order(o)
    }

    fn open_orders(&mut self) -> Result<Vec<Order>> {
        // Tradier lists the whole day's orders; only the working ones are open.
        let all = self.all_orders()?;
        Ok(all.iter().map(parse_order).collect::<Result<Vec<_>>>()?.into_iter().filter(|o| !o.state.is_done()).collect())
    }

    fn option_expirations(&mut self, underlying: &str) -> Result<Vec<String>> {
        check_root(underlying)?;
        // Only the standard root (SPX, not SPXW), so every listed expiry's contracts use `underlying` as their OCC root.
        let reply = self.get("/v1/markets/options/expirations", &[("symbol", underlying.to_owned())])?;
        let dates: Vec<String> = scalars(reply.pointer("/expirations/date")).iter().filter_map(text).filter(|d| crate::options::day_of(d).is_some()).collect();
        if dates.is_empty() && reply.get("expirations").is_none() {
            return Err(BrokerError::unavailable(format!("Tradier's expirations reply is not understood: {}", short(&reply))));
        }
        Ok(dates)
    }

    fn option_strikes(&mut self, underlying: &str, expiry: &str) -> Result<Vec<f64>> {
        check_root(underlying)?;
        if crate::options::day_of(expiry).is_none() {
            return Err(BrokerError::rejected(format!("`{expiry}` is not a date (YYYY-MM-DD)")));
        }
        let reply = self.get("/v1/markets/options/strikes", &[("symbol", underlying.to_owned()), ("expiration", expiry.to_owned())])?;
        if reply.get("strikes").is_none() {
            return Err(BrokerError::unavailable(format!("Tradier's strikes reply is not understood: {}", short(&reply))));
        }
        Ok(scalars(reply.pointer("/strikes/strike")).iter().filter_map(|v| number(Some(v))).collect())
    }

    fn drain_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(v: Value) -> std::result::Result<TradierSpec, String> {
        TradierSpec::parse(&v)
    }

    #[test]
    fn connection_files_default_to_the_sandbox_and_keep_secrets_out() {
        let ok = json!({"name": "t", "adapter": "tradier", "environment": "paper", "token": "${TRADIER_TOKEN}", "account": "${TRADIER_ACCOUNT}"});
        let s = spec(ok.clone()).unwrap();
        assert_eq!(s.base_url(), SANDBOX_URL);
        assert_eq!(s.env_names(), ["TRADIER_ACCOUNT", "TRADIER_TOKEN"]);
        let mut literal = ok.clone();
        literal["token"] = "abc123realtoken".into();
        assert!(spec(literal).unwrap_err().contains("placeholder"));
        let mut to_prod = ok.clone();
        to_prod["base_url"] = LIVE_URL.into();
        assert!(spec(to_prod).unwrap_err().contains("real money"));
        let mut live_elsewhere = ok.clone();
        live_elsewhere["environment"] = "live".into();
        live_elsewhere["base_url"] = "https://evil.example".into();
        assert!(spec(live_elsewhere).is_err());
        let mut live = ok.clone();
        live["environment"] = "live".into();
        assert_eq!(spec(live).unwrap().base_url(), LIVE_URL);
        let mut plain_http = ok.clone();
        plain_http["base_url"] = "http://example.com".into();
        assert!(spec(plain_http).is_err());
        let mut local = ok;
        local["base_url"] = "http://127.0.0.1:9".into();
        assert!(spec(local).is_ok());
    }

    #[test]
    fn open_or_close_is_inferred_and_flips_are_refused() {
        let opt = "SPY250117C00500000";
        assert_eq!(tradier_side(opt, Side::Buy, 1.0, 0.0).unwrap(), "buy_to_open");
        assert_eq!(tradier_side(opt, Side::Buy, 2.0, 3.0).unwrap(), "buy_to_open");
        assert_eq!(tradier_side(opt, Side::Buy, 2.0, -2.0).unwrap(), "buy_to_close");
        assert_eq!(tradier_side(opt, Side::Sell, 2.0, 2.0).unwrap(), "sell_to_close");
        assert_eq!(tradier_side(opt, Side::Sell, 1.0, 0.0).unwrap(), "sell_to_open");
        assert_eq!(tradier_side(opt, Side::Sell, 1.0, -1.0).unwrap(), "sell_to_open");
        assert!(tradier_side(opt, Side::Sell, 3.0, 2.0).is_err());
        assert!(tradier_side(opt, Side::Buy, 3.0, -2.0).is_err());
        assert_eq!(tradier_side("AAPL", Side::Buy, 1.0, 0.0).unwrap(), "buy");
        assert_eq!(tradier_side("AAPL", Side::Sell, 5.0, 5.0).unwrap(), "sell");
        assert_eq!(tradier_side("AAPL", Side::Buy, 5.0, -5.0).unwrap(), "buy_to_cover");
        assert!(tradier_side("AAPL", Side::Sell, 1.0, 0.0).unwrap_err().message.contains("short sale"));
    }

    #[test]
    fn orders_and_states_parse() {
        let o = parse_order(&json!({"id": 228175, "type": "debit", "symbol": "SPY", "side": "buy", "quantity": "1.00000000", "status": "partially_filled",
            "duration": "day", "price": 2.5, "avg_fill_price": "2.40", "exec_quantity": 1, "tag": "dep-1", "class": "multileg",
            "leg": [{"option_symbol": "SPY250117C00500000", "side": "buy_to_open", "quantity": 1}, {"option_symbol": "SPY250117C00510000", "side": "sell_to_open", "quantity": 1}]}))
        .unwrap();
        assert_eq!((o.id.as_str(), o.state, o.kind, o.side, o.legs.len()), ("228175", OrderState::PartiallyFilled, Kind::Limit { limit: 2.5 }, Side::Buy, 2));
        assert_eq!(o.legs[1].side, Side::Sell);
        let single = parse_order(&json!({"id": "7", "type": "market", "symbol": "SPY", "option_symbol": "SPY250117P00400000", "side": "sell_to_close", "status": "rejected", "reason_description": "market closed"})).unwrap();
        assert_eq!((single.symbol.as_str(), single.side, single.state, single.message.as_str()), ("SPY250117P00400000", Side::Sell, OrderState::Rejected, "market closed"));
        assert_eq!(state_of("weird").0, OrderState::Open);
        assert_eq!(tag_of("dep_1/x"), "dep-1-x");
        assert_eq!(error_text(&json!({"errors": {"error": ["a", "b"]}}), ""), "a; b");
        assert_eq!(error_text(&json!({"errors": {"error": "only"}}), ""), "only");
    }
}
