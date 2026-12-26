//! The provider mapping: one JSON document per market-data API that says where
//! each operation lives, which reply fields mean what, which bar sizes the API
//! serves and which API keys it needs. See `docs/data-providers.md`.
//!
//! A mapping never contains a secret. It declares key names in `keys` and refers
//! to them as `${NAME}`; values come from the user's settings or environment
//! (see [`crate::keys`]).

use crate::barsize::BarSize;
use crate::hours::TradingHours;
use crate::json;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// Short id: letters, digits, `-` or `_`. Also the file name (`<name>.json`).
    pub name: String,
    /// One or two sentences for people choosing a provider.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Where the provider documents its API (shown as a link).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs_url: Option<String>,
    /// Root of the REST API, e.g. `https://api.example.com`.
    pub base_url: String,
    /// Environment variables (names ending in `_URL`) that, when set on the server, replace
    /// `base_url`. Handy for a local stand-in or a proxy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_url_env: Vec<String>,
    /// The secrets this API needs. Refer to them as `${NAME}` in headers, query or stream settings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<KeyDecl>,
    /// Headers sent with every request.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Query parameters added to every request.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub query: BTreeMap<String, String>,
    /// Request timeout (default 15 s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Minimum time between two requests, to stay within the provider's rate limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_request_interval_ms: Option<u64>,
    /// When the API answers "too many requests" (HTTP 429), wait this long and ask again, up to
    /// five times. Without it that answer is an error at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_wait_ms: Option<u64>,
    /// Time zone of times written without an offset, in requests and replies (IANA name, default UTC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    /// How our symbols are written for this API.
    #[serde(default, skip_serializing_if = "SymbolMap::is_default")]
    pub symbols: SymbolMap,
    /// Bar sizes the API serves natively: our size (`1min`, `1h`, `1day`...) -> the API's word for it.
    /// Larger sizes that are whole multiples of these are built by merging bars.
    #[serde(default)]
    pub bar_sizes: BTreeMap<String, String>,
    /// How to recognise an error reply that came back with HTTP 200.
    #[serde(default, skip_serializing_if = "ErrorMap::is_default")]
    pub errors: ErrorMap,
    /// History (OHLCV bars). Several entries when the API uses different endpoints for different bar sizes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<HistoryEndpoint>,
    /// The latest price of one symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<QuoteEndpoint>,
    /// The first time the API has history for (optional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest: Option<EarliestEndpoint>,
    /// Which markets are open (optional; lets the data server skip fetches while a market is closed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markets: Option<MarketsEndpoint>,
    /// News headlines about a symbol (optional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub news: Option<NewsEndpoint>,
    /// The market's calendar: which days it trades and from when to when (optional). A trading
    /// calendar in Studio can be filled from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trading_hours: Option<TradingHours>,
    /// Live prices pushed over a WebSocket (optional; without it live prices are polled from `quote`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<StreamSpec>,
}

/// A secret the API needs, e.g. an API key or token.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct KeyDecl {
    /// Upper-case name used as `${NAME}` and as the environment variable that can supply it.
    pub name: String,
    /// Label for the settings form, e.g. "API key".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// Where to get it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Case {
    #[default]
    AsIs,
    Upper,
    Lower,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct SymbolMap {
    #[serde(default)]
    pub case: Case,
    /// Our symbol -> the API's symbol, for symbols written differently (e.g. `BTC/USD` -> `BTCUSD`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rename: BTreeMap<String, String>,
    /// What the API writes in place of `/` in a pair: `-` turns `BTC/USD` into `BTC-USD`, an empty
    /// text into `BTCUSD`. Default: the `/` stays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slash: Option<String>,
    /// Added to a symbol that has no `.` in it, e.g. `.US` for an API that wants the exchange.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
}

impl SymbolMap {
    fn is_default(&self) -> bool {
        *self == SymbolMap::default()
    }

    pub fn to_api(&self, ours: &str) -> String {
        if let Some(r) = self.rename.get(ours) {
            return r.clone();
        }
        let mut s = match self.case {
            Case::AsIs => ours.to_owned(),
            Case::Upper => ours.to_uppercase(),
            Case::Lower => ours.to_lowercase(),
        };
        if let Some(with) = &self.slash {
            s = s.replace('/', with);
        }
        match &self.suffix {
            Some(x) if !s.contains('.') => s + x,
            _ => s,
        }
    }

    /// Our symbol for an API symbol, chosen among `ours`.
    pub fn from_api(&self, api: &str, ours: &[String]) -> Option<String> {
        ours.iter().find(|o| self.to_api(o) == api).or_else(|| ours.iter().find(|o| self.to_api(o).eq_ignore_ascii_case(api))).cloned()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct ErrorMap {
    /// Condition that marks an error reply, e.g. `status=error` (`path=value`, `path!=value`, joined with `&`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// Where the error text is, e.g. `message|errors.error` (first one present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Condition for a reply that only means "no bars in this range" (some APIs answer that with
    /// an error), e.g. `message~no data`. Such replies count as an empty page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_data: Option<String>,
}

impl ErrorMap {
    fn is_default(&self) -> bool {
        *self == ErrorMap::default()
    }
}

fn get() -> String {
    "GET".into()
}

fn is_get(m: &String) -> bool {
    m.eq_ignore_ascii_case("GET")
}

/// One HTTP request. `path` is joined to `base_url` (an absolute URL must be on the same host).
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(default = "get", skip_serializing_if = "is_get")]
    pub method: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub query: BTreeMap<String, String>,
    /// JSON body (for APIs that want POST).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Value>,
    /// Where the useful object (or list) is in the reply. Default: the whole reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Page {
    /// The API returns the newest `limit` bars of the range: ask again for the part before them.
    #[default]
    Backward,
    /// The API returns the oldest `limit` bars of the range: ask again for the part after them.
    Forward,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HistoryEndpoint {
    /// Which of `bar_sizes` this endpoint serves (default: all of them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bar_sizes: Vec<BarSize>,
    /// Placeholders: `{symbol} {bar_size} {start} {end} {limit}`.
    #[serde(flatten)]
    pub request: Request,
    /// How `{start}`/`{end}` are written: `unix`, `unix_ms`, or a strftime pattern such as `%Y-%m-%d %H:%M:%S`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_format: Option<String>,
    /// Most bars the API returns per request; more are fetched page by page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default)]
    pub page: Page,
    /// Condition that says the reply is not the last page, e.g. `next_page_token` (present). For
    /// APIs that can send fewer than `limit` bars and still have more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<String>,
    /// Ask for at most this many bars' worth of time per request, for APIs that refuse a longer
    /// range. A long range is asked for in pieces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bars: Option<u32>,
    /// The same, in days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_days: Option<u32>,
    /// Fields of one bar (paths inside each element of the list at `at`).
    pub map: BarMap,
    /// Descriptive fields (paths inside the whole reply), e.g. `exchange`, `currency`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BarMap {
    /// Bar start time. Unix seconds or milliseconds, or text (the format is detected; see `time_format`).
    pub time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low: Option<String>,
    pub close: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// The close after splits and dividends, when the other prices are as traded. All four prices
    /// are then scaled by the same factor, so a split does not look like a crash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjusted_close: Option<String>,
    /// Format of `time` when it is text and not detected automatically. `utc_date` keeps only the
    /// UTC date, for daily bars stamped at some hour of their day (midnight in New York, say).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_format: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NewsEndpoint {
    /// Placeholders: `{symbol} {start} {end}`.
    #[serde(flatten)]
    pub request: Request,
    /// How `{start}`/`{end}` are written: `unix`, `unix_ms`, or a strftime pattern such as `%Y-%m-%d`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_format: Option<String>,
    /// Ask for at most this many days at a time (for APIs that cap the items per reply).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_days: Option<u32>,
    /// How this API writes the symbol, when it differs from `symbols` (e.g. a company name).
    #[serde(default, skip_serializing_if = "SymbolMap::is_default")]
    pub symbols: SymbolMap,
    /// Fields of one article (paths inside each element of the list at `at`).
    pub map: NewsMap,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NewsMap {
    /// When it was published.
    pub time: String,
    pub headline: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Format of `time` when it is text and not detected automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_format: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct QuoteEndpoint {
    /// Placeholder: `{symbol}`.
    #[serde(flatten)]
    pub request: Request,
    /// Field paths: `last` (or `bid` and `ask`), optional `open high low close volume time`.
    pub map: BTreeMap<String, String>,
    /// How often live prices may be polled (seconds). The provider's rate limit decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EarliestEndpoint {
    /// Placeholders: `{symbol} {bar_size}`.
    #[serde(flatten)]
    pub request: Request,
    /// Path of the time field.
    pub time: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MarketsEndpoint {
    #[serde(flatten)]
    pub request: Request,
    /// Field paths: `name`, `open` (required); `code country opens_in closes_in opens_at closes_at`.
    /// `*_in` are durations (seconds or `HH:MM:SS`), `*_at` are times.
    pub map: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VolumeKind {
    /// Volume is the day's running total.
    #[default]
    Cumulative,
    /// Volume is the size of this trade.
    PerTick,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StreamSpec {
    /// WebSocket URL (`wss://...`). May use `${NAME}` keys in `query`.
    pub url: String,
    /// Environment variables (ending in `_URL`) that replace the scheme and host of `url`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub url_env: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub query: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Message sent after connecting. Placeholders: `{symbols}` (joined with `separator`), or
    /// `{each_symbol}` in a list, whose item is then repeated for every symbol.
    pub subscribe: Value,
    #[serde(default = "comma")]
    pub separator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat: Option<Heartbeat>,
    /// Where the events are in a message, if it holds a list. Default: the message is one event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Which events are prices, e.g. `event=price`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// Which events mean the provider refused the connection or the subscription, e.g. `type=error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_when: Option<String>,
    /// Where such an event has its text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Field paths: `symbol`, `price` (required); `time`, `volume`.
    pub map: BTreeMap<String, String>,
    #[serde(default)]
    pub volume: VolumeKind,
}

fn comma() -> String {
    ",".into()
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Heartbeat {
    pub every_secs: u64,
    pub message: Value,
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn valid_key_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 64 && n.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') && !n.starts_with(|c: char| c.is_ascii_digit())
}

/// The host (and port) of a URL, lower-cased.
pub fn host_of(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    Some(match u.port() {
        Some(p) => format!("{host}:{p}"),
        None => host,
    })
}

/// Names of `${NAME}` placeholders in a value.
pub fn key_refs(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => {
            let mut rest = s.as_str();
            while let Some(i) = rest.find("${") {
                let after = &rest[i + 2..];
                let Some(j) = after.find('}') else { break };
                out.push(after[..j].to_owned());
                rest = &after[j + 1..];
            }
        }
        Value::Array(a) => a.iter().for_each(|x| key_refs(x, out)),
        Value::Object(o) => o.values().for_each(|x| key_refs(x, out)),
        _ => (),
    }
}

impl Spec {
    /// Parse and check a mapping (reads no environment and no secrets).
    pub fn parse(v: &Value) -> Result<Spec, String> {
        let spec: Spec = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        spec.check()?;
        Ok(spec)
    }

    pub fn parse_str(s: &str) -> Result<Spec, String> {
        let v: Value = serde_json::from_str(s).map_err(|e| format!("not valid JSON: {e}"))?;
        Self::parse(&v)
    }

    /// JSON Schema of a mapping, for editors and settings forms.
    pub fn schema() -> Value {
        serde_json::to_value(schemars::schema_for!(Spec)).unwrap_or(Value::Null)
    }

    pub fn key_names(&self) -> Vec<String> {
        self.keys.iter().map(|k| k.name.clone()).collect()
    }

    /// Bar sizes the API serves natively, smallest first.
    pub fn native_sizes(&self) -> Vec<BarSize> {
        let mut v: Vec<BarSize> = self.bar_sizes.keys().filter_map(|k| BarSize::parse(k)).collect();
        v.sort_by_key(|b| (b.secs(), b.unit));
        v
    }

    /// The API's word for a native size.
    pub fn api_size(&self, size: &BarSize) -> Option<&str> {
        self.bar_sizes.iter().find(|(k, _)| BarSize::parse(k).as_ref() == Some(size)).map(|(_, v)| v.as_str())
    }

    /// The history endpoint that serves a native size.
    pub fn history_for(&self, size: &BarSize) -> Option<&HistoryEndpoint> {
        self.api_size(size)?;
        self.history.iter().find(|h| h.bar_sizes.is_empty() || h.bar_sizes.contains(size))
    }

    /// How bars of `size` are obtained: the native size to fetch (itself, or a smaller one to merge).
    pub fn plan(&self, size: &BarSize) -> Option<BarSize> {
        if self.history_for(size).is_some() {
            return Some(*size);
        }
        self.native_sizes().into_iter().rev().find(|n| self.history_for(n).is_some() && size.is_multiple_of(n))
    }

    fn check(&self) -> Result<(), String> {
        if !valid_name(&self.name) {
            return Err("`name` must be 1-40 letters, digits, `-` or `_`".into());
        }
        if !(self.base_url.starts_with("https://") || self.base_url.starts_with("http://")) || host_of(&self.base_url).is_none() {
            return Err("`base_url` must be an http(s) URL".into());
        }
        for n in &self.base_url_env {
            if !valid_key_name(n) || !n.ends_with("_URL") {
                return Err(format!("`base_url_env`: `{n}` must be an upper-case name ending in _URL"));
            }
        }
        let mut declared = vec![];
        for k in &self.keys {
            if !valid_key_name(&k.name) {
                return Err(format!("key `{}`: names are upper-case letters, digits and `_`", k.name));
            }
            if declared.contains(&k.name) {
                return Err(format!("key `{}` is declared twice", k.name));
            }
            declared.push(k.name.clone());
        }
        let mut used = vec![];
        let as_value = serde_json::to_value(self).map_err(|e| e.to_string())?;
        key_refs(&as_value, &mut used);
        for u in &used {
            if !declared.contains(u) {
                return Err(format!("`${{{u}}}` is used but not declared in `keys`"));
            }
        }
        if let Some(tz) = &self.time_zone {
            tz.parse::<chrono_tz::Tz>().map_err(|_| format!("`time_zone`: `{tz}` is not an IANA time zone name"))?;
        }
        for k in self.bar_sizes.keys() {
            BarSize::parse(k).ok_or_else(|| format!("`bar_sizes`: `{k}` is not a bar size (examples: 1min, 1h, 1day)"))?;
        }
        if self.history.is_empty() && self.quote.is_none() && self.stream.is_none() && self.news.is_none() && self.trading_hours.is_none() {
            return Err("describe at least one of `history`, `quote`, `stream`, `news` or `trading_hours`".into());
        }
        if !self.history.is_empty() && self.bar_sizes.is_empty() {
            return Err("`history` needs `bar_sizes`".into());
        }
        let base_host = host_of(&self.base_url);
        let check_req = |what: &str, r: &Request, allowed: &[&str]| -> Result<(), String> {
            reqwest::Method::from_bytes(r.method.to_uppercase().as_bytes()).map_err(|_| format!("`{what}.method` is not an HTTP method"))?;
            if r.path.starts_with("http://") || r.path.starts_with("https://") {
                if host_of(&r.path) != base_host {
                    return Err(format!("`{what}.path` must be on the same host as `base_url`"));
                }
            }
            let vars: BTreeMap<&str, String> = allowed.iter().map(|a| (*a, String::new())).collect();
            json::render(&r.path, &vars).map_err(|e| format!("`{what}.path`: {e}"))?;
            for v in r.query.values() {
                json::render(v, &vars).map_err(|e| format!("`{what}.query`: {e}"))?;
            }
            if let Some(b) = &r.body {
                json::render_value(b, &vars).map_err(|e| format!("`{what}.body`: {e}"))?;
            }
            Ok(())
        };
        for (i, h) in self.history.iter().enumerate() {
            let what = format!("history[{i}]");
            check_req(&what, &h.request, &["symbol", "bar_size", "start", "end", "limit"])?;
            for s in &h.bar_sizes {
                if self.api_size(s).is_none() {
                    return Err(format!("`{what}.bar_sizes`: `{s}` is not in `bar_sizes`"));
                }
            }
            if h.limit == Some(0) {
                return Err(format!("`{what}.limit` must be at least 1"));
            }
            if h.window_bars == Some(0) || h.window_days == Some(0) {
                return Err(format!("`{what}.window_bars` and `window_days` must be at least 1"));
            }
        }
        if let Some(q) = &self.quote {
            check_req("quote", &q.request, &["symbol"])?;
            if !q.map.contains_key("last") && !(q.map.contains_key("bid") && q.map.contains_key("ask")) {
                return Err("`quote.map` needs `last` (or both `bid` and `ask`)".into());
            }
            if q.poll_secs == Some(0) {
                return Err("`quote.poll_secs` must be at least 1".into());
            }
        }
        if let Some(n) = &self.news {
            check_req("news", &n.request, &["symbol", "start", "end"])?;
            if n.window_days == Some(0) {
                return Err("`news.window_days` must be at least 1".into());
            }
        }
        if let Some(e) = &self.earliest {
            check_req("earliest", &e.request, &["symbol", "bar_size"])?;
        }
        if let Some(m) = &self.markets {
            check_req("markets", &m.request, &[])?;
            for k in ["name", "open"] {
                if !m.map.contains_key(k) {
                    return Err(format!("`markets.map` needs `{k}`"));
                }
            }
        }
        if let Some(h) = &self.trading_hours {
            check_req("trading_hours", &h.request, &["start", "end", "year", "month"])?;
            h.check()?;
        }
        if let Some(s) = &self.stream {
            if !(s.url.starts_with("wss://") || s.url.starts_with("ws://")) || host_of(&s.url).is_none() {
                return Err("`stream.url` must be a ws(s):// URL".into());
            }
            for n in &s.url_env {
                if !valid_key_name(n) || !n.ends_with("_URL") {
                    return Err(format!("`stream.url_env`: `{n}` must be an upper-case name ending in _URL"));
                }
            }
            for k in ["symbol", "price"] {
                if !s.map.contains_key(k) {
                    return Err(format!("`stream.map` needs `{k}`"));
                }
            }
            let vars = BTreeMap::from([("symbols", String::new())]);
            json::render_value(&json::each_symbol(&s.subscribe, &[String::new()]), &vars).map_err(|e| format!("`stream.subscribe`: {e}"))?;
            if let Some(h) = &s.heartbeat {
                if h.every_secs == 0 {
                    return Err("`stream.heartbeat.every_secs` must be at least 1".into());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn minimal() -> Value {
        json!({
            "name": "demo",
            "base_url": "https://api.example.com",
            "keys": [{"name": "DEMO_KEY"}],
            "query": {"token": "${DEMO_KEY}"},
            "bar_sizes": {"1min": "1m", "1day": "D"},
            "history": [{"path": "/bars/{symbol}", "query": {"res": "{bar_size}", "from": "{start}"}, "map": {"time": "t", "close": "c"}}],
            "quote": {"path": "/quote", "query": {"s": "{symbol}"}, "map": {"last": "p"}}
        })
    }

    #[test]
    fn a_minimal_mapping_parses_and_plans_sizes() {
        let s = Spec::parse(&minimal()).unwrap();
        assert_eq!(s.native_sizes().iter().map(|b| b.to_string()).collect::<Vec<_>>(), ["1min", "1day"]);
        assert_eq!(s.api_size(&"daily".parse().unwrap()), Some("D"));
        assert_eq!(s.plan(&"15min".parse().unwrap()), Some("1min".parse().unwrap()));
        assert_eq!(s.plan(&"1month".parse().unwrap()), Some("1day".parse().unwrap()));
        assert_eq!(s.plan(&"30s".parse().unwrap()), None);
        let round = Spec::parse(&serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(round, s);
    }

    #[test]
    fn rejects_undeclared_keys_foreign_hosts_and_bad_fields() {
        let cases: Vec<(Value, &str)> = vec![
            (json!({"query": {"token": "${HOME_SECRET}"}}), "not declared"),
            (json!({"quote": {"path": "https://evil.example.net/q", "map": {"last": "p"}}}), "same host"),
            (json!({"base_url_env": ["DEMO_KEY"]}), "_URL"),
            (json!({"bar_sizes": {"1fortnight": "x"}}), "not a bar size"),
            (json!({"quote": {"path": "/q/{ticker}", "map": {"last": "p"}}}), "{ticker}"),
            (json!({"quote": {"path": "/q", "map": {"bid": "b"}}}), "needs `last`"),
            (json!({"time_zone": "Mars/Olympus"}), "IANA"),
            (json!({"name": "../x"}), "`name`"),
            (json!({"surprise": 1}), "unknown field"),
            (json!({"stream": {"url": "wss://x.example", "subscribe": {"s": "{each_symbol}"}, "map": {"symbol": "s", "price": "p"}}}), "each_symbol"),
            (json!({"history": [{"path": "/b", "window_bars": 0, "map": {"time": "t", "close": "c"}}]}), "window_bars"),
            (json!({"stream": {"url": "https://x", "subscribe": {}, "map": {"symbol": "s", "price": "p"}}}), "ws(s)"),
        ];
        for (patch, why) in cases {
            let mut v = minimal();
            for (k, x) in patch.as_object().unwrap() {
                v[k] = x.clone();
            }
            let e = Spec::parse(&v).unwrap_err();
            assert!(e.contains(why), "{patch}: {e}");
        }
    }

    #[test]
    fn symbols_map_both_ways() {
        let m = SymbolMap { case: Case::Upper, rename: BTreeMap::from([("BTC/USD".to_owned(), "BTCUSD".to_owned())]), ..Default::default() };
        assert_eq!(m.to_api("aapl"), "AAPL");
        assert_eq!(m.to_api("BTC/USD"), "BTCUSD");
        let ours = vec!["aapl".to_owned(), "BTC/USD".to_owned()];
        assert_eq!(m.from_api("BTCUSD", &ours).as_deref(), Some("BTC/USD"));
        assert_eq!(m.from_api("AAPL", &ours).as_deref(), Some("aapl"));

        let m = SymbolMap { slash: Some("-".into()), ..Default::default() };
        assert_eq!((m.to_api("BTC/USD").as_str(), m.to_api("BTC-USD").as_str()), ("BTC-USD", "BTC-USD"));
        assert_eq!(m.from_api("BTC-USD", &ours).as_deref(), Some("BTC/USD"));
        let m = SymbolMap { slash: Some(String::new()), suffix: Some(".US".into()), ..Default::default() };
        assert_eq!((m.to_api("BTC/USD").as_str(), m.to_api("AAPL").as_str(), m.to_api("VOD.LSE").as_str()), ("BTCUSD.US", "AAPL.US", "VOD.LSE"));
    }

    #[test]
    fn the_schema_describes_the_mapping() {
        let s = Spec::schema();
        assert!(s["properties"]["base_url"].is_object());
        assert!(s["required"].as_array().unwrap().iter().any(|x| x == "name"));
    }
}
