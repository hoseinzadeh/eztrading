//! A broker *mapping*: how one brokerage's HTTP API expresses the platform's
//! operations (account, positions, quotes, orders, option spreads).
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
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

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

fn default_error_paths() -> Vec<String> {
    ["message", "error", "errors.error", "fault.faultstring", "detail", "errors[0]"].into_iter().map(String::from).collect()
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
    pub path: String,
    #[serde(default)]
    pub query: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<Value>,
    /// Where the useful object is (or the array, for lists). Default: the whole reply.
    #[serde(default)]
    pub at: Option<String>,
    /// For a list: take the item whose field at this path equals what is looked up
    /// (the symbol for `quote`, the client id for `order_by_client_id`).
    #[serde(default)]
    pub find: Option<String>,
    /// For `open_orders` and `order_by_client_id`: the list comes in pages.
    #[serde(default)]
    pub paging: Option<Paging>,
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
    pub path: String,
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
    pub path: String,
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
}

fn whole() -> QtyRule {
    QtyRule::Whole
}

impl Default for QuantityRules {
    fn default() -> Self {
        Self { equity: QtyRule::Any, option: QtyRule::Whole }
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
}

impl ClientIdRule {
    pub fn apply(&self, id: &str) -> String {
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
pub(crate) fn is_local(url: &str) -> bool {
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
        let m: Mapping = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        m.check(v)?;
        Ok(m)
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
                    None => ["symbol", "underlying", "option_symbol", "class", "side", "qty", "tif", "client_id", "limit", "stop", "price", "id", "i", "expiry"].contains(&p.as_str()),
                };
                if !known && bad.is_none() {
                    bad = Some(p);
                }
            }
        });
        if let Some(p) = bad {
            return Err(format!("`{{{p}}}` is not a known placeholder (credentials must be declared under `credentials`)"));
        }
        let mut paths: Vec<(&str, &str, &str)> = vec![
            ("account", &self.account.path, &self.account.method),
            ("positions", &self.positions.path, &self.positions.method),
            ("quote", &self.quote.path, &self.quote.method),
            ("place_order", &self.place_order.path, &self.place_order.method),
            ("cancel_order", &self.cancel_order.path, &self.cancel_order.method),
            ("order", &self.order.path, &self.order.method),
            ("open_orders", &self.open_orders.path, &self.open_orders.method),
        ];
        if let Some(l) = &self.order_by_client_id {
            paths.push(("order_by_client_id", &l.path, &l.method));
        }
        if let Some(m) = &self.place_multileg {
            paths.push(("place_multileg", &m.path, &m.method));
        }
        if let Some(e) = &self.option_expirations {
            paths.push(("option_expirations", &e.path, &e.method));
        }
        if let Some(e) = &self.option_strikes {
            paths.push(("option_strikes", &e.path, &e.method));
        }
        if let Some(e) = &self.option_chain {
            paths.push(("option_chain", &e.path, &e.method));
        }
        for e in std::iter::once(&self.open_orders).chain(&self.order_by_client_id) {
            if e.paging.as_ref().is_some_and(|p| p.per_page == 0) {
                return Err("`paging.per_page` must be at least 1".into());
            }
        }
        for (what, path, method) in paths {
            Method::from_bytes(method.to_uppercase().as_bytes()).map_err(|_| format!("`{what}.method` is not an HTTP method"))?;
            if !(path.starts_with('/') || path.starts_with("{url.")) {
                return Err(format!("`{what}.path` must start with `/` or `{{url.NAME}}` (requests only go to the hosts under `environments`)"));
            }
            if path.starts_with("{url.") && !path.split_once('}').is_some_and(|(_, rest)| rest.starts_with('/')) {
                return Err(format!("`{what}.path`: `{{url.NAME}}` must be followed by `/`"));
            }
        }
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
        let fields: Vec<Value> = self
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
        json!({
            "name": self.api,
            "label": if self.title.is_empty() { &self.api } else { &self.title },
            "help": self.description,
            "fields": fields,
            "environments": environments,
            "capabilities": {
                "options": self.supports_options(),
                "multileg": self.supports_multileg(),
                "lookup_by_client_id": self.order_by_client_id.is_some(),
                "option_listings": self.option_expirations.is_some() && self.option_strikes.is_some(),
                "option_chain": self.option_chain.is_some(),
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
        let r = ClientIdRule { charset: Charset::AlnumDash, replace: None, max_len: Some(6) };
        assert_eq!(r.apply("dep_1/x"), "dep-1-");
        assert_eq!(ClientIdRule::default().apply("a_b"), "a_b");
    }

    #[test]
    fn placeholders_are_found() {
        assert_eq!(placeholders("{a}/{b:number}/{c?}"), ["a", "b", "c"]);
    }
}
