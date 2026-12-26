//! A broker *mapping*: how one brokerage's API expresses the platform's
//! operations (account, positions, quotes, orders, option spreads). The API is
//! plain HTTP, or an MCP server's tools (`"protocol": "mcp"`).
//!
//! A mapping is a JSON document that describes an API, not an account: it names the hosts of each environment (`paper`,
//! `live`), the credentials the API needs as *slots* (`token`, `account`...),
//! where each operation lives, how request bodies are built and which fields of
//! the replies mean what. It never holds a secret and never names an
//! environment variable: which variable (or saved secret) fills a slot is the
//! user's choice, made in their connection (see [`crate::ConnectionSpec`]).
//!
//! Requests can only go to the URLs the mapping declares for the chosen
//! environment (paths are relative, or start with `{url.NAME}`), so a mapping
//! cannot send credentials anywhere else. See `docs/brokers.md`.

use crate::*;
use ezt_data::TradingHours;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The settings key a connection's sign-in is kept under (see [`SignIn`]).
pub const SIGN_IN: &str = "sign_in";

/// The current mapping format.
pub const FORMAT: u32 = 1;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    /// Mapping name: letters, digits, `-` or `_` (the file is `mappings/<api>.json`).
    pub api: String,
    #[serde(default = "format")]
    pub format: u32,
    /// Display name, e.g. `Tradier`.
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// `http` (the default) or `mcp`: every operation then names a `tool` of the MCP server
    /// at `base_url` and its `arguments`, instead of a `path`.
    #[serde(default)]
    pub protocol: Protocol,
    /// The account is opened by signing in at the brokerage in a browser (OAuth), for an MCP
    /// server that asks for it. The program that keeps the connection does the sign-in.
    #[serde(default)]
    pub sign_in: Option<SignIn>,
    pub environments: Environments,
    /// Credential slots the API needs; templates use them as `{cred.NAME}`.
    #[serde(default)]
    pub credentials: BTreeMap<String, CredentialSlot>,
    /// Sent with every request; may use `{cred.NAME}`.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// HTTP statuses that mean "credentials missing or refused" (default 401).
    #[serde(default = "default_auth_status")]
    pub auth_status: Vec<u16>,
    /// Added to authentication errors, e.g. "sandbox and live tokens differ".
    #[serde(default)]
    pub auth_hint: String,
    /// Where a refusal's text is in an error reply (first match wins; an array is joined).
    #[serde(default = "default_error_paths")]
    pub error_paths: Vec<String>,
    /// Text in a refusal that means "too many requests", for APIs that don't answer 429.
    #[serde(default)]
    pub throttle_text: Option<String>,
    /// For `mcp`: words in a tool's error that mean the service failed, not that it refused.
    /// An order that ends in one may have been placed, so it is reported as unknown.
    #[serde(default = "default_outage_text")]
    pub outage_text: Vec<String>,

    pub account: Endpoint,
    pub positions: Endpoint,
    pub quote: Endpoint,
    pub place_order: PlaceEndpoint,
    /// Optional: multi-leg option orders (spreads).
    #[serde(default)]
    pub place_multileg: Option<MultiLegEndpoint>,
    pub cancel_order: Endpoint,
    pub order: Endpoint,
    pub open_orders: Endpoint,
    /// Optional: find an order by our client id, either directly or (with `find`)
    /// by listing orders and matching a field. Used to avoid placing an order twice.
    #[serde(default)]
    pub order_by_client_id: Option<Endpoint>,
    /// Optional: the expiry dates listed for an underlying (`{underlying}`); `at` is the
    /// list of dates (`YYYY-MM-DD`, anything after the date is ignored).
    #[serde(default)]
    pub option_expirations: Option<Endpoint>,
    /// Optional: the strikes listed for `{underlying}` expiring on `{expiry}`; `at` is the list of strikes.
    #[serde(default)]
    pub option_strikes: Option<Endpoint>,
    /// Optional: every contract of `{underlying}` expiring on `{expiry}` in one request;
    /// `at` is the list of contracts. `map` keys: `symbol` (OCC), `strike`, `right`
    /// (`call`/`put`, `C`/`P`), `bid`, `ask`, `last`, `volume`, `open_interest`,
    /// `contract_size`, `iv` (a fraction: 0.25 = 25%), `delta`, `gamma`, `theta` (per day),
    /// `vega` (per volatility point). Without it, a chain is built from `option_strikes`
    /// and one `quote` per contract.
    #[serde(default)]
    pub option_chain: Option<Endpoint>,
    /// Optional: the market's calendar (which days it trades and from when to when), written as in
    /// a market-data mapping. A trading calendar in Studio can be filled from it.
    #[serde(default)]
    pub trading_hours: Option<TradingHours>,
    pub order_map: OrderMap,
    /// Brokerage status text (lower-cased) -> `open | partially_filled | filled | canceled | rejected | expired`.
    pub states: BTreeMap<String, OrderState>,
    #[serde(default)]
    pub vocab: Vocab,
    /// Optional: the API names opening and closing orders differently
    /// (`buy_to_open`, `sell_to_close`...). The adapter then reads the position and
    /// picks the word; an order that would cross through zero is refused.
    #[serde(default)]
    pub sides: Option<Sides>,
    #[serde(default)]
    pub quantity: QuantityRules,
    /// What the API accepts as our client id (it is rewritten to fit).
    #[serde(default)]
    pub client_id: ClientIdRule,
    /// What the API's order ids look like (others are refused before any request).
    #[serde(default)]
    pub order_id: IdRule,
    /// Round prices to this many decimals before sending them.
    #[serde(default)]
    pub price_decimals: Option<u32>,
}

fn format() -> u32 {
    FORMAT
}

fn default_auth_status() -> Vec<u16> {
    vec![401]
}

fn default_outage_text() -> Vec<String> {
    ["timeout", "timed out", "unavailable", "internal", "try again", "gateway"].into_iter().map(String::from).collect()
}

fn default_error_paths() -> Vec<String> {
    ["message", "error", "errors.error", "fault.faultstring", "detail", "errors[0]"].into_iter().map(String::from).collect()
}

/// How requests are sent.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Http,
    /// Model Context Protocol: tool calls over its Streamable HTTP transport.
    Mcp,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SignIn {
    /// What to ask permission for. Default: what the server says it needs.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Shown next to the sign-in button.
    #[serde(default)]
    pub help: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Environments {
    #[serde(default)]
    pub paper: Option<EnvUrls>,
    #[serde(default)]
    pub live: Option<EnvUrls>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EnvUrls {
    pub base_url: String,
    /// Other hosts of the same API (e.g. a market-data host), used as `{url.NAME}`.
    #[serde(default)]
    pub urls: BTreeMap<String, String>,
    /// Shown in the settings, e.g. "Sandbox (paper money)".
    #[serde(default)]
    pub label: String,
    /// The most requests this API takes in a minute with one access token. Kept
    /// to by a program that shares its reads (the order server).
    #[serde(default)]
    pub per_minute: Option<PerMinute>,
}

/// Request limits, each over any 60 seconds.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PerMinute {
    /// Placing and cancelling orders.
    pub orders: u32,
    /// Reading the account: balances, positions, orders.
    pub reads: u32,
    /// Market data.
    pub quotes: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialSlot {
    pub label: String,
    #[serde(default)]
    pub help: String,
    /// Shown masked and redacted from every message (default true).
    #[serde(default = "yes")]
    pub secret: bool,
    #[serde(default)]
    pub optional: bool,
    /// Characters the value may have (checked before any request).
    #[serde(default)]
    pub charset: Charset,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Charset {
    #[default]
    Any,
    /// Letters and digits.
    Alnum,
    /// Letters, digits and `-`.
    AlnumDash,
    /// Letters, digits, `-` and `_`.
    AlnumDashUnderscore,
    Digits,
}

impl Charset {
    pub fn allows(self, c: char) -> bool {
        match self {
            Charset::Any => !c.is_control(),
            Charset::Alnum => c.is_ascii_alphanumeric(),
            Charset::AlnumDash => c.is_ascii_alphanumeric() || c == '-',
            Charset::AlnumDashUnderscore => c.is_ascii_alphanumeric() || c == '-' || c == '_',
            Charset::Digits => c.is_ascii_digit(),
        }
    }
    pub fn check(self, s: &str) -> bool {
        !s.is_empty() && s.chars().all(|c| self.allows(c))
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    #[serde(default = "get")]
    pub method: String,
    /// Relative path (joined to the environment's `base_url`) or `{url.NAME}/...`.
    /// `{symbol}`, `{id}`, `{client_id}` and `{cred.NAME}` are filled in.
    #[serde(default)]
    pub path: String,
    /// For `mcp`: the tool to call.
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub query: BTreeMap<String, String>,
    /// The request body, or (as `arguments`) the tool's arguments.
    #[serde(default, alias = "arguments")]
    pub body: Option<Value>,
    /// Where the useful object is (or the array, for lists). Default: the whole reply.
    #[serde(default)]
    pub at: Option<String>,
    /// For a list: take the item whose field at this path equals what is looked up
    /// (the symbol for `quote`, the order id for `order`, the client id for
    /// `order_by_client_id`).
    #[serde(default)]
    pub find: Option<String>,
    /// For `open_orders` and `order_by_client_id`: the list comes in pages.
    #[serde(default)]
    pub paging: Option<Paging>,
    /// For `open_orders`, `order_by_client_id` and `positions`: a reply names where the
    /// rest of the list starts.
    #[serde(default)]
    pub cursor: Option<Cursor>,
    /// Field name -> path inside the reply (`a.b[0].c`, alternatives with `|`).
    #[serde(default)]
    pub map: BTreeMap<String, String>,
}

/// How to ask for one page of a list. Pages are read, from 1, until one holds
/// fewer than `per_page` items.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Paging {
    /// Query parameter for the page number.
    pub page: String,
    /// Query parameter for the page size.
    pub size: String,
    pub per_page: u32,
}

/// How to ask for the rest of a list, when a reply says where it goes on.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    /// The query parameter (or tool argument) the cursor is sent as.
    pub send: String,
    /// Where the next cursor is in a reply; missing, null or empty means the end.
    pub next: String,
}

fn get() -> String {
    "GET".into()
}

fn post() -> String {
    "POST".into()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlaceEndpoint {
    #[serde(default = "post")]
    pub method: String,
    #[serde(default)]
    pub path: String,
    /// For `mcp`: the tool to call; the bodies below are its arguments.
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub body_format: BodyFormat,
    /// One body per order kind. Placeholders: `{symbol} {underlying} {option_symbol} {class}
    /// {side} {qty} {tif} {client_id} {limit} {stop} {cred.NAME}`. A string that is exactly
    /// `{name:number}` becomes a JSON number; a value that is exactly `{name?}` is left out
    /// when empty.
    pub market: Value,
    pub limit: Value,
    pub stop: Value,
    /// Where the order object is in the reply (default: the whole reply).
    #[serde(default)]
    pub at: Option<String>,
    /// The reply is only an acknowledgement: read the order back for its real state.
    #[serde(default)]
    pub refetch: bool,
    /// Look the client id up before sending (needs `order_by_client_id`), so a
    /// restart that repeats a half-finished wake-up finds the order instead of placing it twice.
    #[serde(default)]
    pub lookup_first: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MultiLegEndpoint {
    #[serde(default = "post")]
    pub method: String,
    #[serde(default)]
    pub path: String,
    /// For `mcp`: the tool to call; the bodies below are its arguments.
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub body_format: BodyFormat,
    /// One body per net price. Placeholders: `{underlying} {class} {tif} {client_id} {price} {cred.NAME}`.
    pub market: Value,
    pub debit: Value,
    pub credit: Value,
    #[serde(default)]
    pub even: Option<Value>,
    pub legs: LegsTemplate,
    #[serde(default)]
    pub at: Option<String>,
    #[serde(default)]
    pub refetch: bool,
    #[serde(default)]
    pub lookup_first: bool,
}

/// How the legs go into a multi-leg body. Placeholders: `{i}` (0-based),
/// `{leg.symbol} {leg.side} {leg.qty}`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LegsTemplate {
    pub style: LegStyle,
    /// For `array`: the body field that gets the list of legs.
    #[serde(default)]
    pub field: Option<String>,
    pub template: Value,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LegStyle {
    /// Fields named per leg (`side[0]`, `side[1]`...) merged into the body.
    Indexed,
    /// A list of leg objects at `field`.
    Array,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BodyFormat {
    #[default]
    Json,
    Form,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct OrderMap {
    pub id: String,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub side: Option<String>,
    #[serde(default)]
    pub qty: Option<String>,
    #[serde(default)]
    pub filled_qty: Option<String>,
    #[serde(default)]
    pub avg_price: Option<String>,
    #[serde(default)]
    pub fees: Option<String>,
    pub state: String,
    #[serde(default)]
    pub message: Option<String>,
    /// The order type field, read through `kinds`.
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    /// The API's order type -> `market | limit | stop`.
    #[serde(default)]
    pub kinds: BTreeMap<String, String>,
    #[serde(default)]
    pub limit_price: Option<String>,
    #[serde(default)]
    pub stop_price: Option<String>,
    /// Time in force, read with `vocab.day` / `vocab.gtc`.
    #[serde(default)]
    pub tif: Option<String>,
    /// Order types that decide the side of a multi-leg order (`debit` -> `buy`).
    #[serde(default)]
    pub net_side: BTreeMap<String, Side>,
    /// Where a multi-leg order's legs are.
    #[serde(default)]
    pub legs: Option<String>,
    #[serde(default)]
    pub leg: Option<LegMap>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct LegMap {
    pub symbol: String,
    pub side: String,
    pub qty: String,
    /// The leg's average fill price, when the brokerage reports it.
    #[serde(default)]
    pub price: Option<String>,
}

/// The words this brokerage uses for our concepts.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Vocab {
    #[serde(default)]
    pub buy: Option<String>,
    #[serde(default)]
    pub sell: Option<String>,
    #[serde(default)]
    pub day: Option<String>,
    #[serde(default)]
    pub gtc: Option<String>,
    /// `{class}` for shares, single options and multi-leg orders.
    #[serde(default)]
    pub equity: Option<String>,
    #[serde(default)]
    pub option: Option<String>,
    #[serde(default)]
    pub multileg: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Sides {
    /// Words for shares. A missing word means the adapter refuses that kind of order
    /// (for example no `open_short`: no short sales).
    #[serde(default)]
    pub equity: Option<SideWords>,
    /// Words for options. Without them, options are not supported.
    #[serde(default)]
    pub option: Option<SideWords>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SideWords {
    #[serde(default)]
    pub open_long: Option<String>,
    #[serde(default)]
    pub close_long: Option<String>,
    #[serde(default)]
    pub open_short: Option<String>,
    #[serde(default)]
    pub close_short: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QtyRule {
    /// Any positive amount (fractional shares).
    #[default]
    Any,
    /// Whole units only; anything else is refused.
    Whole,
    /// Fractions of 1 or more are rounded down (never up) with a note; less than 1 is refused.
    RoundDown,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuantityRules {
    #[serde(default)]
    pub equity: QtyRule,
    #[serde(default = "whole")]
    pub option: QtyRule,
    /// The most decimals an amount of shares may have; more are rounded down.
    #[serde(default)]
    pub equity_decimals: Option<u32>,
}

fn whole() -> QtyRule {
    QtyRule::Whole
}

impl Default for QuantityRules {
    fn default() -> Self {
        Self { equity: QtyRule::Any, option: QtyRule::Whole, equity_decimals: None }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ClientIdRule {
    #[serde(default)]
    pub charset: Charset,
    /// Replaces characters outside `charset` (default `-`).
    #[serde(default)]
    pub replace: Option<String>,
    #[serde(default)]
    pub max_len: Option<usize>,
    /// Send a UUID made from our id instead (always the same one for the same id).
    #[serde(default)]
    pub uuid: bool,
}

/// A UUID that depends only on `id`, laid out as a name-based (version 5) one.
fn uuid_of(id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut b = [0u8; 16];
    b.copy_from_slice(&Sha256::digest(format!("eztrading:{id}").as_bytes())[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

impl ClientIdRule {
    pub fn apply(&self, id: &str) -> String {
        if self.uuid {
            return uuid_of(id);
        }
        let rep = self.replace.as_deref().and_then(|r| r.chars().next()).unwrap_or('-');
        let out: String = id.chars().map(|c| if self.charset.allows(c) { c } else { rep }).collect();
        match self.max_len {
            Some(n) => out.chars().take(n).collect(),
            None => out,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct IdRule {
    #[serde(default)]
    pub charset: Charset,
}

/// True for an `http://` URL on this machine (allowed only for local test servers).
pub fn is_local(url: &str) -> bool {
    let h = host(url);
    url.starts_with("http://") && (h == "127.0.0.1" || h == "localhost" || h == "[::1]")
}

pub(crate) fn host(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or("");
    let auth = rest.split('/').next().unwrap_or("");
    let auth = auth.rsplit('@').next().unwrap_or(auth);
    if auth.starts_with('[') {
        return auth.split(']').next().map(|h| format!("{h}]")).unwrap_or_default().to_lowercase();
    }
    auth.split(':').next().unwrap_or("").to_lowercase()
}

pub(crate) fn check_url(what: &str, url: &str, live: bool) -> std::result::Result<(), String> {
    let ok = url.starts_with("https://") || (!live && is_local(url));
    if !ok {
        return Err(format!("{what} `{url}` must use https (plain http only for a test server on this machine{})", if live { ", never for live" } else { "" }));
    }
    if host(url).is_empty() || url.contains('@') || url.contains('{') || url.contains('?') || url.contains('#') {
        return Err(format!("{what} `{url}` is not a plain base URL"));
    }
    Ok(())
}

/// `{name}` placeholders in a string (with `:number` and `?` stripped).
pub(crate) fn placeholders(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut rest = s;
    while let Some(i) = rest.find('{') {
        let after = &rest[i + 1..];
        let Some(j) = after.find('}') else { break };
        out.push(after[..j].trim_end_matches('?').trim_end_matches(":number").to_owned());
        rest = &after[j + 1..];
    }
    out
}

fn walk_strings(v: &Value, f: &mut dyn FnMut(&str)) {
    match v {
        Value::String(s) => f(s),
        Value::Array(a) => a.iter().for_each(|x| walk_strings(x, f)),
        Value::Object(o) => o.iter().for_each(|(k, x)| {
            f(k);
            walk_strings(x, f)
        }),
        _ => {}
    }
}

pub(crate) fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl Mapping {
    /// Parse and check a mapping.
    pub fn parse(v: &Value) -> std::result::Result<Mapping, String> {
        let mut m: Mapping = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        m.check(v)?;
        if m.protocol == Protocol::Mcp {
            // Whether a call may be repeated follows from what it does, not from HTTP.
            let reads = [&mut m.account, &mut m.positions, &mut m.quote, &mut m.order, &mut m.open_orders];
            let optional = [&mut m.order_by_client_id, &mut m.option_expirations, &mut m.option_strikes, &mut m.option_chain];
            for e in reads.into_iter().chain(optional.into_iter().flatten()) {
                e.method = get();
            }
            m.cancel_order.method = post();
            m.place_order.method = post();
            if let Some(p) = &mut m.place_multileg {
                p.method = post();
            }
        }
        Ok(m)
    }

    /// For `mcp`: every tool the mapping calls, as (what for, tool, argument names).
    pub fn tools(&self) -> Vec<(&'static str, &str, Vec<String>)> {
        fn names(v: &Value) -> Vec<String> {
            v.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default()
        }
        let mut out = vec![];
        for (what, e) in self.endpoints() {
            if let Some(t) = &e.tool {
                let mut args = e.body.as_ref().map(names).unwrap_or_default();
                args.extend(e.cursor.as_ref().map(|c| c.send.clone()));
                out.push((what, t.as_str(), args));
            }
        }
        if let Some(t) = &self.place_order.tool {
            for (what, body) in [("place_order.market", &self.place_order.market), ("place_order.limit", &self.place_order.limit), ("place_order.stop", &self.place_order.stop)] {
                out.push((what, t.as_str(), names(body)));
            }
        }
        if let Some((p, t)) = self.place_multileg.as_ref().and_then(|p| p.tool.as_ref().map(|t| (p, t))) {
            for (what, body) in [("place_multileg.market", Some(&p.market)), ("place_multileg.debit", Some(&p.debit)), ("place_multileg.credit", Some(&p.credit)), ("place_multileg.even", p.even.as_ref())] {
                if let Some(body) = body {
                    let mut args = names(body);
                    match p.legs.style {
                        LegStyle::Array => args.extend(p.legs.field.clone()),
                        LegStyle::Indexed => {}
                    }
                    out.push((what, t.as_str(), args));
                }
            }
        }
        out
    }

    /// Every operation that is a plain request, by name.
    fn endpoints(&self) -> Vec<(&'static str, &Endpoint)> {
        let mut out = vec![
            ("account", &self.account),
            ("positions", &self.positions),
            ("quote", &self.quote),
            ("cancel_order", &self.cancel_order),
            ("order", &self.order),
            ("open_orders", &self.open_orders),
        ];
        let optional = [
            ("order_by_client_id", &self.order_by_client_id),
            ("option_expirations", &self.option_expirations),
            ("option_strikes", &self.option_strikes),
            ("option_chain", &self.option_chain),
        ];
        out.extend(optional.into_iter().filter_map(|(what, e)| Some((what, e.as_ref()?))));
        out
    }

    fn env_list(&self) -> Vec<(Environment, &EnvUrls)> {
        let mut out = vec![];
        if let Some(p) = &self.environments.paper {
            out.push((Environment::Paper, p));
        }
        if let Some(l) = &self.environments.live {
            out.push((Environment::Live, l));
        }
        out
    }

    pub fn env(&self, e: Environment) -> Option<&EnvUrls> {
        match e {
            Environment::Paper => self.environments.paper.as_ref(),
            Environment::Live => self.environments.live.as_ref(),
            Environment::Simulated => None,
        }
    }

    /// Every host of the live (real-money) environment, including any the paper environment shares.
    pub fn live_hosts(&self) -> Vec<String> {
        self.environments.live.as_ref().map(|u| std::iter::once(&u.base_url).chain(u.urls.values()).map(|x| host(x)).collect()).unwrap_or_default()
    }

    /// Hosts of the live environment that the paper environment does not also use.
    pub fn live_only_hosts(&self) -> Vec<String> {
        let urls = |e: Option<&EnvUrls>| e.map(|u| std::iter::once(&u.base_url).chain(u.urls.values()).map(|x| host(x)).collect::<Vec<_>>()).unwrap_or_default();
        let paper = urls(self.environments.paper.as_ref());
        urls(self.environments.live.as_ref()).into_iter().filter(|h| !paper.contains(h)).collect()
    }

    pub fn supports_options(&self) -> bool {
        self.sides.as_ref().is_some_and(|s| s.option.is_some())
    }

    pub fn supports_multileg(&self) -> bool {
        self.supports_options() && self.place_multileg.is_some()
    }

    fn check(&self, raw: &Value) -> std::result::Result<(), String> {
        if !valid_name(&self.api) {
            return Err("`api` must be letters, digits, `-` or `_`".into());
        }
        if self.format != FORMAT {
            return Err(format!("this mapping is format {}, but this version reads format {FORMAT}", self.format));
        }
        // A mapping describes an API; it can never read the server's environment.
        let mut env_ref = None;
        walk_strings(raw, &mut |s| {
            if s.contains("${") && env_ref.is_none() {
                env_ref = Some(s.to_owned());
            }
        });
        if let Some(s) = env_ref {
            return Err(format!("`{s}`: a mapping cannot read environment variables; declare a credential slot under `credentials` and write `{{cred.NAME}}` (the user's connection says where its value comes from)"));
        }
        let envs = self.env_list();
        if envs.is_empty() {
            return Err("`environments` needs `paper`, `live` or both".into());
        }
        let url_names: Vec<&String> = envs[0].1.urls.keys().collect();
        for (e, u) in &envs {
            let live = *e == Environment::Live;
            check_url("`base_url`", &u.base_url, live)?;
            for (n, x) in &u.urls {
                check_url(&format!("`urls.{n}`"), x, live)?;
            }
            if u.urls.keys().collect::<Vec<_>>() != url_names {
                return Err("every environment must name the same `urls`".into());
            }
        }
        for (name, slot) in &self.credentials {
            if !valid_name(name) {
                return Err(format!("credential slot `{name}` must be letters, digits, `-` or `_`"));
            }
            if slot.label.trim().is_empty() {
                return Err(format!("credential `{name}` needs a `label`"));
            }
        }
        // Every placeholder must be one the adapter fills in.
        let mut bad = None;
        walk_strings(raw, &mut |s| {
            for p in placeholders(s) {
                let known = match p.split_once('.') {
                    Some(("cred", n)) => self.credentials.contains_key(n),
                    Some(("url", n)) => url_names.iter().any(|u| *u == n),
                    Some(("leg", n)) => ["symbol", "side", "qty"].contains(&n),
                    Some(_) => false,
                    None => ["symbol", "underlying", "option_symbol", "class", "side", "qty", "tif", "client_id", "limit", "stop", "price", "id", "i", "expiry"].contains(&p.as_str()) || (self.trading_hours.is_some() && ["start", "end", "year", "month"].contains(&p.as_str())),
                };
                if !known && bad.is_none() {
                    bad = Some(p);
                }
            }
        });
        if let Some(p) = bad {
            return Err(format!("`{{{p}}}` is not a known placeholder (credentials must be declared under `credentials`)"));
        }
        let mut calls: Vec<(&str, &str, &str, Option<&String>)> = self.endpoints().into_iter().map(|(what, e)| (what, e.path.as_str(), e.method.as_str(), e.tool.as_ref())).collect();
        calls.push(("place_order", &self.place_order.path, &self.place_order.method, self.place_order.tool.as_ref()));
        if let Some(m) = &self.place_multileg {
            calls.push(("place_multileg", &m.path, &m.method, m.tool.as_ref()));
        }
        for (what, e) in self.endpoints() {
            if e.paging.as_ref().is_some_and(|p| p.per_page == 0) {
                return Err("`paging.per_page` must be at least 1".into());
            }
            if e.paging.is_some() && !["open_orders", "order_by_client_id"].contains(&what) {
                return Err(format!("`{what}.paging`: only `open_orders` and `order_by_client_id` are read in pages"));
            }
            if e.cursor.is_some() && !["open_orders", "order_by_client_id", "positions"].contains(&what) {
                return Err(format!("`{what}.cursor`: only `open_orders`, `order_by_client_id` and `positions` go on from a cursor"));
            }
            if e.cursor.is_some() && e.paging.is_some() {
                return Err(format!("`{what}` has both `paging` and `cursor`: pick the one the API uses"));
            }
        }
        if let Some(h) = &self.trading_hours {
            if self.protocol == Protocol::Mcp {
                return Err("`trading_hours` is a plain request, which an MCP server does not take".into());
            }
            if !h.request.method.eq_ignore_ascii_case("GET") {
                return Err("`trading_hours.method` must be GET: it only reads".into());
            }
            h.check()?;
            calls.push(("trading_hours", &h.request.path, &h.request.method, None));
        }
        if self.protocol == Protocol::Mcp {
            return self.check_mcp(&calls).and_then(|_| self.check_rest());
        }
        if self.sign_in.is_some() {
            return Err("`sign_in` is for an MCP server (`\"protocol\": \"mcp\"`)".into());
        }
        for (what, path, method, tool) in calls {
            if tool.is_some() {
                return Err(format!("`{what}.tool` is for an MCP server (`\"protocol\": \"mcp\"`)"));
            }
            Method::from_bytes(method.to_uppercase().as_bytes()).map_err(|_| format!("`{what}.method` is not an HTTP method"))?;
            if !(path.starts_with('/') || path.starts_with("{url.")) {
                return Err(format!("`{what}.path` must start with `/` or `{{url.NAME}}` (requests only go to the hosts under `environments`)"));
            }
            if path.starts_with("{url.") && !path.split_once('}').is_some_and(|(_, rest)| rest.starts_with('/')) {
                return Err(format!("`{what}.path`: `{{url.NAME}}` must be followed by `/`"));
            }
        }
        self.check_rest()
    }

    /// What an MCP mapping has instead of paths.
    fn check_mcp(&self, calls: &[(&str, &str, &str, Option<&String>)]) -> std::result::Result<(), String> {
        for (what, path, _, tool) in calls {
            match tool {
                None => return Err(format!("`{what}.tool` is needed: the name of the MCP server's tool")),
                Some(t) if t.is_empty() || t.len() > 128 || t.chars().any(|c| c.is_control() || c.is_whitespace()) => return Err(format!("`{what}.tool` is not a tool name")),
                Some(_) => {}
            }
            if !path.is_empty() {
                return Err(format!("`{what}.path`: an MCP server is called by `tool`, at the environment's `base_url`"));
            }
        }
        for (what, e) in self.endpoints() {
            if !e.query.is_empty() || e.paging.is_some() {
                return Err(format!("`{what}`: a tool takes `arguments` (and `cursor`), not `query` or `paging`"));
            }
            if e.body.as_ref().is_some_and(|b| !b.is_object()) {
                return Err(format!("`{what}.arguments` is an object"));
            }
        }
        for (what, body) in [("market", &self.place_order.market), ("limit", &self.place_order.limit), ("stop", &self.place_order.stop)] {
            if !body.is_object() {
                return Err(format!("`place_order.{what}` is an object: the tool's arguments"));
            }
        }
        for (_, u) in self.env_list() {
            if !u.urls.is_empty() {
                return Err("`urls`: an MCP server has one address, `base_url`".into());
            }
        }
        Ok(())
    }

    /// The checks that don't depend on how requests are sent.
    fn check_rest(&self) -> std::result::Result<(), String> {
        if !self.account.map.contains_key("cash") {
            return Err("`account.map` needs `cash`".into());
        }
        for k in ["symbol", "qty"] {
            if !self.positions.map.contains_key(k) {
                return Err(format!("`positions.map` needs `{k}`"));
            }
        }
        if !self.quote.map.contains_key("last") && !(self.quote.map.contains_key("bid") && self.quote.map.contains_key("ask")) {
            return Err("`quote.map` needs `last` (or both `bid` and `ask`)".into());
        }
        for needed in ["open", "filled"] {
            if !self.states.values().any(|s| s.as_str() == needed) {
                return Err(format!("`states` must map something to `{needed}`"));
            }
        }
        for (k, v) in &self.order_map.kinds {
            if !["market", "limit", "stop"].contains(&v.as_str()) {
                return Err(format!("`order_map.kinds.{k}` must be `market`, `limit` or `stop`"));
            }
        }
        if (self.place_order.lookup_first || self.place_multileg.as_ref().is_some_and(|m| m.lookup_first)) && self.order_by_client_id.is_none() {
            return Err("`lookup_first` needs `order_by_client_id`".into());
        }
        if self.place_multileg.is_some() && !self.supports_options() {
            return Err("`place_multileg` needs `sides.option` (the words for opening and closing option positions)".into());
        }
        if let Some(m) = &self.place_multileg {
            if m.legs.style == LegStyle::Array && m.legs.field.is_none() {
                return Err("`place_multileg.legs` with style `array` needs `field`".into());
            }
        }
        if let Some(r) = &self.client_id.replace {
            if r.chars().count() != 1 || !self.client_id.charset.allows(r.chars().next().unwrap()) {
                return Err("`client_id.replace` must be one character that `client_id.charset` allows".into());
            }
        }
        Ok(())
    }

    /// This API's entry in the settings page's `backends` (see [`settings_schema`]): its
    /// credential fields (secret ones masked), its environments (live ones clearly
    /// marked, with the hosts credentials go to) and what it can do.
    pub fn settings_schema(&self) -> Value {
        let environments: Vec<Value> = self
            .env_list()
            .into_iter()
            .map(|(e, u)| {
                let live = e == Environment::Live;
                json!({
                    "id": if live { "live" } else { "paper" },
                    "label": if u.label.is_empty() { if live { "Live (real money)".to_owned() } else { "Paper (no real money)".to_owned() } } else { u.label.clone() },
                    "real_money": live,
                    "hosts": std::iter::once(&u.base_url).chain(u.urls.values()).map(|x| host(x)).collect::<Vec<_>>(),
                    "default": !live,
                })
            })
            .collect();
        let mut fields: Vec<Value> = self
            .credentials
            .iter()
            .map(|(k, s)| {
                // Every credential is kept like a secret (an account number too): saved encrypted
                // and never shown again, or read from an environment variable of the server.
                let where_ = "Saved encrypted and never shown again; or type ${NAME} to read the server's environment variable NAME";
                let help = if s.help.is_empty() { format!("{where_}.") } else { format!("{}. {where_}.", s.help.trim_end_matches('.')) };
                // Not `required`: a connection can be saved before its keys are at hand; it is listed as
                // not ready until they are.
                json!({"key": format!("credentials.{k}"), "label": s.label, "kind": "secret", "required": false, "needed": !s.optional, "help": help})
            })
            .collect();
        if let Some(s) = &self.sign_in {
            // Filled in by the sign-in, never by hand; a form shows a button for it.
            let help = if s.help.is_empty() { "Sign in at the brokerage in your browser." } else { &s.help };
            fields.insert(0, json!({"key": SIGN_IN, "label": "Brokerage sign-in", "kind": "secret", "required": false, "needed": true, "help": help}));
        }
        json!({
            "name": self.api,
            "label": if self.title.is_empty() { &self.api } else { &self.title },
            "help": self.description,
            "fields": fields,
            "environments": environments,
            "sign_in": self.sign_in.is_some(),
            "capabilities": {
                "options": self.supports_options(),
                "multileg": self.supports_multileg(),
                "lookup_by_client_id": self.order_by_client_id.is_some(),
                "option_listings": self.option_expirations.is_some() && self.option_strikes.is_some(),
                "option_chain": self.option_chain.is_some(),
                "trading_hours": self.trading_hours.is_some(),
            },
        })
    }
}

/// Settings every connection has, whatever its mapping (same shape as a mapping's `fields`).
pub fn common_fields() -> Value {
    json!([
        {"key": "name", "label": "Connection name", "kind": "text", "required": true, "help": "Letters, digits, - or _; deployments refer to it"},
        {"key": "description", "label": "Description", "kind": "text", "required": false, "help": ""},
        {"key": "environment", "label": "Environment", "kind": "select", "required": true, "default": "paper", "options": ["paper", "live"], "help": "Paper uses the brokerage's test money. Live is real money and also needs the server's --allow-live and the two value limits"},
        {"key": "limits.max_order_value", "label": "Largest single order (account currency)", "kind": "number", "required": false, "required_for_live": true, "help": "Required for live"},
        {"key": "limits.max_position_value", "label": "Largest position after a fill", "kind": "number", "required": false, "required_for_live": true, "help": "Required for live"},
        {"key": "limits.max_orders", "label": "Most orders per deployment", "kind": "integer", "min": 0, "required": false, "help": ""},
        {"key": "limits.symbols", "label": "Only these symbols", "kind": "list", "required": false, "help": "Empty allows every symbol"},
        {"key": "base_url", "label": "Test server", "kind": "url", "required": false, "help": "Paper only: send every request to a local stand-in (http://127.0.0.1:...) instead of the brokerage"}
    ])
}

/// The brokerage section of a settings page, in the same shape as the database's
/// (`com::db::settings_schema`): one entry per mapping under `backends`, the settings every
/// connection has under `common`, and the actions. `key` is the field that picks the
/// mapping; `multiple` says a page holds several connections.
///
/// ```json
/// { "section": "brokers", "title": "Brokerage accounts", "key": "mapping", "multiple": true,
///   "backends": [ { "name": "tradier", "label": "Tradier", "help": "...",
///                   "fields": [ { "key": "credentials.token", "label": "Access token", "kind": "secret",
///                                 "required": false, "needed": true, "help": "..." } ],
///                   "environments": [ { "id": "paper", "label": "...", "real_money": false, "hosts": ["sandbox.tradier.com"], "default": true } ],
///                   "capabilities": { "options": true, "multileg": true, ... } } ],
///   "common": [ ...fields every connection has... ],
///   "actions": [ { "id": "test_connection", "label": "Test connection" } ] }
/// ```
pub fn settings_schema(mappings: &[Mapping]) -> Value {
    json!({
        "section": "brokers",
        "title": "Brokerage accounts",
        "key": "mapping",
        "multiple": true,
        "backends": mappings.iter().map(Mapping::settings_schema).collect::<Vec<_>>(),
        "common": common_fields(),
        "actions": [
            {"id": "test_connection", "label": "Test connection", "help": "Reads the account, positions, open orders and a quote; never places an order"}
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_urls() {
        assert_eq!(host("https://user@Api.Example.com:443/x"), "api.example.com");
        assert!(is_local("http://127.0.0.1:9"));
        assert!(!is_local("http://example.com"));
        assert!(check_url("x", "http://127.0.0.1:9", false).is_ok());
        assert!(check_url("x", "http://127.0.0.1:9", true).is_err());
        assert!(check_url("x", "http://example.com", false).is_err());
        assert!(check_url("x", "https://a.example/{x}", false).is_err());
    }

    #[test]
    fn client_ids_are_rewritten_to_fit() {
        let r = ClientIdRule { charset: Charset::AlnumDash, replace: None, max_len: Some(6), uuid: false };
        assert_eq!(r.apply("dep_1/x"), "dep-1-");
        assert_eq!(ClientIdRule::default().apply("a_b"), "a_b");
    }

    #[test]
    fn placeholders_are_found() {
        assert_eq!(placeholders("{a}/{b:number}/{c?}"), ["a", "b", "c"]);
    }
}
