//! Notifications: each account is told about its own strategies by email, SMS, push, chat or
//! any HTTP service.
//!
//! A channel is a record of kind [`KIND`], like a data provider: the HTTP request to make, with
//! `{{name}}` placeholders, and the fields that fill them. Secret fields are kept in the secret
//! store (encrypted with the master key) under the host they are sent to, so pointing a channel
//! somewhere else does not hand it the old key. Every workspace has its own channels.
//!
//! Alerts are gathered for a few seconds and sent as one message, and each channel has a limit
//! per hour, so a busy strategy cannot run up an SMS bill.

use std::collections::{BTreeMap, VecDeque};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ezt_data::source::public_ip;
use ezt_data::Config;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const KIND: &str = "notifier";
pub const MAX_CHANNELS: usize = 10;
/// Alerts arriving within this time of the first go out together.
const GATHER: Duration = Duration::from_secs(5);
const MAX_LINES: usize = 20;
const HOUR: Duration = Duration::from_secs(3600);

/// What a channel can be told about.
pub const EVENTS: [(&str, &str); 5] = [
    ("trades", "Buys, sells and orders"),
    ("risk", "Risk limits, flattening and cancelled orders"),
    ("problems", "Errors, warnings and price feed trouble"),
    ("status", "Deployed, paused, stopped, finished, restored after a restart"),
    ("messages", "What a strategy prints"),
];

fn default_events() -> Vec<String> {
    ["trades", "risk", "problems", "status"].map(String::from).to_vec()
}

/// Ready-made channels to start from (also in `examples/notifiers/`).
pub const PRESETS: [(&str, &str); 7] = [
    ("email-resend", include_str!("../../../examples/notifiers/email-resend.json")),
    ("email-sendgrid", include_str!("../../../examples/notifiers/email-sendgrid.json")),
    ("sms-twilio", include_str!("../../../examples/notifiers/sms-twilio.json")),
    ("push-ntfy", include_str!("../../../examples/notifiers/push-ntfy.json")),
    ("push-pushover", include_str!("../../../examples/notifiers/push-pushover.json")),
    ("chat-slack", include_str!("../../../examples/notifiers/chat-slack.json")),
    ("webhook", include_str!("../../../examples/notifiers/webhook.json")),
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub help: String,
    #[serde(default)]
    pub secret: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub url: String,
    /// `json`, `form` or `text`.
    #[serde(default = "json_format")]
    pub format: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// HTTP basic sign-in: user and password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basic: Option<(String, String)>,
    pub body: Value,
}

fn json_format() -> String {
    "json".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Channel {
    pub title: String,
    /// `email`, `sms`, `push`, `chat` or `webhook`.
    pub channel: String,
    #[serde(default)]
    pub fields: Vec<Field>,
    pub request: Request,
    #[serde(default)]
    pub values: BTreeMap<String, String>,
    #[serde(default = "default_events")]
    pub events: Vec<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "per_hour")]
    pub max_per_hour: u32,
    /// Longest message sent (SMS are billed by length).
    #[serde(default = "max_chars")]
    pub max_chars: usize,
}

fn yes() -> bool {
    true
}
fn per_hour() -> u32 {
    20
}
fn max_chars() -> usize {
    4000
}

/// How the last delivery of a channel went.
#[derive(Debug, Clone, Serialize)]
pub struct Delivery {
    pub at_ms: u64,
    pub ok: bool,
    pub message: String,
}

struct Alert {
    event: &'static str,
    strategy: String,
    text: String,
}

/// The category of an entry of a deployment's activity log.
fn category(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "fill" | "order" => "trades",
        "risk" | "cancel" | "flatten" | "limits" => "risk",
        "error" | "warning" | "feed" => "problems",
        "deployed" | "started" | "paused" | "resumed" | "stopped" | "finished" | "restored" => "status",
        "log" => "messages",
        _ => return None,
    })
}

struct Core {
    config: Config,
    /// Accounts other than the owner's may only reach public HTTPS services.
    restricted: AtomicBool,
    last: Mutex<BTreeMap<String, Delivery>>,
}

pub struct Notifier {
    core: Arc<Core>,
    tx: SyncSender<Alert>,
}

impl Notifier {
    pub fn new(config: Config) -> Arc<Self> {
        let core = Arc::new(Core { config, restricted: AtomicBool::new(false), last: Mutex::new(BTreeMap::new()) });
        let (tx, rx) = sync_channel(1000);
        let worker = core.clone();
        // The thread ends when the last sender is dropped.
        let _ = std::thread::Builder::new().name("notify".into()).spawn(move || worker.run(rx));
        Arc::new(Self { core, tx })
    }

    /// Keeps this workspace's channels to public HTTPS services.
    pub fn restrict(&self) {
        self.core.restricted.store(true, Ordering::SeqCst);
    }

    /// Undoes [`Self::restrict`], for tests that build the owner's workspace like another's.
    #[cfg(test)]
    pub fn unrestrict(&self) {
        self.core.restricted.store(false, Ordering::SeqCst);
    }

    /// Queues an entry of a deployment's activity log. Never blocks: a flood is dropped.
    pub fn publish(&self, kind: &str, strategy: &str, text: &str) {
        if let Some(event) = category(kind) {
            let _ = self.tx.try_send(Alert { event, strategy: strategy.to_owned(), text: text.to_owned() });
        }
    }

    pub fn names(&self) -> Result<Vec<String>, String> {
        self.core.config.list(KIND)
    }

    pub fn channel(&self, name: &str) -> Result<Option<Channel>, String> {
        self.core.channel(name)
    }

    /// Whether a secret field has a saved value for where the channel sends now.
    pub fn has_secret(&self, name: &str, ch: &Channel, field: &str) -> bool {
        self.core.secret_name(name, ch, field).ok().and_then(|n| self.core.config.secret(&n).ok().flatten()).is_some()
    }

    pub fn last(&self, name: &str) -> Option<Delivery> {
        lock(&self.core.last).get(name).cloned()
    }

    /// Saves a channel. `secrets` sets secret fields; one left out or empty stays as it was.
    pub fn save(&self, name: &str, ch: &Channel, secrets: &BTreeMap<String, String>) -> Result<(), String> {
        check_name(name)?;
        check(ch)?;
        let existing = self.names()?;
        if !existing.iter().any(|n| n == name) && existing.len() >= MAX_CHANNELS {
            return Err(format!("at most {MAX_CHANNELS} notification channels"));
        }
        for (field, value) in secrets {
            if !ch.fields.iter().any(|f| f.secret && &f.name == field) {
                return Err(format!("`{field}` is not a secret field of this channel"));
            }
            if value.len() > 2000 || value.chars().any(char::is_control) {
                return Err(format!("`{field}`: not a usable value"));
            }
            if !value.is_empty() {
                let secret = self.core.secret_name(name, ch, field)?;
                self.core.config.set_secret(&secret, value)?;
            }
        }
        self.core.config.put(KIND, name, &serde_json::to_value(ch).map_err(|e| e.to_string())?)
    }

    pub fn delete(&self, name: &str) -> Result<bool, String> {
        if let Some(ch) = self.core.channel(name)? {
            for f in ch.fields.iter().filter(|f| f.secret) {
                if let Ok(secret) = self.core.secret_name(name, &ch, &f.name) {
                    let _ = self.core.config.delete_secret(&secret);
                }
            }
        }
        lock(&self.core.last).remove(name);
        self.core.config.delete(KIND, name)
    }

    /// Sends one message to `to` through an email channel, in place of the channel's own `To`
    /// (blocking). For account emails, such as password-reset links. The address can't decide
    /// where the request goes: a channel whose whole address is the `to` field is refused.
    pub fn send_email(&self, name: &str, to: &str, title: &str, message: &str) -> Result<(), String> {
        let mut ch = self.core.channel(name)?.ok_or_else(|| format!("there is no notification channel `{name}`"))?;
        if ch.channel != "email" || !ch.fields.iter().any(|f| !f.secret && f.name == "to") || address_field(&ch) == Some("to") {
            return Err(format!("`{name}` is not an email channel with a `to` field"));
        }
        if to.is_empty() || to.len() > 254 || to.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err("not an email address".into());
        }
        ch.values.insert("to".into(), to.to_owned());
        // A link must not be cut off by a limit meant for alerts.
        ch.max_chars = ch.max_chars.max(4000);
        self.core.deliver(name, &ch, title, message)
    }

    /// Sends a test message now (blocking).
    pub fn test(&self, name: &str) -> Result<(), String> {
        let ch = self.core.channel(name)?.ok_or("there is no such channel")?;
        self.core.deliver(name, &ch, "eztrading test", "Notifications from eztrading reach you.")
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty() && name.len() <= 40 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    ok.then_some(()).ok_or_else(|| "a channel's name is 1 to 40 letters, digits, `-` or `_`".into())
}

/// Rejects a channel that could not be sent, without looking at secrets.
fn check(ch: &Channel) -> Result<(), String> {
    if !["json", "form", "text"].contains(&ch.request.format.as_str()) {
        return Err("`format` is json, form or text".into());
    }
    if ch.fields.len() > 20 || ch.values.len() > 20 || ch.request.headers.len() > 20 {
        return Err("too many fields".into());
    }
    if let Some(e) = ch.events.iter().find(|e| !EVENTS.iter().any(|(id, _)| id == e)) {
        return Err(format!("`{e}` is not an event"));
    }
    if !(1..=1000).contains(&ch.max_per_hour) || !(20..=20_000).contains(&ch.max_chars) {
        return Err("`max_per_hour` is 1 to 1000 and `max_chars` 20 to 20000".into());
    }
    for (name, value) in &ch.values {
        if !ch.fields.iter().any(|f| !f.secret && &f.name == name) {
            return Err(format!("`{name}` is not a field of this channel"));
        }
        if value.len() > 500 || value.chars().any(char::is_control) {
            return Err(format!("`{name}`: not a usable value"));
        }
    }
    if serde_json::to_string(ch).map_or(true, |s| s.len() > 8000) {
        return Err("the channel is too large".into());
    }
    target(ch).map(|_| ())
}

/// The field that is the whole address, as in a custom webhook (`"url": "{{url}}"`).
fn address_field(ch: &Channel) -> Option<&str> {
    let name = ch.request.url.strip_prefix("{{")?.strip_suffix("}}")?;
    ch.fields.iter().any(|f| !f.secret && f.name == name).then_some(name)
}

/// The address with the scheme and host settled: only the address itself, as a whole, may come
/// from a field, so that nothing secret or changing decides where secrets are sent.
fn target(ch: &Channel) -> Result<reqwest::Url, String> {
    let template = match address_field(ch) {
        Some(f) => ch.values.get(f).filter(|v| !v.is_empty()).ok_or_else(|| format!("fill in `{f}`"))?.clone(),
        None => ch.request.url.clone(),
    };
    let rest = template.split_once("://").map(|(_, r)| r).ok_or("the address must start with https://")?;
    if rest.split(['/', '?', '#']).next().is_some_and(|authority| authority.contains("{{")) {
        return Err("the host in the address can't be a placeholder".into());
    }
    let url = reqwest::Url::parse(&template.replace("{{", "x").replace("}}", "x")).map_err(|e| format!("the address: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("the address must be http or https".into());
    }
    Ok(url)
}

/// Replaces `{{name}}` by its value; an unknown name is an error.
fn fill(template: &str, vars: &BTreeMap<String, String>, encode: bool) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let Some(len) = rest[start + 2..].find("}}") else { break };
        out.push_str(&rest[..start]);
        let name = &rest[start + 2..start + 2 + len];
        let value = vars.get(name).ok_or_else(|| format!("fill in `{name}`"))?;
        if encode {
            for b in value.bytes() {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
        } else {
            out.push_str(value);
        }
        rest = &rest[start + len + 4..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Fills every string of a body, so that a value can't change the body's shape.
fn fill_json(v: &Value, vars: &BTreeMap<String, String>) -> Result<Value, String> {
    Ok(match v {
        Value::String(s) => Value::String(fill(s, vars, false)?),
        Value::Array(a) => Value::Array(a.iter().map(|x| fill_json(x, vars)).collect::<Result<_, _>>()?),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| Ok((k.clone(), fill_json(x, vars)?))).collect::<Result<Map<_, _>, String>>()?),
        other => other.clone(),
    })
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    s.chars().take(max.saturating_sub(1)).chain(['…']).collect()
}

impl Core {
    fn channel(&self, name: &str) -> Result<Option<Channel>, String> {
        check_name(name)?;
        match self.config.get(KIND, name)? {
            Some(v) => serde_json::from_value(v).map(Some).map_err(|e| format!("channel {name}: {e}")),
            None => Ok(None),
        }
    }

    fn secret_name(&self, name: &str, ch: &Channel, field: &str) -> Result<String, String> {
        let url = target(ch)?;
        let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
        Ok(format!("{KIND}/{name}/{}{port}/{field}", url.host_str().unwrap_or_default()))
    }

    fn deliver(&self, name: &str, ch: &Channel, title: &str, message: &str) -> Result<(), String> {
        let result = self.send(name, ch, title, message);
        let delivery = Delivery { at_ms: now_ms(), ok: result.is_ok(), message: result.clone().err().unwrap_or_else(|| "sent".into()) };
        lock(&self.last).insert(name.to_owned(), delivery);
        result
    }

    fn send(&self, name: &str, ch: &Channel, title: &str, message: &str) -> Result<(), String> {
        let mut vars = ch.values.clone();
        for f in ch.fields.iter().filter(|f| f.secret) {
            let value = self.config.secret(&self.secret_name(name, ch, &f.name)?)?;
            vars.insert(f.name.clone(), value.ok_or_else(|| format!("enter `{}` again (none is saved for this address)", f.name))?);
        }
        let title = clip(&title.replace(|c: char| c.is_control(), " "), 120);
        vars.insert("title".into(), title);
        vars.insert("message".into(), clip(message, ch.max_chars));

        let url = match address_field(ch) {
            Some(f) => ch.values.get(f).cloned().unwrap_or_default(),
            None => fill(&ch.request.url, &vars, true)?,
        };
        let url = reqwest::Url::parse(&url).map_err(|e| format!("the address: {e}"))?;
        let mut client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(15)).redirect(reqwest::redirect::Policy::none());
        if self.restricted.load(Ordering::SeqCst) {
            if url.scheme() != "https" {
                return Err("only https addresses are allowed for this account".into());
            }
            let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
            let found: Vec<SocketAddr> = (host, url.port_or_known_default().unwrap_or(443)).to_socket_addrs().map_err(|e| format!("cannot find {host}: {e}"))?.collect();
            if found.is_empty() || !found.iter().all(|a| public_ip(a.ip())) {
                return Err(format!("{host} is not a public address"));
            }
            // Connect to the address that was checked, whatever the name says a moment later.
            client = client.resolve(host, found[0]).no_proxy();
        }
        let client = client.build().map_err(|e| e.to_string())?;
        let mut req = client.post(url);
        for (k, v) in &ch.request.headers {
            req = req.header(k.as_str(), fill(v, &vars, false)?);
        }
        if let Some((user, password)) = &ch.request.basic {
            req = req.basic_auth(fill(user, &vars, false)?, Some(fill(password, &vars, false)?));
        }
        let body = fill_json(&ch.request.body, &vars)?;
        req = match ch.request.format.as_str() {
            "form" => req.form(&body.as_object().ok_or("a form body is an object")?.iter().map(|(k, v)| (k.clone(), v.as_str().map_or_else(|| v.to_string(), str::to_owned))).collect::<Vec<_>>()),
            "text" => req.body(body.as_str().ok_or("a text body is a string")?.to_owned()),
            _ => req.json(&body),
        };
        // The address can hold a secret, so it is left out of errors.
        let resp = req.send().map_err(|e| format!("cannot reach the service: {}", e.without_url()))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        Err(format!("the service answered {}", status.as_u16()))
    }

    /// Sends what has gathered to every channel that wants it.
    fn run(&self, rx: Receiver<Alert>) {
        let mut sent: BTreeMap<String, VecDeque<Instant>> = BTreeMap::new();
        let mut held: BTreeMap<String, usize> = BTreeMap::new();
        while let Ok(first) = rx.recv() {
            let mut batch = vec![first];
            let until = Instant::now() + GATHER;
            loop {
                match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                    Ok(a) => batch.push(a),
                    Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            for name in self.config.list(KIND).unwrap_or_default() {
                let Ok(Some(ch)) = self.channel(&name) else { continue };
                if !ch.enabled {
                    continue;
                }
                let wanted: Vec<&Alert> = batch.iter().filter(|a| ch.events.iter().any(|e| e == a.event)).collect();
                if wanted.is_empty() {
                    continue;
                }
                let times = sent.entry(name.clone()).or_default();
                while times.front().is_some_and(|t| t.elapsed() > HOUR) {
                    times.pop_front();
                }
                if times.len() >= ch.max_per_hour as usize {
                    *held.entry(name.clone()).or_default() += wanted.len();
                    continue;
                }
                times.push_back(Instant::now());
                let (title, message) = compose(&wanted, held.remove(&name).unwrap_or(0));
                if let Err(e) = self.deliver(&name, &ch, &title, &message) {
                    eprintln!("notification {name}: {e}");
                }
            }
        }
    }
}

fn compose(alerts: &[&Alert], held: usize) -> (String, String) {
    let one = alerts.iter().all(|a| a.strategy == alerts[0].strategy);
    let title = match (one, alerts.len()) {
        (true, 1) => format!("{}: {}", alerts[0].strategy, alerts[0].event),
        (true, n) => format!("{}: {n} alerts", alerts[0].strategy),
        (false, n) => format!("eztrading: {n} alerts"),
    };
    let mut lines: Vec<String> = alerts.iter().take(MAX_LINES).map(|a| if one { a.text.clone() } else { format!("{}: {}", a.strategy, a.text) }).collect();
    if alerts.len() > MAX_LINES {
        lines.push(format!("… and {} more", alerts.len() - MAX_LINES));
    }
    if held > 0 {
        lines.push(format!("({held} earlier alert(s) were held back by the hourly limit)"));
    }
    (title, lines.join("\n"))
}

/// A preset as a channel, ready to be filled in.
pub fn preset(id: &str) -> Option<Channel> {
    PRESETS.iter().find(|(p, _)| *p == id).and_then(|(_, text)| serde_json::from_str(text).ok())
}

/// The presets, for the page.
pub fn presets_view() -> Vec<Value> {
    PRESETS.iter().filter_map(|(id, _)| preset(id).map(|c| json!({ "id": id, "title": c.title, "channel": c.channel, "fields": c.fields }))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    fn store() -> Config {
        crate::data_store::for_tests().1
    }

    /// A stand-in service that keeps each request (headers and body).
    fn service() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/send", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(vec![]));
        let keep = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut len) = (String::new(), 0usize);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                keep.lock().unwrap().push(format!("{head}\n{}", String::from_utf8_lossy(&body)));
                let _ = (&stream).write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        (url, seen)
    }

    fn webhook(url: &str) -> Channel {
        let mut c = preset("webhook").unwrap();
        c.values.insert("url".into(), url.into());
        c
    }

    #[test]
    fn every_preset_is_a_channel_that_can_be_saved_once_filled_in() {
        for (id, _) in PRESETS {
            let mut c = preset(id).unwrap_or_else(|| panic!("{id} does not parse"));
            for f in c.fields.clone().iter().filter(|f| !f.secret) {
                let value = if address_field(&c) == Some(f.name.as_str()) { "https://example.com/hook" } else { "x" };
                c.values.insert(f.name.clone(), value.into());
            }
            check(&c).unwrap_or_else(|e| panic!("{id}: {e}"));
        }
    }

    #[test]
    fn a_test_message_carries_the_secret_and_the_text_stays_text() {
        let (url, seen) = service();
        let n = Notifier::new(store());
        n.save("hook", &webhook(&url), &BTreeMap::from([("TOKEN".into(), "s3cret".into())])).unwrap();
        n.test("hook").unwrap();
        let got = seen.lock().unwrap()[0].clone();
        assert!(got.to_lowercase().contains("authorization: bearer s3cret"), "{got}");
        assert!(got.contains("eztrading test"), "{got}");
        assert!(n.last("hook").unwrap().ok);

        // Quotes in a message do not change the body's shape.
        let body = fill_json(&json!({ "text": "{{message}}" }), &BTreeMap::from([("message".into(), "a\",\"x\":\"b".into())])).unwrap();
        assert_eq!(body.as_object().unwrap().len(), 1);
    }

    #[test]
    fn an_account_email_goes_to_the_address_given_and_only_through_an_email_channel() {
        let (url, seen) = service();
        let n = Notifier::new(store());
        n.save("hook", &webhook(&url), &BTreeMap::from([("TOKEN".into(), "t".into())])).unwrap();
        assert!(n.send_email("hook", "bob@example.com", "t", "m").unwrap_err().contains("not an email channel"));
        let mut mail = preset("email-resend").unwrap();
        mail.request.url = url.clone();
        mail.values.insert("from".into(), "studio@example.com".into());
        mail.values.insert("to".into(), "owner@example.com".into());
        mail.max_chars = 20;
        n.save("mail", &mail, &BTreeMap::from([("API_KEY".into(), "k".into())])).unwrap();
        assert!(n.send_email("mail", "bob@example.com\r\nBcc: x@y.z", "t", "m").is_err());
        let link = format!("https://studio.example/reset#{}", "a".repeat(64));
        n.send_email("mail", "bob@example.com", "Choose a new password", &link).unwrap();
        let got = seen.lock().unwrap()[0].clone();
        assert!(got.contains("bob@example.com") && !got.contains("owner@example.com") && got.contains(&link), "{got}");
        assert!(n.channel("mail").unwrap().unwrap().values["to"] == "owner@example.com", "the channel itself is unchanged");
    }

    #[test]
    fn a_saved_secret_does_not_follow_the_channel_to_another_host() {
        let (url, seen) = service();
        let n = Notifier::new(store());
        n.save("hook", &webhook(&url), &BTreeMap::from([("TOKEN".into(), "s3cret".into())])).unwrap();
        let (other, seen_other) = service();
        n.save("hook", &webhook(&other), &BTreeMap::new()).unwrap();
        assert!(n.test("hook").unwrap_err().contains("TOKEN"));
        assert!(seen.lock().unwrap().is_empty() && seen_other.lock().unwrap().is_empty());
    }

    #[test]
    fn other_accounts_only_reach_public_https_services() {
        let (url, seen) = service();
        let n = Notifier::new(store());
        n.restrict();
        for address in [url.as_str(), "https://127.0.0.1:2022/x", "https://localhost/x", "https://192.168.1.4/x", "https://169.254.169.254/latest"] {
            n.save("hook", &webhook(address), &BTreeMap::from([("TOKEN".into(), "t".into())])).unwrap();
            let e = n.test("hook").unwrap_err();
            assert!(e.contains("public") || e.contains("https"), "{address}: {e}");
        }
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn alerts_are_sent_together_and_only_the_events_asked_for() {
        let (url, seen) = service();
        let n = Notifier::new(store());
        let mut c = webhook(&url);
        c.events = vec!["trades".into()];
        n.save("hook", &c, &BTreeMap::from([("TOKEN".into(), "t".into())])).unwrap();
        n.publish("fill", "bot", "BUY 1 AAA @ 2");
        n.publish("fill", "bot", "SELL 1 AAA @ 3");
        n.publish("state", "bot", "FLAT to LONG");
        n.publish("error", "bot", "not asked for");
        for _ in 0..200 {
            if !seen.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let got = seen.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].contains("BUY 1 AAA") && got[0].contains("SELL 1 AAA") && !got[0].contains("not asked for") && !got[0].contains("LONG"), "{}", got[0]);
    }
}
