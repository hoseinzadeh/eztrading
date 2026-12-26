//! A connected provider: a mapping plus resolved keys, ready to fetch history,
//! quotes and market hours over HTTP.

use crate::barsize::BarSize;
use crate::hours::{Failed, Filled};
use crate::json::{self, matches, number, pick, text};
use crate::keys::Keys;
use crate::spec::{host_of, HistoryEndpoint, Page, Request, Spec};
use crate::time;
use reqwest::blocking::Client;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use reqwest::Method;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The mapping is wrong or asks for something it does not describe.
    Config,
    /// A key is missing or the provider refused it.
    Auth,
    /// The provider could not be reached or answered with a server error.
    Network,
    /// The provider answered with an error.
    Provider,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
    fn config(m: impl Into<String>) -> Self {
        Self::new(ErrorKind::Config, m)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// One bar. `time` is the bar's start (unix seconds, UTC).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Bar {
    pub time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct History {
    pub bars: Vec<Bar>,
    /// Descriptive fields the mapping's `meta` asked for (exchange, currency...).
    pub meta: BTreeMap<String, String>,
}

/// One news article about a symbol.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NewsItem {
    /// When it was published (Unix seconds).
    pub time: i64,
    pub headline: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub url: String,
}

const MAX_NEWS_REQUESTS: usize = 60;
const NEWS_RETRIES: u64 = 4;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Quote {
    pub last: Option<f64>,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub open: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub close: Option<f64>,
    pub volume: Option<f64>,
    pub time: Option<i64>,
}

impl Quote {
    /// The last trade, or the middle of bid and ask.
    pub fn price(&self) -> Option<f64> {
        self.last.filter(|p| *p > 0.0).or_else(|| match (self.bid, self.ask) {
            (Some(b), Some(a)) if b > 0.0 && a > 0.0 => Some((a + b) / 2.0),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MarketInfo {
    pub name: String,
    pub code: Option<String>,
    pub country: Option<String>,
    pub open: bool,
    pub opens_at: Option<i64>,
    pub closes_at: Option<i64>,
}

/// Most requests made for one history call. A range that needs more is refused rather than cut short.
const MAX_REQUESTS: usize = 500;

/// How often a "too many requests" answer is waited out (`rate_limit_wait_ms`).
const RATE_LIMIT_WAITS: usize = 5;

pub struct Source {
    spec: Spec,
    base: String,
    hosts: Vec<String>,
    stream_url: Option<String>,
    headers: BTreeMap<String, String>,
    query: BTreeMap<String, String>,
    stream_headers: BTreeMap<String, String>,
    stream_query: BTreeMap<String, String>,
    secrets: Vec<String>,
    /// Key values under `$NAME`, for `${NAME}` in endpoint templates.
    key_vars: BTreeMap<String, String>,
    tz: chrono_tz::Tz,
    client: Mutex<Option<Client>>,
    last_request: Mutex<Option<Instant>>,
    public_only: bool,
}

/// The URL to use: the first set `*_URL` override, else the mapping's.
fn effective_url(mapped: &str, overrides: &[String], keys: &Keys) -> (String, bool) {
    for n in overrides {
        if let Some(v) = keys.env(n) {
            return (v.trim().trim_end_matches('/').to_owned(), true);
        }
    }
    (mapped.trim_end_matches('/').to_owned(), false)
}

/// Replace the scheme and host of `url` with those of `origin` (keeping its path).
fn rebase(url: &str, origin: &str) -> String {
    match (url::Url::parse(url), url::Url::parse(origin)) {
        (Ok(u), Ok(o)) => {
            let mut path = o.path().trim_end_matches('/').to_owned();
            path.push_str(u.path());
            format!("{}://{}{}", o.scheme(), o.host_str().map(|h| match o.port() { Some(p) => format!("{h}:{p}"), None => h.to_owned() }).unwrap_or_default(), path)
        }
        _ => url.to_owned(),
    }
}

fn substitute(s: &str, keys: &BTreeMap<String, String>) -> String {
    let mut out = s.to_owned();
    for (k, v) in keys {
        out = out.replace(&format!("${{{k}}}"), v);
    }
    out
}

/// Whether an address is on the public internet (not this machine or a private network).
pub fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let [x, y, ..] = a.octets();
            !(a.is_private() || a.is_loopback() || a.is_link_local() || a.is_multicast() || a.is_broadcast() || a.is_documentation() || x == 0 || x >= 240 || (x == 100 && (64..128).contains(&y)))
        }
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(v4) => public_ip(IpAddr::V4(v4)),
            // Only global unicast (2000::/3).
            None => a.segments()[0] & 0xe000 == 0x2000,
        },
    }
}

impl Source {
    /// Where this provider's requests would go, and which of those hosts the user set
    /// through their own `*_URL` environment variables.
    pub fn hosts(spec: &Spec, keys: &Keys) -> (Vec<String>, Vec<String>) {
        let mut hosts = vec![];
        let mut user = vec![];
        let (base, o1) = effective_url(&spec.base_url, &spec.base_url_env, keys);
        if let Some(h) = host_of(&base) {
            if o1 {
                user.push(h.clone());
            }
            hosts.push(h);
        }
        if let Some(s) = &spec.stream {
            let (origin, o2) = effective_url(&s.url, &s.url_env, keys);
            let url = if o2 { rebase(&s.url, &origin) } else { s.url.clone() };
            if let Some(h) = host_of(&url) {
                if o2 && !user.contains(&h) {
                    user.push(h.clone());
                }
                if !hosts.contains(&h) {
                    hosts.push(h);
                }
            }
        }
        (hosts, user)
    }

    /// Resolve keys and get ready to talk to the provider. No request is made.
    pub fn connect(spec: &Spec, keys: &Keys) -> Result<Source> {
        let (base, _) = effective_url(&spec.base_url, &spec.base_url_env, keys);
        if !(base.starts_with("https://") || base.starts_with("http://")) || host_of(&base).is_none() {
            return Err(Error::config(format!("{}: the base URL from the environment is not an http(s) URL", spec.name)));
        }
        let (hosts, user_hosts) = Self::hosts(spec, keys);
        let values = keys.resolve(spec, &hosts, &user_hosts).map_err(|e| Error::new(ErrorKind::Auth, e))?;
        let secrets: Vec<String> = values.values().filter(|v| v.len() >= 4).cloned().collect();
        let sub = |m: &BTreeMap<String, String>| m.iter().map(|(k, v)| (k.clone(), substitute(v, &values))).collect::<BTreeMap<_, _>>();
        let stream_url = spec.stream.as_ref().map(|s| {
            let (origin, o) = effective_url(&s.url, &s.url_env, keys);
            if o { rebase(&s.url, &origin) } else { s.url.clone() }
        });
        let tz = spec.time_zone.as_deref().unwrap_or("UTC").parse().map_err(|_| Error::config("bad time_zone"))?;
        Ok(Source {
            base,
            hosts,
            stream_url,
            headers: sub(&spec.headers),
            query: sub(&spec.query),
            stream_headers: spec.stream.as_ref().map(|s| sub(&s.headers)).unwrap_or_default(),
            stream_query: spec.stream.as_ref().map(|s| sub(&s.query)).unwrap_or_default(),
            secrets,
            key_vars: values.iter().map(|(k, v)| (format!("${k}"), v.clone())).collect(),
            tz,
            spec: spec.clone(),
            client: Mutex::new(None),
            last_request: Mutex::new(None),
            public_only: false,
        })
    }

    /// Requests go to public `https` addresses only.
    pub fn public_only(mut self) -> Self {
        self.public_only = true;
        self
    }

    pub fn spec(&self) -> &Spec {
        &self.spec
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }

    pub fn hosts_in_use(&self) -> &[String] {
        &self.hosts
    }

    pub(crate) fn tz(&self) -> chrono_tz::Tz {
        self.tz
    }

    /// Replaces every key value in `s` with `***`.
    pub fn redact(&self, mut s: String) -> String {
        for sec in &self.secrets {
            s = s.replace(sec.as_str(), "***");
            let enc = json::encode(sec);
            if enc != *sec {
                s = s.replace(&enc, "***");
            }
        }
        s
    }

    pub(crate) fn key_vars(&self) -> impl Iterator<Item = (&String, &String)> {
        self.key_vars.iter()
    }

    pub(crate) fn stream_target(&self) -> Option<(String, &BTreeMap<String, String>, &BTreeMap<String, String>)> {
        self.stream_url.clone().map(|u| (u, &self.stream_query, &self.stream_headers))
    }

    // ---- HTTP -------------------------------------------------------------

    fn client(&self) -> Result<Client> {
        let mut g = self.client.lock().unwrap_or_else(|p| p.into_inner());
        if g.is_none() {
            let t = Duration::from_secs(self.spec.timeout_secs.unwrap_or(15).clamp(1, 120));
            let c = Client::builder()
                .timeout(t)
                // Some APIs are slow to connect; allow them more when their timeout is longer.
                .connect_timeout((t / 2).max(Duration::from_secs(5)))
                // A redirect could carry the key to another host.
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("ezt-data/0.1")
                .build()
                .map_err(|e| Error::new(ErrorKind::Network, format!("http client: {e}")))?;
            *g = Some(c);
        }
        Ok(g.as_ref().expect("just set").clone())
    }

    /// A client for one request to a public address: it connects to the address that was
    /// checked, whatever the name says a moment later.
    fn public_client(&self, url: &str) -> Result<Client> {
        let refused = |why: &str| Error::config(format!("{}: only public https addresses are allowed for this account ({why})", self.spec.name));
        let url = url::Url::parse(url).map_err(|_| refused("not an address"))?;
        if url.scheme() != "https" {
            return Err(refused("not https"));
        }
        let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
        let found: Vec<SocketAddr> = (host, url.port_or_known_default().unwrap_or(443)).to_socket_addrs().map_err(|_| refused(&format!("cannot find {host}")))?.collect();
        if found.is_empty() || !found.iter().all(|a| public_ip(a.ip())) {
            return Err(refused(&format!("{host} is not public")));
        }
        let t = Duration::from_secs(self.spec.timeout_secs.unwrap_or(15).clamp(1, 120));
        Client::builder()
            .timeout(t)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("ezt-data/0.1")
            .resolve(host, found[0])
            .no_proxy()
            .build()
            .map_err(|e| Error::new(ErrorKind::Network, format!("http client: {e}")))
    }

    fn throttle(&self) {
        let Some(ms) = self.spec.min_request_interval_ms.filter(|m| *m > 0) else { return };
        let mut g = self.last_request.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(last) = *g {
            let gap = Duration::from_millis(ms);
            let since = last.elapsed();
            if since < gap {
                std::thread::sleep(gap - since);
            }
        }
        *g = Some(Instant::now());
    }

    fn url(&self, r: &Request, vars: &BTreeMap<&str, String>) -> Result<String> {
        let mut enc: BTreeMap<&str, String> = vars.iter().map(|(k, v)| (*k, json::encode(v))).collect();
        for (k, v) in &self.key_vars {
            enc.insert(k.as_str(), json::encode(v));
        }
        let mut url = json::render(&r.path, &enc).map_err(Error::config)?;
        if url.starts_with("http://") || url.starts_with("https://") {
            // Absolute paths were checked against the mapping's host; with an override, keep to it.
            if host_of(&url) != host_of(&self.spec.base_url) {
                return Err(Error::config("an absolute path must be on the provider's host"));
            }
            if self.base != self.spec.base_url.trim_end_matches('/') {
                url = rebase(&url, &self.base);
            }
        } else if url.starts_with('/') {
            url = format!("{}{}", self.base, url);
        } else {
            url = format!("{}/{}", self.base, url);
        }
        let mut first = !url.contains('?');
        let mut add = |k: &str, v: &str| {
            url.push(if first { '?' } else { '&' });
            first = false;
            url.push_str(&json::encode(k));
            url.push('=');
            url.push_str(v);
        };
        for (k, v) in &r.query {
            let v = json::render(v, &enc).map_err(Error::config)?;
            if !v.is_empty() {
                add(k, &v);
            }
        }
        for (k, v) in &self.query {
            if !r.query.contains_key(k) {
                add(k, &json::encode(v));
            }
        }
        Ok(url)
    }

    /// One request; GETs are retried once on a transport failure or a 5xx.
    pub(crate) fn call(&self, r: &Request, vars: &BTreeMap<&str, String>) -> Result<Value> {
        let url = self.url(r, vars)?;
        let method = Method::from_bytes(r.method.to_uppercase().as_bytes()).map_err(|_| Error::config("bad method"))?;
        let body = match &r.body {
            Some(b) => {
                let mut all = vars.clone();
                for (k, v) in &self.key_vars {
                    all.insert(k.as_str(), v.clone());
                }
                Some(json::render_value(b, &all).map_err(Error::config)?)
            }
            None => None,
        };
        let mut attempts = if method == Method::GET { 2 } else { 1 };
        let mut waits = self.spec.rate_limit_wait_ms.map_or(0, |_| RATE_LIMIT_WAITS);
        let mut last = Error::new(ErrorKind::Network, "no attempt made");
        while attempts > 0 {
            attempts -= 1;
            self.throttle();
            let client = if self.public_only { self.public_client(&url)? } else { self.client()? };
            let mut rq = client.request(method.clone(), &url);
            for (k, v) in &self.headers {
                rq = rq.header(k, v);
            }
            if let Some(b) = &body {
                rq = rq.json(b);
            }
            let resp = match rq.send() {
                Ok(r) => r,
                Err(e) => {
                    last = Error::new(ErrorKind::Network, self.redact(format!("{}: cannot reach the provider: {}", self.spec.name, e.without_url())));
                    continue;
                }
            };
            let status = resp.status();
            if status.as_u16() == 429 && waits > 0 {
                waits -= 1;
                attempts += 1;
                std::thread::sleep(Duration::from_millis(self.spec.rate_limit_wait_ms.unwrap_or(0).min(60_000)));
                continue;
            }
            let txt = resp.text().unwrap_or_default();
            let parsed: Option<Value> = serde_json::from_str(&txt).ok();
            if let (Some(v), Some(cond)) = (&parsed, self.spec.errors.no_data.as_deref()) {
                if matches(v, cond) {
                    return Ok(Value::Null);
                }
            }
            let api_msg = parsed.as_ref().and_then(|v| self.error_message(v));
            if status.is_server_error() {
                last = Error::new(ErrorKind::Network, self.redact(format!("{}: HTTP {status}{}", self.spec.name, api_msg.map(|m| format!(": {m}")).unwrap_or_default())));
                continue;
            }
            if status.is_redirection() {
                return Err(Error::new(ErrorKind::Provider, format!("{}: the provider answered with a redirect (HTTP {status}); check base_url", self.spec.name)));
            }
            if !status.is_success() {
                let detail = api_msg.or_else(|| Some(txt.trim().chars().take(200).collect::<String>()).filter(|s| !s.is_empty())).unwrap_or_else(|| status.to_string());
                let kind = if status.as_u16() == 401 || status.as_u16() == 403 { ErrorKind::Auth } else { ErrorKind::Provider };
                return Err(Error::new(kind, self.redact(format!("{}: HTTP {}: {detail}", self.spec.name, status.as_u16()))));
            }
            let Some(v) = parsed else {
                return Err(Error::new(ErrorKind::Provider, format!("{}: the reply is not JSON (HTTP {status})", self.spec.name)));
            };
            if self.spec.errors.when.as_deref().map(|w| matches(&v, w)).unwrap_or(false) {
                let m = self.error_message(&v).unwrap_or_else(|| "request rejected".into());
                return Err(Error::new(ErrorKind::Provider, self.redact(format!("{}: {m}", self.spec.name))));
            }
            return Ok(v);
        }
        Err(last)
    }

    fn error_message(&self, v: &Value) -> Option<String> {
        self.spec.errors.message.as_deref().and_then(|p| pick(v, p)).and_then(text).filter(|s| !s.is_empty())
    }

    // ---- operations -------------------------------------------------------

    fn sym_vars<'a>(&self, symbol: &str) -> BTreeMap<&'a str, String> {
        BTreeMap::from([("symbol", self.spec.symbols.to_api(symbol))])
    }

    /// News about a symbol published in `[start, end]`, oldest first, without repeated
    /// headlines. A long range is asked for in pieces (`window_days`).
    pub fn news(&self, symbol: &str, start: i64, end: i64) -> Result<Vec<NewsItem>> {
        let n = self.spec.news.as_ref().ok_or_else(|| Error::config(format!("{} has no news endpoint", self.spec.name)))?;
        let names = if n.symbols == Default::default() { &self.spec.symbols } else { &n.symbols };
        let window = n.window_days.map_or(i64::MAX, |d| i64::from(d) * 86_400);
        let fmt = n.time_format.as_deref();
        let mut out: BTreeMap<(i64, String), NewsItem> = BTreeMap::new();
        let mut from = start;
        let mut asked = 0;
        while from <= end {
            asked += 1;
            if asked > MAX_NEWS_REQUESTS {
                return Err(Error::config(format!("that news range needs more than {MAX_NEWS_REQUESTS} requests; use a shorter range")));
            }
            let to = from.saturating_add(window - 1).min(end);
            let vars = BTreeMap::from([("symbol", names.to_api(symbol)), ("start", time::format(from, fmt, self.tz)), ("end", time::format(to, fmt, self.tz))]);
            // A long range is many requests; wait out a rate limit or a dropped
            // connection instead of losing the ones already made.
            let mut tries = 0;
            let v = loop {
                match self.call(&n.request, &vars) {
                    Err(e) if tries < NEWS_RETRIES && (e.kind == ErrorKind::Network || e.message.contains("HTTP 429")) => {
                        tries += 1;
                        std::thread::sleep(Duration::from_millis(self.spec.min_request_interval_ms.unwrap_or(1000).min(30_000) * tries));
                    }
                    other => break other?,
                }
            };
            for row in &json::list_at(&v, n.request.at.as_deref()) {
                let field = |p: &Option<String>| p.as_deref().and_then(|p| pick(row, p)).and_then(text).unwrap_or_default();
                let Some(at) = pick(row, &n.map.time).and_then(|t| time::parse(t, n.map.time_format.as_deref(), self.tz)) else { continue };
                let Some(headline) = pick(row, &n.map.headline).and_then(text).filter(|h| !h.trim().is_empty()) else { continue };
                if at < start || at > end {
                    continue;
                }
                let item = NewsItem { time: at, headline: headline.trim().to_owned(), summary: field(&n.map.summary), source: field(&n.map.source), url: field(&n.map.url) };
                out.insert((at, item.headline.clone()), item);
            }
            let Some(next) = to.checked_add(1) else { break };
            from = next;
        }
        // The same story is often carried by several sites on the same day.
        let mut seen = std::collections::HashSet::new();
        Ok(out.into_values().filter(|i| seen.insert((i.time.div_euclid(86_400), i.headline.to_lowercase()))).collect())
    }

    /// The latest quote for one symbol.
    pub fn quote(&self, symbol: &str) -> Result<Quote> {
        let q = self.spec.quote.as_ref().ok_or_else(|| Error::config(format!("{} has no quote endpoint", self.spec.name)))?;
        let v = self.call(&q.request, &self.sym_vars(symbol))?;
        let list = json::list_at(&v, q.request.at.as_deref());
        let api_sym = self.spec.symbols.to_api(symbol);
        // When a list comes back, prefer the entry for our symbol.
        let item = list
            .iter()
            .find(|x| q.map.get("symbol").and_then(|p| pick(x, p)).and_then(text).map(|s| s.eq_ignore_ascii_case(&api_sym)).unwrap_or(false))
            .or(list.first())
            .ok_or_else(|| Error::new(ErrorKind::Provider, format!("{symbol}: {} returned no quote", self.spec.name)))?;
        let f = |k: &str| q.map.get(k).and_then(|p| pick(item, p)).and_then(number);
        let quote = Quote {
            last: f("last"),
            bid: f("bid"),
            ask: f("ask"),
            open: f("open"),
            high: f("high"),
            low: f("low"),
            close: f("close"),
            volume: f("volume"),
            time: q.map.get("time").and_then(|p| pick(item, p)).and_then(|t| time::parse(t, None, self.tz)),
        };
        if quote.price().is_none() {
            return Err(Error::new(ErrorKind::Provider, format!("{symbol}: the {} quote has no valid price", self.spec.name)));
        }
        Ok(quote)
    }

    /// Native bars in `[start, end]` from one endpoint. A range longer than the API allows is asked
    /// for in pieces, the newest first; with `enough`, stops once that many bars are in.
    fn fetch_native(&self, ep: &HistoryEndpoint, size: &BarSize, symbol: &str, start: i64, end: i64, enough: Option<usize>) -> Result<History> {
        let by_bars = ep.window_bars.map(|n| size.secs().saturating_mul(n.into()));
        let by_days = ep.window_days.map(|d| i64::from(d) * 86_400);
        let window = by_bars.into_iter().chain(by_days).min();
        let mut h = History::default();
        let mut requests = 0;
        let Some(window) = window else {
            self.fetch_range(ep, size, symbol, (start, end), &mut requests, &mut h)?;
            return Ok(h);
        };
        if enough.is_none() && end.saturating_sub(start) / window >= MAX_REQUESTS as i64 {
            return Err(self.too_long());
        }
        let mut hi = end;
        while hi >= start {
            let lo = start.max(hi.saturating_sub(window - 1));
            let later = std::mem::take(&mut h.bars);
            self.fetch_range(ep, size, symbol, (lo, hi), &mut requests, &mut h)?;
            h.bars.extend(later);
            if enough.is_some_and(|n| h.bars.len() >= n) {
                break;
            }
            hi = lo - 1;
        }
        Ok(h)
    }

    fn too_long(&self) -> Error {
        Error::config(format!("{}: that range needs more than {MAX_REQUESTS} requests; use a shorter range or larger bars", self.spec.name))
    }

    /// Bars of one range the API accepts, page by page, put into `out` (whose `bars` are empty).
    fn fetch_range(&self, ep: &HistoryEndpoint, size: &BarSize, symbol: &str, (start, end): (i64, i64), requests: &mut usize, out: &mut History) -> Result<()> {
        let api_size = self.spec.api_size(size).ok_or_else(|| Error::config(format!("{size} is not in bar_sizes")))?;
        let fmt = ep.time_format.as_deref();
        let mut bars: BTreeMap<i64, Bar> = BTreeMap::new();
        let (mut lo, mut hi) = (start, end);
        loop {
            *requests += 1;
            if *requests > MAX_REQUESTS {
                return Err(self.too_long());
            }
            let mut vars = self.sym_vars(symbol);
            vars.insert("bar_size", api_size.to_owned());
            vars.insert("start", time::format(lo, fmt, self.tz));
            vars.insert("end", time::format(hi, fmt, self.tz));
            vars.insert("limit", ep.limit.map(|l| l.to_string()).unwrap_or_default());
            let v = self.call(&ep.request, &vars)?;
            if out.meta.is_empty() {
                for (k, p) in &ep.meta {
                    if let Some(t) = pick(&v, p).and_then(text) {
                        out.meta.insert(k.clone(), t);
                    }
                }
            }
            let rows = json::list_at(&v, ep.request.at.as_deref());
            let n = rows.len();
            let mut page: Vec<Bar> = rows.iter().filter_map(|r| self.bar(ep, r)).collect();
            page.sort_by_key(|b| b.time);
            let (first, last) = (page.first().map(|b| b.time), page.last().map(|b| b.time));
            let before = bars.len();
            for b in page {
                if b.time >= start && b.time <= end {
                    bars.insert(b.time, b);
                }
            }
            let more = match &ep.more {
                Some(cond) => matches(&v, cond),
                None => ep.limit.is_some_and(|l| n >= l as usize),
            };
            if !more || bars.len() == before {
                break;
            }
            match (ep.page, first, last) {
                (Page::Backward, Some(f), _) if f > start => hi = f - 1,
                (Page::Forward, _, Some(l)) if l < end => lo = l + 1,
                _ => break,
            }
        }
        out.bars = bars.into_values().collect();
        Ok(())
    }

    fn bar(&self, ep: &HistoryEndpoint, row: &Value) -> Option<Bar> {
        let m = &ep.map;
        let f = |p: &Option<String>| p.as_deref().and_then(|p| pick(row, p)).and_then(number);
        let close = pick(row, &m.close).and_then(number)?;
        let time = time::parse(pick(row, &m.time)?, m.time_format.as_deref(), self.tz)?;
        let scale = f(&m.adjusted_close).filter(|a| *a > 0.0 && close > 0.0).map_or(1.0, |a| a / close);
        let open = f(&m.open).unwrap_or(close);
        Some(Bar {
            time,
            open: open * scale,
            high: f(&m.high).unwrap_or(open.max(close)) * scale,
            low: f(&m.low).unwrap_or(open.min(close)) * scale,
            close: close * scale,
            volume: f(&m.volume).unwrap_or(0.0),
        })
    }

    /// Bars of `size` whose start is in `[start, end]`, oldest first. Sizes the API does not
    /// serve are built from the largest native size that divides them.
    pub fn history(&self, symbol: &str, size: &BarSize, start: i64, end: i64) -> Result<History> {
        self.history_upto(symbol, size, start, end, None)
    }

    /// `history`, or only its last `enough` bars where the API is asked in pieces.
    fn history_upto(&self, symbol: &str, size: &BarSize, start: i64, end: i64, enough: Option<usize>) -> Result<History> {
        let native = self.spec.plan(size).ok_or_else(|| {
            let have = self.spec.native_sizes().iter().map(|b| b.to_string()).collect::<Vec<_>>().join(", ");
            Error::config(format!("{} cannot provide {size} bars (it serves: {})", self.spec.name, if have.is_empty() { "none".into() } else { have }))
        })?;
        let ep = self.spec.history_for(&native).expect("planned");
        if native == *size {
            return self.fetch_native(ep, size, symbol, start, end, enough);
        }
        let from = size.floor(start);
        // One more than asked for: the oldest may be missing its first part.
        let parts = (size.secs() / native.secs().max(1)) as usize + 1;
        let h = self.fetch_native(ep, &native, symbol, from, end, enough.map(|n| (n + 1) * parts))?;
        let bars = crate::resample::merge(&h.bars, size).into_iter().filter(|b| b.time >= start && b.time <= end).collect();
        Ok(History { bars, meta: h.meta })
    }

    /// The most recent `n` bars of `size` (the last one may still be forming).
    pub fn latest(&self, symbol: &str, size: &BarSize, n: usize, now: i64) -> Result<History> {
        let span = size.secs() * (n.max(1) as i64 + 1);
        // Leave room for nights and weekends on intraday sizes.
        let pad = if size.secs() < 86_400 { 4 * 86_400 } else { 0 };
        let mut h = self.history_upto(symbol, size, size.floor(now - span - pad), now, Some(n))?;
        let keep = h.bars.len().saturating_sub(n);
        h.bars.drain(..keep);
        Ok(h)
    }

    /// The first time the API has history for, if the mapping says how to ask.
    pub fn earliest(&self, symbol: &str, size: &BarSize) -> Result<Option<i64>> {
        let Some(e) = &self.spec.earliest else { return Ok(None) };
        let native = self.spec.plan(size).unwrap_or(*size);
        let mut vars = self.sym_vars(symbol);
        vars.insert("bar_size", self.spec.api_size(&native).unwrap_or_default().to_owned());
        let v = self.call(&e.request, &vars)?;
        let item = json::list_at(&v, e.request.at.as_deref()).into_iter().next().unwrap_or(v);
        Ok(pick(&item, &e.time).and_then(|t| time::parse(t, None, self.tz)))
    }

    /// The market's calendar around `now` (see [`crate::hours`]). `days_back` replaces the
    /// mapping's own.
    pub fn trading_hours(&self, now: i64, days_back: Option<u32>) -> Result<Filled> {
        let h = self.spec.trading_hours.as_ref().ok_or_else(|| Error::config(format!("{} does not say when its market is open", self.spec.name)))?;
        let mut kind = ErrorKind::Provider;
        let mut ask = |vars: &BTreeMap<&str, String>| {
            self.call(&h.request, vars).map_err(|e| {
                kind = e.kind;
                Failed { refused: e.kind == ErrorKind::Provider, message: e.message }
            })
        };
        h.read(now, days_back, &mut ask).map_err(|e| {
            let named = e.starts_with(&self.spec.name);
            Error::new(kind, self.redact(if named { e } else { format!("{}: {e}", self.spec.name) }))
        })
    }

    /// Which markets are open now, if the mapping says how to ask.
    pub fn markets(&self, now: i64) -> Result<Vec<MarketInfo>> {
        let Some(m) = &self.spec.markets else { return Ok(vec![]) };
        let v = self.call(&m.request, &BTreeMap::new())?;
        let mut out = vec![];
        for row in json::list_at(&v, m.request.at.as_deref()) {
            let get = |k: &str| m.map.get(k).and_then(|p| pick(&row, p));
            let Some(name) = get("name").and_then(text) else { continue };
            let open = get("open").and_then(json::boolean).unwrap_or(false);
            let at = |abs: &str, rel: &str| get(abs).and_then(|t| time::parse(t, None, self.tz)).or_else(|| get(rel).and_then(time::duration).map(|d| now + d));
            out.push(MarketInfo {
                name,
                code: get("code").and_then(text),
                country: get("country").and_then(text),
                open,
                opens_at: if open { None } else { at("opens_at", "opens_in") },
                closes_at: if open { at("closes_at", "closes_in") } else { None },
            });
        }
        Ok(out)
    }
}
