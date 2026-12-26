//! The one brokerage adapter: drives any HTTP brokerage, or a brokerage's MCP
//! server, from a [`Mapping`].
//!
//! Everything API-specific (hosts, paths, body shapes, field names, status and
//! side words, quantity and id rules) comes from the mapping. What is common to
//! every brokerage is done here, the same way for all of them:
//!
//! * **Open or close is worked out for you** when the mapping has `sides`: the
//!   adapter reads the position and picks `buy_to_open`, `sell_to_close`... An
//!   order that would cross a position through zero is refused, and so is any
//!   kind of order the mapping has no word for (for example a short sale).
//! * **No duplicate orders.** Our client id goes with every order. With
//!   `lookup_first`, the adapter looks it up before placing; after an outage it
//!   looks again before reporting the outcome as unknown. A placement is never retried.
//! * **Credentials stay put.** They are read from the sources the user named in
//!   the connection, only sent to the environment's declared hosts, and redacted
//!   from every message (also in their URL-encoded form).
//! * **An MCP server is checked before it is used.** Its list of tools is compared with
//!   what the mapping calls; an order is not sent while anything in it does not fit.
//! * **Contracts are what the brokerage says they are.** An option's size and
//!   expiry come from its quote when the mapping maps them.

use crate::mapping::*;
use crate::mcp::{Fault, Session, ToolReply};
use crate::options::{is_option, underlying, Leg, MultiLegRequest, NetPrice, OptionSymbol, Right, CONTRACT_SIZE};
use crate::*;
use ezt_data::hours::Failed;
use reqwest::blocking::Client;
use reqwest::Method;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A stop for a brokerage that never ends its list.
const MAX_PAGES: u32 = 100;

// ---- reply navigation --------------------------------------------------

fn walk<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    let path = path.trim();
    if path.is_empty() || path == "$" {
        return Some(cur);
    }
    for seg in path.trim_start_matches("$.").split('.') {
        let (name, mut idxs) = match seg.find('[') {
            Some(i) => (&seg[..i], &seg[i..]),
            None => (seg, ""),
        };
        if !name.is_empty() {
            cur = cur.get(name)?;
        }
        while let Some(rest) = idxs.strip_prefix('[') {
            let end = rest.find(']')?;
            let i: usize = rest[..end].parse().ok()?;
            cur = cur.get(i)?;
            idxs = &rest[end + 1..];
        }
    }
    Some(cur)
}

/// `a.b|c.d`: the first alternative that is present, not null and not an empty string.
fn pick<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('|').filter_map(|alt| walk(v, alt)).find(|x| !x.is_null() && x.as_str() != Some(""))
}

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|x: &f64| x.is_finite())
}

fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn field_num(v: &Value, map: &BTreeMap<String, String>, key: &str) -> Option<f64> {
    map.get(key).and_then(|p| pick(v, p)).and_then(number)
}

fn field_text(v: &Value, map: &BTreeMap<String, String>, key: &str) -> Option<String> {
    map.get(key).and_then(|p| pick(v, p)).and_then(text)
}

/// The items at `path`: an array, a lone value (one item), or nothing for
/// `null`, missing, `"null"` or `""` (some APIs do all of these).
fn list_at(v: &Value, path: Option<&str>) -> Vec<Value> {
    let target = match path {
        Some(p) => pick(v, p),
        None => Some(v),
    };
    match target {
        Some(Value::Array(a)) => a.clone(),
        Some(Value::String(s)) if s == "null" => Vec::new(),
        Some(x @ (Value::Object(_) | Value::String(_) | Value::Number(_))) => vec![x.clone()],
        _ => Vec::new(),
    }
}

type Vars = BTreeMap<String, String>;

fn vars<const N: usize>(pairs: [(&str, String); N]) -> Vars {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

/// Fill `{name}` placeholders. `{name?}` is empty when the value is missing.
fn render(template: &str, vars: &Vars) -> std::result::Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find('}') else {
            return Err(format!("unclosed `{{` in `{template}`"));
        };
        let raw = &after[..j];
        let optional = raw.ends_with('?');
        let name = raw.trim_end_matches('?').trim_end_matches(":number");
        match vars.get(name) {
            Some(v) => out.push_str(v),
            None if optional => {}
            None => return Err(format!("`{{{name}}}` is not available here (in `{template}`)")),
        }
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Render a body template. `None` means "leave this out" (an empty `{name?}`).
fn render_value(v: &Value, vars: &Vars) -> std::result::Result<Option<Value>, String> {
    Ok(Some(match v {
        Value::String(s) => {
            let single = s.starts_with('{') && s.ends_with('}') && s.matches('{').count() == 1;
            if single && s.ends_with("?}") {
                let r = render(s, vars)?;
                if r.is_empty() {
                    return Ok(None);
                }
                Value::String(r)
            } else if single && s.ends_with(":number}") {
                let r = render(s, vars)?;
                let n: f64 = r.parse().map_err(|_| format!("`{r}` is not a number"))?;
                json!(n)
            } else {
                Value::String(render(s, vars)?)
            }
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| render_value(x, vars)).collect::<std::result::Result<Vec<_>, _>>()?.into_iter().flatten().collect()),
        Value::Object(o) => {
            let mut out = Map::new();
            for (k, x) in o {
                if let Some(x) = render_value(x, vars)? {
                    out.insert(render(k, vars)?, x);
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }))
}

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn num_text(x: f64) -> String {
    format!("{x}")
}

fn short(v: &Value) -> String {
    v.to_string().chars().take(200).collect()
}

/// An underlying's symbol, checked before it goes into a URL.
fn check_root(underlying: &str) -> Result<()> {
    if underlying.is_empty() || underlying.len() > 12 || !underlying.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '/') {
        return Err(BrokerError::rejected(format!("`{underlying}` is not a symbol")));
    }
    Ok(())
}

/// Which way an order moves a position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intent {
    OpenLong,
    CloseLong,
    OpenShort,
    CloseShort,
}

impl Intent {
    fn of(symbol: &str, side: Side, qty: f64, held: f64) -> Result<Intent> {
        let eps = 1e-9;
        match side {
            Side::Buy if held >= -eps => Ok(Intent::OpenLong),
            Side::Buy if -held >= qty - eps => Ok(Intent::CloseShort),
            Side::Sell if held >= qty - eps => Ok(Intent::CloseLong),
            Side::Sell if held <= eps => Ok(Intent::OpenShort),
            _ => Err(BrokerError::rejected(format!(
                "{} {qty} `{symbol}` would cross from {held} through zero; close the position first, then open the new one",
                side.as_str()
            ))),
        }
    }
    fn word(self, w: &SideWords) -> Option<&String> {
        match self {
            Intent::OpenLong => w.open_long.as_ref(),
            Intent::CloseLong => w.close_long.as_ref(),
            Intent::OpenShort => w.open_short.as_ref(),
            Intent::CloseShort => w.close_short.as_ref(),
        }
    }
    fn describe(self) -> &'static str {
        match self {
            Intent::OpenLong => "open a long position",
            Intent::CloseLong => "close a long position",
            Intent::OpenShort => "open a short position (a short sale)",
            Intent::CloseShort => "close a short position",
        }
    }
}

// ---- sharing reads ------------------------------------------------------

/// How long a quote is shared.
const QUOTE_AGE: Duration = Duration::from_secs(5);
/// The oldest quote used when the request limit leaves no room for a new one.
const STALE_QUOTE: Duration = Duration::from_secs(60);
/// A shade over a minute, for requests that take longer to arrive than to leave.
const WINDOW: Duration = Duration::from_secs(61);

#[derive(Clone, Copy)]
enum Class {
    Orders = 0,
    Reads = 1,
    Quotes = 2,
}

/// What [`Broker::share_reads`] keeps.
struct Shared {
    every: Duration,
    limits: Option<PerMinute>,
    /// When each request of the last minute was made, per [`Class`].
    sent: [VecDeque<Instant>; 3],
    /// The order list and the positions, read together: orders first, so an order
    /// filling in between is counted twice rather than not at all.
    account: Option<(Instant, Vec<Order>, Vec<Position>)>,
    /// The latest account read, if it failed: not tried again for `every`.
    failed: Option<(Instant, BrokerError)>,
    /// Something filled that the positions read may not include.
    behind: bool,
    /// When an extra read was last asked for without that.
    forced: Option<Instant>,
    quotes: BTreeMap<String, (Instant, Quote)>,
}

impl Shared {
    /// Room for `n` more requests.
    fn room(&mut self, class: Class, n: u32) -> std::result::Result<(), u32> {
        let Some(l) = self.limits else { return Ok(()) };
        let max = [l.orders, l.reads, l.quotes][class as usize];
        let sent = &mut self.sent[class as usize];
        while sent.front().is_some_and(|t| t.elapsed() >= WINDOW) {
            sent.pop_front();
        }
        if sent.len() + n as usize > max as usize {
            return Err(max);
        }
        Ok(())
    }

    /// Counts one more request, unless that would pass the limit less `spare`.
    fn take(&mut self, class: Class, spare: bool) -> std::result::Result<(), u32> {
        let Some(l) = self.limits else { return Ok(()) };
        let max = [l.orders, l.reads, l.quotes][class as usize];
        let sent = &mut self.sent[class as usize];
        while sent.front().is_some_and(|t| t.elapsed() >= WINDOW) {
            sent.pop_front();
        }
        let room = if spare { max - max / 10 } else { max };
        if sent.len() >= room as usize {
            return Err(max);
        }
        sent.push_back(Instant::now());
        Ok(())
    }
}

// ---- the broker ---------------------------------------------------------

/// A connection to one brokerage account, driven by its mapping.
pub struct RestBroker {
    name: String,
    environment: Environment,
    m: Mapping,
    client: Option<Client>,
    /// Credential values and their URL-encoded forms, redacted from every message.
    secrets: Vec<String>,
    /// `cred.NAME` -> value.
    creds: Vars,
    /// Header values, credentials filled in.
    headers: BTreeMap<String, String>,
    base: String,
    urls: BTreeMap<String, String>,
    /// Contract sizes the brokerage reported, by symbol.
    sizes: BTreeMap<String, f64>,
    notes: Vec<String>,
    shared: Option<Shared>,
    /// The request being made is for market data.
    market_data: bool,
    /// The order being placed is a buy, which leaves room in the limit for selling.
    buying: bool,
    /// The HTTP status of the last reply (0 if there was none).
    last_status: u16,
    /// For an MCP mapping: the open session, and what does not fit about its tools.
    mcp: Option<(Session, Vec<(&'static str, String)>)>,
    tokens: Option<Arc<dyn TokenSource>>,
}

impl RestBroker {
    /// Build a connection; `resolve` reads each credential from the source the user
    /// named for it (an environment variable or a saved secret). Nothing is sent yet.
    pub fn connect(spec: &ConnectionSpec, resolve: &dyn Fn(&CredentialRef) -> Option<String>) -> Result<RestBroker> {
        Self::connect_with(spec, resolve, None)
    }

    /// [`Self::connect`], with what keeps the browser sign-in of a mapping that has one.
    pub fn connect_with(spec: &ConnectionSpec, resolve: &dyn Fn(&CredentialRef) -> Option<String>, tokens: Option<Arc<dyn TokenSource>>) -> Result<RestBroker> {
        let m = spec.mapping.clone();
        if m.sign_in.is_some() && tokens.is_none() {
            return Err(BrokerError::new(ErrorKind::Auth, format!("{} opens with a sign-in in the browser, which only Studio can keep; use this connection from Studio", spec.name())));
        }
        let mut creds = Vars::new();
        let mut secrets = Vec::new();
        for (slot, r) in &spec.credentials {
            let def = m.credentials.get(slot);
            let label = def.map_or(slot.as_str(), |s| s.label.as_str());
            let Some(val) = resolve(r).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()) else {
                return Err(BrokerError::new(ErrorKind::Auth, format!("{} is not set ({label} for connection {})", r.describe(), spec.name())));
            };
            if let Some(d) = def {
                if !d.charset.check(&val) {
                    return Err(BrokerError::new(ErrorKind::Auth, format!("the value of {} does not look like a {label} for {}", r.describe(), m.api)));
                }
            }
            if def.map_or(true, |d| d.secret) && val.len() >= 4 {
                secrets.push(encode(&val));
                secrets.push(val.clone());
            }
            creds.insert(format!("cred.{slot}"), val);
        }
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        secrets.dedup();
        let headers = m
            .headers
            .iter()
            .map(|(k, v)| Ok((k.clone(), render(v, &creds).map_err(BrokerError::rejected)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let (base, urls) = spec.urls();
        Ok(RestBroker {
            name: spec.name().to_owned(),
            environment: spec.environment(),
            m,
            client: None,
            secrets,
            creds,
            headers,
            base,
            urls,
            sizes: BTreeMap::new(),
            notes: Vec::new(),
            shared: None,
            market_data: false,
            buying: false,
            last_status: 0,
            mcp: None,
            tokens: tokens.filter(|_| spec.mapping.sign_in.is_some()),
        })
    }

    pub fn mapping(&self) -> &Mapping {
        &self.m
    }

    fn redact(&self, mut s: String) -> String {
        for sec in &self.secrets {
            s = s.replace(sec.as_str(), "***");
        }
        s
    }

    fn client(&mut self) -> Result<Client> {
        if self.client.is_none() {
            let t = Duration::from_secs(self.m.timeout_secs.unwrap_or(15).clamp(1, 120));
            let c = Client::builder()
                .timeout(t)
                .connect_timeout(Duration::from_secs(5))
                // A redirect could carry the credentials to another host.
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("ezt-broker/0.2")
                .build()
                .map_err(|e| BrokerError::unavailable(format!("http client: {e}")))?;
            self.client = Some(c);
        }
        Ok(self.client.clone().expect("built above"))
    }

    fn with_creds(&self, mut v: Vars) -> Vars {
        for (k, x) in &self.creds {
            v.insert(k.clone(), x.clone());
        }
        v
    }

    /// The full URL: only ever under the environment's base URL or one of its named URLs.
    fn url(&self, path: &str, v: &Vars, query: &BTreeMap<String, String>) -> Result<String> {
        let enc: Vars = self.with_creds(v.clone()).into_iter().map(|(k, x)| (k, encode(&x))).collect();
        let (root, rest) = match path.strip_prefix("{url.") {
            Some(r) => {
                let (name, rest) = r.split_once('}').ok_or_else(|| BrokerError::rejected("bad `{url.NAME}` path"))?;
                (self.urls.get(name).cloned().ok_or_else(|| BrokerError::rejected(format!("no url `{name}`")))?, rest)
            }
            None => (self.base.clone(), path),
        };
        if !rest.starts_with('/') {
            return Err(BrokerError::rejected("a mapping path must start with `/`"));
        }
        let mut url = format!("{}{}", root.trim_end_matches('/'), render(rest, &enc).map_err(BrokerError::rejected)?);
        let mut first = !url.contains('?');
        for (k, x) in query {
            let x = render(x, &enc).map_err(BrokerError::rejected)?;
            url.push(if first { '?' } else { '&' });
            first = false;
            url.push_str(&format!("{}={}", encode(k), x));
        }
        Ok(url)
    }

    fn error_text(&self, parsed: &Value, raw: &str) -> String {
        for p in &self.m.error_paths {
            match pick(parsed, p) {
                Some(Value::Array(a)) => {
                    let t: Vec<String> = a.iter().filter_map(text).collect();
                    if !t.is_empty() {
                        return t.join("; ").chars().take(300).collect();
                    }
                }
                Some(x) => {
                    if let Some(t) = text(x) {
                        return t.chars().take(300).collect();
                    }
                }
                None => {}
            }
        }
        if let Value::String(s) = parsed {
            return s.chars().take(200).collect();
        }
        raw.chars().take(200).collect()
    }

    /// One HTTP exchange. A read is tried twice on a transport failure or 5xx; a write never is.
    fn send(&mut self, method: &str, url: &str, body: Option<(BodyFormat, Value)>) -> Result<Value> {
        let m = Method::from_bytes(method.to_uppercase().as_bytes()).map_err(|_| BrokerError::rejected("bad method"))?;
        let attempts = if m == Method::GET { 2 } else { 1 };
        let mut last = BrokerError::unavailable("no attempt made");
        let class = match () {
            _ if m != Method::GET => Class::Orders,
            _ if self.market_data => Class::Quotes,
            _ => Class::Reads,
        };
        for _ in 0..attempts {
            self.last_status = 0;
            let buying = self.buying;
            if let Some(max) = self.shared.as_mut().and_then(|s| s.take(class, buying).err()) {
                let why = format!("{}'s limit of {max} requests a minute is used up", self.m.api);
                // Nothing was sent: for an order that is certain, so it is not "unknown".
                return Err(if m == Method::GET { BrokerError::unavailable(why) } else { BrokerError::blocked(why) });
            }
            let client = self.client()?;
            let mut rq = client.request(m.clone(), url);
            for (k, v) in &self.headers {
                rq = rq.header(k, v);
            }
            if let Some((fmt, b)) = &body {
                match fmt {
                    BodyFormat::Json => rq = rq.json(b),
                    BodyFormat::Form => {
                        let pairs: Vec<(String, String)> = b.as_object().map(|o| o.iter().filter_map(|(k, v)| text(v).map(|t| (k.clone(), t))).collect()).unwrap_or_default();
                        rq = rq.form(&pairs);
                    }
                }
            }
            let resp = match rq.send() {
                Ok(r) => r,
                Err(e) => {
                    last = BrokerError::unavailable(self.redact(format!("cannot reach {}: {}", self.name, e.without_url())));
                    continue;
                }
            };
            let status = resp.status();
            self.last_status = status.as_u16();
            let raw = resp.text().unwrap_or_default();
            let parsed: Value = if raw.trim().is_empty() { Value::Null } else { serde_json::from_str(&raw).unwrap_or(Value::String(raw.clone())) };
            if status.is_success() {
                return Ok(parsed);
            }
            let detail = self.redact(self.error_text(&parsed, &raw));
            if self.m.throttle_text.as_ref().is_some_and(|t| raw.contains(t.as_str())) {
                return Err(if m == Method::GET { BrokerError::unavailable(detail) } else { BrokerError::rejected(detail) });
            }
            let err = if self.m.auth_status.contains(&status.as_u16()) {
                let hint = if self.m.auth_hint.is_empty() { String::new() } else { format!(" ({})", self.m.auth_hint) };
                BrokerError::new(ErrorKind::Auth, format!("{status}: {detail}{hint}"))
            } else {
                match status.as_u16() {
                    429 | 500..=599 => BrokerError::unavailable(format!("{status}: {detail}")),
                    _ => BrokerError::rejected(detail),
                }
            };
            if err.kind == ErrorKind::Unavailable {
                last = err;
                continue;
            }
            return Err(err);
        }
        Err(last)
    }

    /// The token to send, kept out of every message. `stale`: one the server just refused.
    fn token(&mut self, stale: Option<&str>) -> Result<Option<String>> {
        let Some(src) = self.tokens.clone() else { return Ok(None) };
        let t = src.token(stale)?;
        if t.len() >= 4 && !self.secrets.contains(&t) {
            // Longest first, so no secret is cut up by a shorter one inside it.
            self.secrets.push(encode(&t));
            self.secrets.push(t.clone());
            self.secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
            self.secrets.dedup();
        }
        Ok(Some(t))
    }

    /// Opens the session if there is none. Sends nothing but questions about the server itself.
    fn open_session(&mut self, token: &mut Option<String>) -> Result<()> {
        if self.mcp.is_some() {
            return Ok(());
        }
        let client = self.client()?;
        let timeout = Duration::from_secs(self.m.timeout_secs.unwrap_or(15).clamp(1, 120));
        let mut open = Session::open(client.clone(), &self.base, timeout, self.headers.clone(), token.as_deref());
        if matches!(open, Err(Fault::SignIn(_))) && token.is_some() {
            *token = self.token(token.clone().as_deref())?;
            open = Session::open(client, &self.base, timeout, self.headers.clone(), token.as_deref());
        }
        let s = open.map_err(|f| self.fault(f))?;
        let problems = self.m.tools().into_iter().filter_map(|(what, tool, args)| Some((what, s.problem(tool, &args)?))).collect();
        self.mcp = Some((s, problems));
        Ok(())
    }

    /// What a failure of the MCP server means here.
    fn fault(&self, f: Fault) -> BrokerError {
        let text = self.redact(f.to_string());
        let auth = |text: String| {
            let hint = if self.m.auth_hint.is_empty() { String::new() } else { format!(" ({})", self.m.auth_hint) };
            BrokerError::new(ErrorKind::Auth, format!("{text}{hint}"))
        };
        match f {
            Fault::SignIn(_) => auth(format!("{} did not accept the sign-in", self.m.api)),
            Fault::SessionEnded => BrokerError::unavailable(text),
            Fault::Status(s, _) if self.m.auth_status.contains(&s) => auth(text),
            Fault::Status(429 | 500..=599, _) | Fault::Lost(_) => BrokerError::unavailable(format!("{}: {text}", self.name)),
            Fault::Status(..) => BrokerError::rejected(text),
            // Refused as asked: no such tool or method, or bad arguments.
            Fault::Rpc(-32602..=-32600 | -32700, _) => BrokerError::rejected(text),
            Fault::Rpc(..) => BrokerError::unavailable(text),
        }
    }

    /// One tool call of an MCP server; `method` says whether it may be repeated, as for [`Self::send`].
    /// A request the server certainly did not take (it refused the token, or had ended
    /// the session) is sent again once; an order whose fate is unknown never is.
    fn tool(&mut self, what: &str, method: &str, tool: &str, args: Value) -> Result<Value> {
        let read = method.eq_ignore_ascii_case("GET");
        let class = match () {
            _ if !read => Class::Orders,
            _ if self.market_data => Class::Quotes,
            _ => Class::Reads,
        };
        let mut last = BrokerError::unavailable("no attempt made");
        for _ in 0..if read { 2 } else { 1 } {
            let buying = self.buying;
            if let Some(max) = self.shared.as_mut().and_then(|s| s.take(class, buying).err()) {
                let why = format!("{}'s limit of {max} requests a minute is used up", self.m.api);
                return Err(if read { BrokerError::unavailable(why) } else { BrokerError::blocked(why) });
            }
            match self.tool_once(what, read, tool, &args) {
                Err(e) if e.kind == ErrorKind::Unavailable => last = e,
                done => return done,
            }
        }
        Err(last)
    }

    fn tool_once(&mut self, what: &str, read: bool, tool: &str, args: &Value) -> Result<Value> {
        // Until the call itself is sent, a failure is certain: no order went out.
        let before = |e: BrokerError| if !read && e.kind == ErrorKind::Unavailable { BrokerError::blocked(format!("nothing was sent: {}", e.message)) } else { e };
        let mut token = self.token(None).map_err(before)?;
        let (mut signed_in_again, mut opened_again) = (false, false);
        loop {
            self.open_session(&mut token).map_err(before)?;
            let (session, problems) = self.mcp.as_mut().expect("opened above");
            let placing = what.starts_with("place_");
            if let Some((op, why)) = problems.iter().find(|(op, _)| placing || op.split('.').next() == Some(what)) {
                let why = format!("{}'s tools do not match its setup file: {why} (for `{op}`)", self.m.api);
                return Err(if read { BrokerError::unsupported(why) } else { BrokerError::blocked(format!("{why}; nothing was sent")) });
            }
            let ToolReply { value, failed } = match session.call(tool, args.clone(), token.as_deref()) {
                Ok(r) => r,
                Err(Fault::SignIn(_)) if token.is_some() && !signed_in_again => {
                    signed_in_again = true;
                    token = self.token(token.clone().as_deref()).map_err(before)?;
                    continue;
                }
                Err(Fault::SessionEnded) if !opened_again => {
                    opened_again = true;
                    self.mcp = None;
                    continue;
                }
                Err(f) => {
                    if matches!(f, Fault::Lost(_) | Fault::SessionEnded) {
                        self.mcp = None;
                    }
                    return Err(self.fault(f));
                }
            };
            if !failed {
                return Ok(value);
            }
            let raw = value.to_string();
            let detail = self.redact(self.error_text(&value, &raw));
            if self.m.throttle_text.as_ref().is_some_and(|t| raw.contains(t.as_str())) {
                return Err(if read { BrokerError::unavailable(detail) } else { BrokerError::rejected(detail) });
            }
            let low = raw.to_lowercase();
            let outage = self.m.outage_text.iter().any(|t| low.contains(&t.to_lowercase()));
            return Err(if outage { BrokerError::unavailable(detail) } else { BrokerError::rejected(detail) });
        }
    }

    fn call(&mut self, what: &str, e: &Endpoint, v: &Vars) -> Result<Value> {
        if let Some(tool) = &e.tool {
            let args = match &e.body {
                Some(b) => render_value(b, &self.with_creds(v.clone())).map_err(BrokerError::rejected)?.unwrap_or(Value::Null),
                None => json!({}),
            };
            return self.tool(what, &e.method, tool, args);
        }
        let url = self.url(&e.path, v, &e.query)?;
        let body = match &e.body {
            Some(b) => Some((BodyFormat::Json, render_value(b, &self.with_creds(v.clone())).map_err(BrokerError::rejected)?.unwrap_or(Value::Null))),
            None => None,
        };
        self.send(&e.method, &url, body)
    }

    /// Every item of a list, over all its pages, stopping early at one that is
    /// `wanted`. A list that cannot be read to its end is an error, never a short
    /// list: "not there" must not be said of an order on an unread page.
    fn list(&mut self, what: &str, e: &Endpoint, v: &Vars, wanted: impl Fn(&Value) -> bool) -> Result<Vec<Value>> {
        if let Some(c) = e.cursor.clone() {
            return self.list_from(what, e, &c, v, wanted);
        }
        let Some(p) = e.paging.clone() else {
            let reply = self.call(what, e, v)?;
            return self.items(e, &reply);
        };
        let id = self.m.order_map.id.clone();
        let (mut all, mut seen) = (Vec::new(), BTreeSet::new());
        for page in 1..=MAX_PAGES {
            let mut one = e.clone();
            one.query.insert(p.page.clone(), page.to_string());
            one.query.insert(p.size.clone(), p.per_page.to_string());
            let reply = self.call(what, &one, v)?;
            let items = list_at(&reply, e.at.as_deref());
            let full = items.len() >= p.per_page as usize;
            let mut new = false;
            for item in items {
                // Orders arriving between two requests move others onto the next page.
                if seen.insert(pick(&item, &id).and_then(text).unwrap_or_else(|| item.to_string())) {
                    new = true;
                    let stop = wanted(&item);
                    all.push(item);
                    if stop {
                        return Ok(all);
                    }
                }
            }
            if !full {
                return Ok(all);
            }
            if !new {
                break;
            }
        }
        Err(BrokerError::unavailable(format!("{} did not give the end of its order list ({} orders read)", self.name, all.len())))
    }

    /// The items of a reply that is a list. A tool can answer with any text, so there an
    /// answer without the list is an error rather than an empty list.
    fn items(&self, e: &Endpoint, reply: &Value) -> Result<Vec<Value>> {
        let there = match &e.at {
            Some(p) => p.split('|').any(|p| walk(reply, p).is_some()),
            None => !reply.is_string(),
        };
        if e.tool.is_some() && !there {
            return Err(BrokerError::unavailable(format!("the reply of `{}` is not understood: {}", e.tool.as_deref().unwrap_or(""), self.redact(short(reply)))));
        }
        Ok(list_at(reply, e.at.as_deref()))
    }

    /// [`Self::list`] for an API whose replies say where the list goes on.
    fn list_from(&mut self, what: &str, e: &Endpoint, c: &Cursor, v: &Vars, wanted: impl Fn(&Value) -> bool) -> Result<Vec<Value>> {
        let mut all = Vec::new();
        let mut asked = BTreeSet::new();
        let mut one = e.clone();
        for _ in 0..MAX_PAGES {
            let reply = self.call(what, &one, v)?;
            for item in self.items(e, &reply)? {
                let stop = wanted(&item);
                all.push(item);
                if stop {
                    return Ok(all);
                }
            }
            let Some(next) = pick(&reply, &c.next).and_then(text) else { return Ok(all) };
            // A cursor can hold anything; written into a template, its braces must not count.
            if next.contains(['{', '}']) || !asked.insert(next.clone()) {
                break;
            }
            if e.tool.is_some() {
                one.body.get_or_insert_with(|| json!({}))[&c.send] = json!(next);
            } else {
                one.query.insert(c.send.clone(), next);
            }
        }
        Err(BrokerError::unavailable(format!("{} did not give the end of its list ({} items read)", self.name, all.len())))
    }

    /// The useful part of a reply (`at`), or an error that says the reply was not understood.
    fn at<'a>(&self, e: &Endpoint, reply: &'a Value, what: &str) -> Result<&'a Value> {
        match &e.at {
            Some(p) => pick(reply, p).ok_or_else(|| BrokerError::unavailable(format!("the {what} reply is not understood: {}", self.redact(short(reply))))),
            None => Ok(reply),
        }
    }

    fn call_market(&mut self, what: &str, e: &Endpoint, v: &Vars) -> Result<Value> {
        self.market_data = true;
        let out = self.call(what, e, v);
        self.market_data = false;
        out
    }

    fn state_of(&self, raw: &str) -> (OrderState, String) {
        match self.m.states.get(&raw.to_lowercase()) {
            Some(s) => (*s, String::new()),
            None => (OrderState::Open, format!("unrecognised status `{raw}`")),
        }
    }

    fn side_of(&self, raw: &str) -> Side {
        let x = raw.to_lowercase();
        if x.contains("sell") || self.m.vocab.sell.as_ref().is_some_and(|s| s.to_lowercase() == x) {
            Side::Sell
        } else {
            Side::Buy
        }
    }

    fn parse_order(&self, v: &Value, fallback: Option<&OrderRequest>) -> Result<Order> {
        let m = &self.m.order_map;
        let s = |p: &Option<String>| p.as_ref().and_then(|p| pick(v, p)).and_then(text);
        let n = |p: &Option<String>| p.as_ref().and_then(|p| pick(v, p)).and_then(number);
        let id = pick(v, &m.id).and_then(text).ok_or_else(|| BrokerError::unavailable(format!("the brokerage reply has no order id: {}", self.redact(short(v)))))?;
        let raw_state = pick(v, &m.state).and_then(text).unwrap_or_default();
        let (state, mut message) = self.state_of(&raw_state);
        if let Some(extra) = s(&m.message) {
            message = extra;
        }
        let raw_type = s(&m.kind).map(|t| t.to_lowercase());
        let kind = match raw_type.as_ref().and_then(|t| m.kinds.get(t)).map(String::as_str) {
            Some("market") => Kind::Market,
            Some("limit") => Kind::Limit { limit: n(&m.limit_price).unwrap_or(0.0) },
            Some("stop") => Kind::Stop { stop: n(&m.stop_price).unwrap_or(0.0) },
            _ => fallback.map_or(Kind::Market, |f| f.kind),
        };
        let side = match raw_type.as_ref().and_then(|t| m.net_side.get(t)) {
            Some(side) => *side,
            None => match s(&m.side) {
                Some(x) => self.side_of(&x),
                None => fallback.map_or(Side::Buy, |f| f.side),
            },
        };
        let gtc = self.m.vocab.gtc.clone().unwrap_or_else(|| "gtc".into()).to_lowercase();
        let tif = match s(&m.tif).map(|x| x.to_lowercase()) {
            Some(x) if x == gtc => Tif::Gtc,
            Some(_) => Tif::Day,
            None => fallback.map_or(Tif::Day, |f| f.tif),
        };
        let legs = match (&m.legs, &m.leg) {
            (Some(at), Some(lm)) => list_at(v, Some(at))
                .iter()
                .map(|l| Leg {
                    price: lm.price.as_ref().and_then(|p| pick(l, p)).and_then(number).unwrap_or(0.0),
                    ..Leg::new(
                        pick(l, &lm.symbol).and_then(text).unwrap_or_default(),
                        self.side_of(&pick(l, &lm.side).and_then(text).unwrap_or_default()),
                        pick(l, &lm.qty).and_then(number).unwrap_or(0.0),
                    )
                })
                .collect(),
            _ => Vec::new(),
        };
        Ok(Order {
            id,
            client_id: s(&m.client_id).or_else(|| fallback.map(|f| f.client_id.clone())).unwrap_or_default(),
            symbol: s(&m.symbol).or_else(|| fallback.map(|f| f.symbol.clone())).unwrap_or_default(),
            side,
            qty: n(&m.qty).or_else(|| fallback.map(|f| f.qty)).unwrap_or(0.0),
            kind,
            tif,
            state,
            filled_qty: n(&m.filled_qty).unwrap_or(0.0),
            avg_price: n(&m.avg_price).unwrap_or(0.0),
            fees: n(&m.fees).unwrap_or(0.0),
            slippage: 0.0,
            message,
            legs,
        })
    }

    fn check_id(&self, id: &str) -> Result<()> {
        if id.is_empty() || !self.m.order_id.charset.check(id) {
            return Err(BrokerError::rejected(format!("`{id}` is not a {} order id", self.m.api)));
        }
        Ok(())
    }

    fn price(&self, x: f64) -> String {
        match self.m.price_decimals {
            Some(d) => {
                let f = 10f64.powi(d as i32);
                num_text((x * f).round() / f)
            }
            None => num_text(x),
        }
    }

    fn tif_word(&self, tif: Tif) -> String {
        match tif {
            Tif::Day => self.m.vocab.day.clone().unwrap_or_else(|| "day".into()),
            Tif::Gtc => self.m.vocab.gtc.clone().unwrap_or_else(|| "gtc".into()),
        }
    }

    /// The API's word for this order, reading the position when the mapping tells opening from closing.
    fn side_word(&self, symbol: &str, side: Side, qty: f64, positions: &[Position]) -> Result<String> {
        let option = is_option(symbol);
        let Some(sides) = &self.m.sides else {
            if option {
                return Err(BrokerError::unsupported(format!("{} ({}) does not trade options", self.name, self.m.api)));
            }
            return Ok(match side {
                Side::Buy => self.m.vocab.buy.clone().unwrap_or_else(|| "buy".into()),
                Side::Sell => self.m.vocab.sell.clone().unwrap_or_else(|| "sell".into()),
            });
        };
        let Some(words) = (if option { sides.option.as_ref() } else { sides.equity.as_ref() }) else {
            return Err(BrokerError::unsupported(format!("{} ({}) does not trade {}", self.name, self.m.api, if option { "options" } else { "shares" })));
        };
        let held: f64 = positions.iter().filter(|p| p.symbol == symbol).map(|p| p.qty).sum();
        let intent = Intent::of(symbol, side, qty, held)?;
        intent.word(words).cloned().ok_or_else(|| {
            BrokerError::rejected(format!("{} {qty} `{symbol}` would {}; {} does not do that through this connection", side.as_str(), intent.describe(), self.m.api))
        })
    }

    fn quantity(&mut self, req: &OrderRequest) -> Result<f64> {
        let option = is_option(&req.symbol);
        let rule = if option { self.m.quantity.option } else { self.m.quantity.equity };
        let what = if option { "contracts" } else { "shares" };
        let q = req.qty;
        if !(q.is_finite() && q > 0.0) {
            return Err(BrokerError::rejected(format!("invalid quantity {q}")));
        }
        match rule {
            QtyRule::Any => match self.m.quantity.equity_decimals.filter(|_| !option) {
                None => Ok(q),
                Some(d) => {
                    let f = 10f64.powi(d.min(12) as i32);
                    // Written in tens, 0.29 is a hair under 0.29: allow for that before rounding down.
                    let w = (q * f * (1.0 + 1e-12)).floor() / f;
                    if w <= 0.0 {
                        return Err(BrokerError::rejected(format!("{q} is less than the smallest part of a share {} trades", self.m.api)));
                    }
                    Ok(w)
                }
            },
            _ if q.fract() == 0.0 => Ok(q),
            QtyRule::RoundDown if q >= 1.0 => {
                let w = q.floor();
                self.notes.push(format!("{} {q} `{}` rounded down to {w}: {} trades whole {what}", req.side.as_str(), req.symbol, self.m.api));
                Ok(w)
            }
            _ => Err(BrokerError::rejected(format!("{} needs a whole number of {what}, not {q}", self.m.api))),
        }
    }

    /// An order already placed under this (rewritten) client id, if the brokerage can tell.
    fn lookup(&mut self, cid: &str) -> Result<Option<Order>> {
        let Some(e) = self.m.order_by_client_id.clone() else {
            return Err(BrokerError::unsupported(format!("{} cannot look up orders by client id ({cid})", self.name)));
        };
        let v = vars([("client_id", cid.to_owned())]);
        match &e.find {
            Some(field) => {
                let is_it = |o: &Value| pick(o, field).and_then(text).as_deref() == Some(cid);
                let hit = self.list("order_by_client_id", &e, &v, is_it)?.into_iter().find(is_it);
                hit.map(|o| self.parse_order(&o, None)).transpose()
            }
            None => {
                let reply = match self.call("order_by_client_id", &e, &v) {
                    // Asked for one order by its id: "not found" is an answer, not a failure.
                    Err(_) if self.last_status == 404 => return Ok(None),
                    r => r?,
                };
                let item = self.at(&e, &reply, "lookup")?;
                let o = self.parse_order(item, None)?;
                if o.client_id == cid {
                    Ok(Some(o))
                } else {
                    Err(BrokerError::unavailable(format!("the lookup for client id {cid} answered with another order")))
                }
            }
        }
    }

    /// Send an order; shared by single and multi-leg orders.
    fn submit(&mut self, client_id: &str, cid: &str, s: Submit, body: Value, fallback: Option<&OrderRequest>) -> Result<Order> {
        if s.lookup_first {
            if let Some(existing) = self.lookup(cid)? {
                self.notes.push(format!("order {client_id} was already placed ({} order {}); not sending it again", self.m.api, existing.id));
                return Ok(Order { client_id: client_id.to_owned(), ..existing });
            }
        }
        let sent = match &s.tool {
            Some(tool) => self.tool(s.what, &s.method, tool, body),
            None => {
                let url = self.url(&s.path, &Vars::new(), &BTreeMap::new())?;
                self.send(&s.method, &url, Some((s.format, body)))
            }
        };
        let reply = match sent {
            Ok(r) => r,
            // The outcome is unknown (it may have been accepted), or a refusal could
            // mean "already placed": ask the brokerage whether it knows this client
            // id before giving up. A placement itself is never sent twice.
            Err(e) if matches!(e.kind, ErrorKind::Unavailable | ErrorKind::Rejected) => {
                if self.m.order_by_client_id.is_some() {
                    if let Ok(Some(o)) = self.lookup(cid) {
                        self.notes.push(format!("order {client_id}: the reply was lost, but {} has it as order {}", self.m.api, o.id));
                        return Ok(Order { client_id: client_id.to_owned(), ..o });
                    }
                }
                if e.kind == ErrorKind::Unavailable {
                    return Err(BrokerError::unavailable(format!("{} (the order may or may not have been placed; client id {client_id})", e.message)));
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        let v = s.at.as_deref().and_then(|a| pick(&reply, a)).unwrap_or(&reply);
        let placed = self.parse_order(v, fallback)?;
        if s.refetch {
            // The reply is only an acknowledgement: read the order back for its real state.
            return match self.order(&placed.id) {
                Ok(o) => Ok(Order { client_id: client_id.to_owned(), ..o }),
                Err(e) => Err(BrokerError::unavailable(format!("order {} was placed but its state could not be read ({e}); client id {client_id}", placed.id))),
            };
        }
        Ok(Order { client_id: client_id.to_owned(), ..placed })
    }

    /// The contract size of `symbol`: reported by the brokerage (with the quote) when the
    /// mapping maps it, else 100 for an option and 1 for a share.
    fn size_of(&mut self, symbol: &str) -> f64 {
        if !is_option(symbol) {
            return 1.0;
        }
        if let Some(s) = self.sizes.get(symbol) {
            return *s;
        }
        if self.m.quote.map.contains_key("contract_size") {
            match self.quote(symbol) {
                Ok(q) if q.contract_size.is_some() => return q.multiplier(),
                Ok(_) => {}
                Err(e) => self.notes.push(format!("could not read the contract size of `{symbol}` ({e}); assuming {CONTRACT_SIZE}")),
            }
        }
        CONTRACT_SIZE
    }

    fn read_positions(&mut self) -> Result<Vec<Position>> {
        let e = self.m.positions.clone();
        let listed = self.list("positions", &e, &Vars::new(), |_| false)?;
        let mut out = Vec::new();
        for item in listed {
            let Some(symbol) = field_text(&item, &e.map, "symbol") else { continue };
            let qty = field_num(&item, &e.map, "qty").unwrap_or(0.0);
            if qty.abs() < 1e-12 {
                continue;
            }
            // Some APIs give the total cost instead of the price per unit (an option unit is a contract).
            let avg_cost = match field_num(&item, &e.map, "avg_cost") {
                Some(a) => a,
                None => match field_num(&item, &e.map, "cost_basis") {
                    Some(c) => (c / (qty * self.size_of(&symbol))).abs(),
                    None => 0.0,
                },
            };
            let market_value = field_num(&item, &e.map, "market_value").unwrap_or(0.0);
            out.push(Position { symbol, qty, avg_cost, market_value });
        }
        Ok(out)
    }

    fn read_orders(&mut self) -> Result<Vec<Order>> {
        let e = self.m.open_orders.clone();
        let listed = self.list("open_orders", &e, &Vars::new(), |_| false)?;
        listed.iter().map(|v| self.parse_order(v, None)).collect()
    }

    /// The order list and positions, shared until they are `every` old.
    fn account_read(&mut self) -> Result<(Vec<Order>, Vec<Position>)> {
        if let Some(s) = &mut self.shared {
            if let Some((at, orders, positions)) = &s.account {
                if at.elapsed() < s.every {
                    return Ok((orders.clone(), positions.clone()));
                }
            }
            // Bots that keep asking during an outage must not spend the limit on it.
            if let Some((at, e)) = &s.failed {
                if at.elapsed() < s.every {
                    return Err(e.clone());
                }
            }
            // It takes two requests: one alone would be spent for nothing.
            if let Err(max) = s.room(Class::Reads, 2) {
                return Err(BrokerError::unavailable(format!("{}'s limit of {max} requests a minute is used up", self.m.api)));
            }
        }
        let at = Instant::now();
        let read = self.read_orders().and_then(|o| Ok((o, self.read_positions()?)));
        if let Some(s) = &mut self.shared {
            s.failed = read.as_ref().err().map(|e| (Instant::now(), e.clone()));
        }
        let (orders, positions) = read?;
        if let Some(s) = &mut self.shared {
            s.account = Some((at, orders.clone(), positions.clone()));
            s.behind = false;
        }
        Ok((orders, positions))
    }

    /// Puts an order just placed or changed into the shared list, ahead of the next read.
    fn note_order(&mut self, o: &Order) {
        if let Some(s) = self.shared.as_mut().filter(|_| o.filled_qty > 0.0 || o.state == OrderState::Filled) {
            s.behind = true;
        }
        if let Some((_, orders, _)) = self.shared.as_mut().and_then(|s| s.account.as_mut()) {
            match orders.iter_mut().find(|x| x.id == o.id) {
                Some(x) => *x = o.clone(),
                None => orders.push(o.clone()),
            }
        }
    }

    fn place(&mut self, req: &OrderRequest, fresh: bool) -> Result<Order> {
        let qty = self.quantity(req)?;
        let option = is_option(&req.symbol);
        let positions = if self.m.sides.is_some() { self.positions()? } else { Vec::new() };
        let side = self.side_word(&req.symbol, req.side, qty, &positions)?;
        let p = self.m.place_order.clone();
        let voc = &self.m.vocab;
        let class = if option { voc.option.clone().unwrap_or_else(|| "option".into()) } else { voc.equity.clone().unwrap_or_else(|| "equity".into()) };
        let cid = self.m.client_id.apply(&req.client_id);
        let mut v = vars([
            ("symbol", req.symbol.clone()),
            ("underlying", underlying(&req.symbol)),
            ("option_symbol", if option { req.symbol.clone() } else { String::new() }),
            ("class", class),
            ("side", side),
            ("qty", num_text(qty)),
            ("tif", self.tif_word(req.tif)),
            ("client_id", cid.clone()),
        ]);
        let template = match req.kind {
            Kind::Market => &p.market,
            Kind::Limit { limit } => {
                v.insert("limit".into(), self.price(limit));
                &p.limit
            }
            Kind::Stop { stop } => {
                v.insert("stop".into(), self.price(stop));
                &p.stop
            }
        };
        let body = render_value(template, &self.with_creds(v)).map_err(BrokerError::rejected)?.unwrap_or(Value::Null);
        let fallback = OrderRequest { qty, ..req.clone() };
        let s = Submit { what: "place_order", tool: p.tool.clone(), method: p.method.clone(), path: p.path.clone(), format: p.body_format, at: p.at.clone(), refetch: p.refetch && !fresh, lookup_first: p.lookup_first && !fresh };
        self.buying = req.side == Side::Buy;
        let out = self.submit(&req.client_id, &cid, s, body, Some(&fallback));
        self.buying = false;
        let o = out?;
        let o = Order {
            symbol: if o.symbol.is_empty() { req.symbol.clone() } else { o.symbol },
            qty: if o.qty > 0.0 { o.qty } else { qty },
            ..o
        };
        self.note_order(&o);
        Ok(o)
    }
}

/// Where and how an order is sent.
struct Submit {
    what: &'static str,
    tool: Option<String>,
    method: String,
    path: String,
    format: BodyFormat,
    at: Option<String>,
    refetch: bool,
    lookup_first: bool,
}

impl Broker for RestBroker {
    fn name(&self) -> &str {
        &self.name
    }

    fn environment(&self) -> Environment {
        self.environment
    }

    fn find_by_client_id(&mut self, client_id: &str) -> Result<Option<Order>> {
        // A list lookup (`find`) only sees what the brokerage lists (often today's orders).
        let cid = self.m.client_id.apply(client_id);
        Ok(self.lookup(&cid)?.map(|o| Order { client_id: client_id.to_owned(), ..o }))
    }

    fn check_tools(&mut self) -> Result<Option<String>> {
        if self.m.protocol != Protocol::Mcp {
            return Ok(None);
        }
        let mut token = self.token(None)?;
        self.open_session(&mut token)?;
        let (session, problems) = self.mcp.as_ref().expect("opened above");
        if !problems.is_empty() {
            let all: Vec<String> = problems.iter().map(|(op, why)| format!("{op}: {why}")).collect();
            return Err(BrokerError::unsupported(format!("orders are held back until this fits: {}", all.join("; "))));
        }
        let used: BTreeSet<&str> = self.m.tools().iter().map(|(_, t, _)| *t).collect();
        Ok(Some(format!("{} tools offered, all {} that are used fit", session.tools.len(), used.len())))
    }

    fn account(&mut self) -> Result<Account> {
        let e = self.m.account.clone();
        let reply = self.call("account", &e, &Vars::new())?;
        let v = self.at(&e, &reply, "account")?;
        let cash = field_num(v, &e.map, "cash").ok_or_else(|| BrokerError::unavailable(format!("the account reply has no cash: {}", self.redact(short(v)))))?;
        let equity = field_num(v, &e.map, "equity").unwrap_or(cash);
        let buying_power = field_num(v, &e.map, "buying_power").unwrap_or(cash);
        let currency = field_text(v, &e.map, "currency").unwrap_or_else(|| "USD".into());
        Ok(Account { cash, equity, buying_power, currency })
    }

    fn positions(&mut self) -> Result<Vec<Position>> {
        if self.shared.is_some() {
            return Ok(self.account_read()?.1);
        }
        self.read_positions()
    }

    fn share_reads(&mut self) -> Duration {
        let limits = match self.environment {
            Environment::Live => self.m.environments.live.as_ref(),
            _ => self.m.environments.paper.as_ref(),
        }
        .and_then(|e| e.per_minute);
        // A shared read is two requests; this leaves a third of the limit for the rest.
        let every = limits.map_or(Duration::from_millis(200), |l| Duration::from_secs_f64(180.0 / f64::from(l.reads.max(1))));
        self.shared.get_or_insert_with(|| Shared { every, limits, sent: Default::default(), account: None, failed: None, behind: false, forced: None, quotes: BTreeMap::new() }).every
    }

    fn forget_reads(&mut self) {
        if let Some(s) = &mut self.shared {
            // A bot that keeps asking for what isn't there (sold by hand, say) must not
            // spend the limit every other bot's reads come from.
            if !s.behind {
                if s.forced.is_some_and(|at| at.elapsed() < s.every * 10) {
                    return;
                }
                s.forced = Some(Instant::now());
            }
            s.account = None;
        }
    }

    fn listed_orders(&mut self) -> Result<Vec<Order>> {
        if self.shared.is_some() {
            return Ok(self.account_read()?.0);
        }
        self.read_orders()
    }

    fn quote(&mut self, symbol: &str) -> Result<Quote> {
        let e = self.m.quote.clone();
        let old = self.shared.as_ref().and_then(|s| s.quotes.get(symbol)).map(|(at, q)| (at.elapsed(), q.clone()));
        if let Some((age, q)) = &old {
            if *age < QUOTE_AGE {
                return Ok(q.clone());
            }
        }
        let reply = match (self.call_market("quote", &e, &vars([("symbol", symbol.to_owned()), ("underlying", underlying(symbol))])), old) {
            (Ok(r), _) => r,
            (Err(e), Some((age, q))) if e.kind == ErrorKind::Unavailable && age < STALE_QUOTE => return Ok(q),
            (Err(e), _) => return Err(e),
        };
        let found;
        let v = match &e.find {
            Some(field) => {
                found = list_at(&reply, e.at.as_deref()).into_iter().find(|q| pick(q, field).and_then(text).as_deref() == Some(symbol));
                found.as_ref().ok_or_else(|| BrokerError::rejected(format!("{} has no quote for `{symbol}`", self.m.api)))?
            }
            None => self.at(&e, &reply, "quote")?,
        };
        let bid = field_num(v, &e.map, "bid").filter(|x| *x > 0.0);
        let ask = field_num(v, &e.map, "ask").filter(|x| *x > 0.0);
        let last = field_num(v, &e.map, "last").filter(|x| *x > 0.0).or_else(|| bid.zip(ask).map(|(b, a)| (b + a) / 2.0));
        let Some(last) = last else {
            return Err(BrokerError::unavailable(format!("no price for `{symbol}` in the quote reply")));
        };
        let option = is_option(symbol);
        let contract_size = field_num(v, &e.map, "contract_size").filter(|x| option && *x > 0.0);
        let expires_at = field_text(v, &e.map, "expires_at").filter(|_| option);
        if let Some(s) = contract_size {
            self.sizes.insert(symbol.to_owned(), s);
        }
        let quote = Quote { contract_size, expires_at, ..Quote::new(symbol, bid.unwrap_or(last), ask.unwrap_or(last), last) };
        if let Some(s) = &mut self.shared {
            s.quotes.insert(symbol.to_owned(), (Instant::now(), quote.clone()));
        }
        Ok(quote)
    }

    fn place_order(&mut self, req: &OrderRequest) -> Result<Order> {
        self.place(req, false)
    }

    fn place_new_order(&mut self, req: &OrderRequest) -> Result<Order> {
        // Only a program sharing its reads follows the order up itself.
        let fresh = self.shared.is_some();
        self.place(req, fresh)
    }

    fn place_multileg(&mut self, req: &MultiLegRequest) -> Result<Order> {
        let Some(p) = self.m.place_multileg.clone().filter(|_| self.m.supports_options()) else {
            return Err(BrokerError::unsupported(format!("{} ({}) does not take multi-leg option orders (client id {})", self.name, self.m.api, req.client_id)));
        };
        req.validate()?;
        let positions = self.positions()?;
        let cid = self.m.client_id.apply(&req.client_id);
        let mut v = vars([
            ("underlying", req.underlying.clone()),
            ("symbol", req.underlying.clone()),
            ("class", self.m.vocab.multileg.clone().unwrap_or_else(|| "multileg".into())),
            ("tif", self.tif_word(req.tif)),
            ("client_id", cid.clone()),
        ]);
        let template = match req.price {
            NetPrice::Market => &p.market,
            NetPrice::Debit { price } => {
                v.insert("price".into(), self.price(price));
                &p.debit
            }
            NetPrice::Credit { price } => {
                v.insert("price".into(), self.price(price));
                &p.credit
            }
            NetPrice::Even => p.even.as_ref().ok_or_else(|| BrokerError::unsupported(format!("{} takes no even-price spreads", self.m.api)))?,
        };
        let v = self.with_creds(v);
        let mut body = render_value(template, &v).map_err(BrokerError::rejected)?.unwrap_or_else(|| json!({}));
        let mut legs = Vec::new();
        for (i, leg) in req.legs.iter().enumerate() {
            let side = self.side_word(&leg.symbol, leg.side, leg.qty, &positions)?;
            let mut lv = v.clone();
            lv.insert("i".into(), i.to_string());
            lv.insert("leg.symbol".into(), leg.symbol.clone());
            lv.insert("leg.side".into(), side);
            lv.insert("leg.qty".into(), num_text(leg.qty));
            legs.push(render_value(&p.legs.template, &lv).map_err(BrokerError::rejected)?.unwrap_or(Value::Null));
        }
        let obj = body.as_object_mut().ok_or_else(|| BrokerError::rejected("a multi-leg body template must be an object"))?;
        match p.legs.style {
            LegStyle::Indexed => {
                for l in legs {
                    if let Value::Object(o) = l {
                        obj.extend(o);
                    }
                }
            }
            LegStyle::Array => {
                obj.insert(p.legs.field.clone().unwrap_or_default(), Value::Array(legs));
            }
        }
        let s = Submit { what: "place_multileg", tool: p.tool.clone(), method: p.method.clone(), path: p.path.clone(), format: p.body_format, at: p.at.clone(), refetch: p.refetch, lookup_first: p.lookup_first };
        let o = self.submit(&req.client_id, &cid, s, body, None)?;
        let kind = match (o.kind, req.price) {
            (Kind::Market, NetPrice::Debit { price } | NetPrice::Credit { price }) => Kind::Limit { limit: price },
            (k, _) => k,
        };
        let side = match req.price {
            NetPrice::Credit { .. } => Side::Sell,
            NetPrice::Debit { .. } => Side::Buy,
            _ => o.side,
        };
        let legs = if o.legs.is_empty() { req.legs.clone() } else { o.legs.clone() };
        let qty = if o.qty > 0.0 { o.qty } else { req.legs.iter().map(|l| l.qty).fold(0.0, f64::max) };
        Ok(Order { symbol: req.underlying.clone(), kind, side, legs, qty, ..o })
    }

    fn cancel_order(&mut self, id: &str) -> Result<Order> {
        self.check_id(id)?;
        let e = self.m.cancel_order.clone();
        self.call("cancel_order", &e, &vars([("id", id.to_owned())]))?;
        let o = self.order(id)?;
        self.note_order(&o);
        Ok(o)
    }

    fn order(&mut self, id: &str) -> Result<Order> {
        self.check_id(id)?;
        let e = self.m.order.clone();
        let reply = self.call("order", &e, &vars([("id", id.to_owned())]))?;
        if let Some(field) = &e.find {
            let hit = self.items(&e, &reply)?.into_iter().find(|o| pick(o, field).and_then(text).as_deref() == Some(id));
            return self.parse_order(&hit.ok_or_else(|| BrokerError::rejected(format!("{} has no order {id}", self.m.api)))?, None);
        }
        let v = self.at(&e, &reply, "order")?;
        self.parse_order(v, None)
    }

    fn open_orders(&mut self) -> Result<Vec<Order>> {
        // Some APIs list the whole day's orders; only the working ones are open.
        Ok(self.listed_orders()?.into_iter().filter(|o| !o.state.is_done()).collect())
    }

    fn trading_hours(&mut self, now: i64, days_back: Option<u32>) -> Result<Filled> {
        let Some(h) = self.m.trading_hours.clone() else {
            return Err(BrokerError::unsupported(format!("{} ({}) does not say when its market is open", self.name, self.m.api)));
        };
        let r = &h.request;
        let e = Endpoint { method: r.method.clone(), path: r.path.clone(), query: r.query.clone(), body: r.body.clone(), ..Default::default() };
        let mut kind = ErrorKind::Unavailable;
        let out = h.read(now, days_back, &mut |v| {
            let v: Vars = v.iter().map(|(k, x)| ((*k).to_owned(), x.clone())).collect();
            self.call_market("trading_hours", &e, &v).map_err(|e| {
                kind = e.kind;
                Failed { refused: e.kind == ErrorKind::Rejected, message: e.message }
            })
        });
        out.map_err(|m| BrokerError::new(kind, self.redact(m)))
    }

    fn option_expirations(&mut self, underlying: &str) -> Result<Vec<String>> {
        let Some(e) = self.m.option_expirations.clone() else {
            return Err(BrokerError::unsupported(format!("{} ({}) does not list options (asked for `{underlying}`)", self.name, self.m.api)));
        };
        check_root(underlying)?;
        let reply = self.call_market("option_expirations", &e, &vars([("underlying", underlying.to_owned()), ("symbol", underlying.to_owned())]))?;
        if let Some(p) = &e.at {
            if walk(&reply, p.split('|').next().unwrap_or(p).split('.').next().unwrap_or(p)).is_none() {
                return Err(BrokerError::unavailable(format!("the expirations reply is not understood: {}", self.redact(short(&reply)))));
            }
        }
        Ok(list_at(&reply, e.at.as_deref()).iter().filter_map(text).filter(|d| crate::options::day_of(d).is_some()).map(|d| d[..10].to_owned()).collect())
    }

    fn option_strikes(&mut self, underlying: &str, expiry: &str) -> Result<Vec<f64>> {
        let Some(e) = self.m.option_strikes.clone() else {
            return Err(BrokerError::unsupported(format!("{} ({}) does not list options (asked for `{underlying}` {expiry})", self.name, self.m.api)));
        };
        check_root(underlying)?;
        if crate::options::day_of(expiry).is_none() {
            return Err(BrokerError::rejected(format!("`{expiry}` is not a date (YYYY-MM-DD)")));
        }
        let reply = self.call_market("option_strikes", &e, &vars([("underlying", underlying.to_owned()), ("symbol", underlying.to_owned()), ("expiry", expiry[..10].to_owned())]))?;
        if let Some(p) = &e.at {
            if walk(&reply, p.split('|').next().unwrap_or(p).split('.').next().unwrap_or(p)).is_none() {
                return Err(BrokerError::unavailable(format!("the strikes reply is not understood: {}", self.redact(short(&reply)))));
            }
        }
        Ok(list_at(&reply, e.at.as_deref()).iter().filter_map(number).collect())
    }

    fn option_chain(&mut self, underlying: &str, expiry: &str) -> Result<Vec<OptionQuote>> {
        let Some(e) = self.m.option_chain.clone() else {
            return crate::options::chain_from_quotes(self, underlying, expiry);
        };
        check_root(underlying)?;
        if crate::options::day_of(expiry).is_none() {
            return Err(BrokerError::rejected(format!("`{expiry}` is not a date (YYYY-MM-DD)")));
        }
        let expiry = &expiry[..10];
        let reply = self.call("option_chain", &e, &vars([("underlying", underlying.to_owned()), ("symbol", underlying.to_owned()), ("expiry", expiry.to_owned())]))?;
        if let Some(p) = &e.at {
            if walk(&reply, p.split('|').next().unwrap_or(p).split('.').next().unwrap_or(p)).is_none() {
                return Err(BrokerError::unavailable(format!("the option chain reply is not understood: {}", self.redact(short(&reply)))));
            }
        }
        let mut out = Vec::new();
        for item in list_at(&reply, e.at.as_deref()) {
            let num = |k: &str| field_num(&item, &e.map, k);
            // The contract: its OCC symbol, or built from the strike and the right.
            let parsed = field_text(&item, &e.map, "symbol").and_then(|s| OptionSymbol::parse(&s));
            let contract = match parsed {
                Some(o) => o,
                None => {
                    let right = match field_text(&item, &e.map, "right").map(|r| r.to_lowercase()) {
                        Some(r) if r.starts_with('c') => Right::Call,
                        Some(r) if r.starts_with('p') => Right::Put,
                        _ => continue,
                    };
                    let Some(strike) = num("strike") else { continue };
                    OptionSymbol { root: underlying.to_owned(), expiry: expiry.to_owned(), right, strike }
                }
            };
            if contract.expiry != expiry {
                continue;
            }
            let (bid, ask) = (num("bid").filter(|x| *x > 0.0).unwrap_or(0.0), num("ask").filter(|x| *x > 0.0).unwrap_or(0.0));
            let last = num("last").filter(|x| *x > 0.0).unwrap_or(0.0);
            let greeks = match (num("delta"), num("gamma"), num("theta"), num("vega")) {
                (None, None, None, None) => None,
                (d, g, t, v) => Some(Greeks { delta: d.unwrap_or(0.0), gamma: g.unwrap_or(0.0), theta: t.unwrap_or(0.0), vega: v.unwrap_or(0.0) }),
            };
            let iv = num("iv").filter(|x| *x > 0.0);
            let contract_size = num("contract_size").filter(|x| *x > 0.0);
            if let Some(size) = contract_size {
                self.sizes.insert(contract.occ(), size);
            }
            out.push(OptionQuote {
                symbol: contract.occ(),
                underlying: contract.root.clone(),
                expiry: contract.expiry.clone(),
                right: contract.right,
                strike: contract.strike,
                bid,
                ask,
                last,
                volume: num("volume"),
                open_interest: num("open_interest"),
                contract_size,
                greeks_source: if iv.is_some() || greeks.is_some() { "broker".into() } else { String::new() },
                iv,
                greeks,
            });
        }
        out.sort_by(|a, b| a.strike.total_cmp(&b.strike).then((a.right == Right::Put).cmp(&(b.right == Right::Put))));
        Ok(out)
    }

    fn drain_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_alternatives_and_numbers() {
        let v = json!({"a": {"b": [{"c": "1.5"}, {"c": 2}]}, "n": null, "e": "", "x": "7"});
        assert_eq!(pick(&v, "a.b[0].c").and_then(number), Some(1.5));
        assert_eq!(pick(&v, "a.b[1].c").and_then(number), Some(2.0));
        assert_eq!(pick(&v, "n|e|x").and_then(number), Some(7.0));
        assert!(pick(&v, "a.b[2].c").is_none());
        assert!(pick(&v, "$").is_some());
    }

    #[test]
    fn lists_accept_arrays_single_items_and_nothing() {
        let at = Some("orders.order");
        assert_eq!(list_at(&json!({"orders": {"order": [1, 2]}}), at).len(), 2);
        assert_eq!(list_at(&json!({"orders": {"order": {"id": 1}}}), at).len(), 1);
        assert_eq!(list_at(&json!({"orders": {"order": "2025-01-17"}}), at).len(), 1);
        assert_eq!(list_at(&json!({"orders": "null"}), at).len(), 0);
        assert_eq!(list_at(&json!([1, 2, 3]), None).len(), 3);
    }

    #[test]
    fn templates_fill_numbers_strings_optional_fields_and_complain_about_unknowns() {
        let v = vars([("qty", "2.5".to_owned()), ("symbol", "AAPL".to_owned()), ("empty", String::new()), ("i", "1".to_owned())]);
        let out = render_value(&json!({"s": "{symbol}", "q": "{qty:number}", "t": "{qty}", "o": "{empty?}", "m": "{missing?}", "k[{i}]": "x"}), &v).unwrap().unwrap();
        assert_eq!(out, json!({"s": "AAPL", "q": 2.5, "t": "2.5", "k[1]": "x"}));
        assert!(render_value(&json!("{limit}"), &v).is_err());
    }

    #[test]
    fn open_or_close_is_inferred_and_flips_are_refused() {
        assert_eq!(Intent::of("X", Side::Buy, 1.0, 0.0).unwrap(), Intent::OpenLong);
        assert_eq!(Intent::of("X", Side::Buy, 2.0, 3.0).unwrap(), Intent::OpenLong);
        assert_eq!(Intent::of("X", Side::Buy, 2.0, -2.0).unwrap(), Intent::CloseShort);
        assert_eq!(Intent::of("X", Side::Sell, 2.0, 2.0).unwrap(), Intent::CloseLong);
        assert_eq!(Intent::of("X", Side::Sell, 1.0, 0.0).unwrap(), Intent::OpenShort);
        assert_eq!(Intent::of("X", Side::Sell, 1.0, -1.0).unwrap(), Intent::OpenShort);
        assert!(Intent::of("X", Side::Sell, 3.0, 2.0).is_err());
        assert!(Intent::of("X", Side::Buy, 3.0, -2.0).is_err());
    }

    #[test]
    fn underlyings_are_checked_before_they_reach_a_url() {
        assert!(check_root("SPY").is_ok() && check_root("BRK.B").is_ok());
        assert!(check_root("SPY&x=1").is_err() && check_root("").is_err());
    }
}
