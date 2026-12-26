//! Signing in at a brokerage in the browser, for connections whose mapping has `sign_in`
//! (a brokerage reached over MCP).
//!
//! It is OAuth 2.1 as the MCP specification describes it: the brokerage's server names the
//! place to sign in, Studio registers itself there, and the browser comes back with a code
//! that Studio exchanges, with PKCE, for a pair of tokens. Studio never sees a password.
//!
//! What it gives is kept with the connection like its other credentials: one value,
//! encrypted when there is a database, never shown and never exported. It is tied to the address of
//! the server it was made for, and renewed when it runs out.

use crate::passkeys::encode;
use crate::settings::Settings;
use ezt_broker::mapping::{is_local, SignIn, SIGN_IN};
use ezt_broker::mcp::{Fault, Session};
use ezt_broker::{BrokerError, ErrorKind, TokenSource};
use openssl::{rand::rand_bytes, sha::sha256};
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::result::Result;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long the browser may take to come back.
const PATIENCE: Duration = Duration::from_secs(15 * 60);
/// Sign-ins under way at a time, per account.
const MAX_PENDING: usize = 20;
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REPLY: u64 = 256 * 1024;
/// Renew this long before a token runs out.
const EARLY_SECS: u64 = 60;

/// What a sign-in gave: everything needed to use and renew it.
#[derive(Clone, Serialize, Deserialize)]
struct Kept {
    /// The brokerage server it is for; it is sent nowhere else.
    server: String,
    resource: String,
    token_url: String,
    client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_secret: Option<String>,
    /// Send the client's secret in the `Authorization` header and not in the form.
    #[serde(default)]
    basic: bool,
    access: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh: Option<String>,
    /// Unix time; absent when the server did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
}

/// A sign-in the browser has not come back from.
struct Pending {
    connection: String,
    kept: Kept,
    issuer: String,
    needs_iss: bool,
    verifier: String,
    redirect: String,
    began: Instant,
}

/// The sign-ins of one account's connections.
pub struct SignIns {
    settings: Weak<Settings>,
    section: &'static str,
    pending: Mutex<HashMap<String, Pending>>,
    /// One renewal at a time per connection: a renewal token works only once.
    renewing: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
}

/// What the browser came back with.
#[derive(Deserialize, Default)]
pub struct Answer {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub iss: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_description: Option<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn random() -> Result<String, String> {
    let mut b = [0; 32];
    rand_bytes(&mut b).map_err(|e| format!("no random numbers: {e}"))?;
    Ok(encode(&b))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Someone else's words, short enough and plain enough to show.
fn quote(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(200).collect()
}

fn client() -> Result<Client, String> {
    // A redirect could carry a code or a token to another place.
    Client::builder().timeout(TIMEOUT).connect_timeout(Duration::from_secs(5)).redirect(reqwest::redirect::Policy::none()).user_agent("eztrading-studio").build().map_err(|e| format!("http client: {e}"))
}

/// An address a server named: https, or this computer when the brokerage itself is a stand-in here.
fn named(what: &str, url: &str, server: &str) -> Result<Url, String> {
    let u = Url::parse(url).map_err(|_| format!("{what} `{}` is not an address", quote(url)))?;
    if !(u.scheme() == "https" || (is_local(server) && is_local(url))) || u.host_str().is_none() || !u.username().is_empty() || u.password().is_some() {
        return Err(format!("{what} `{}` is not a plain https address", quote(url)));
    }
    Ok(u)
}

enum Failed {
    /// The server answered with an error of its own.
    Refused(String),
    Lost(String),
}

impl Failed {
    fn text(self) -> String {
        match self {
            Failed::Refused(t) | Failed::Lost(t) => t,
        }
    }
}

/// Sends a request and reads the JSON it answers with.
fn ask(what: &str, r: RequestBuilder) -> Result<Value, Failed> {
    let r = r.header("Accept", "application/json").send().map_err(|e| Failed::Lost(format!("{what} could not be reached: {}", if e.is_timeout() { "no answer in time" } else { "no connection" })))?;
    let status = r.status();
    let mut text = String::new();
    r.take(MAX_REPLY).read_to_string(&mut text).map_err(|_| Failed::Lost(format!("{what}: the answer broke off")))?;
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if status.is_success() {
        return if v.is_object() { Ok(v) } else { Err(Failed::Lost(format!("{what}: the answer is not understood"))) };
    }
    let why = ["error_description", "error"].iter().find_map(|k| v[*k].as_str()).map_or_else(|| format!("status {}", status.as_u16()), quote);
    if status.is_client_error() && status.as_u16() != 429 && status.as_u16() != 408 {
        Err(Failed::Refused(format!("{what} refused: {why}")))
    } else {
        Err(Failed::Lost(format!("{what} is not working now: {why}")))
    }
}

/// `name="value"` in a `WWW-Authenticate` header.
fn param(header: &str, name: &str) -> Option<String> {
    let mut rest = header;
    while let Some(at) = rest.find(name) {
        let starts = rest[..at].chars().next_back().map_or(true, |c| c == ' ' || c == ',');
        let after = &rest[at + name.len()..];
        if let Some(v) = after.trim_start().strip_prefix('=').filter(|_| starts) {
            let v = v.trim_start();
            return Some(match v.strip_prefix('"') {
                Some(q) => q.split('"').next().unwrap_or("").to_owned(),
                None => v.split([',', ' ']).next().unwrap_or("").to_owned(),
            });
        }
        rest = after;
    }
    None
}

/// `https://host/a/b` -> `https://host/.well-known/<name>/a/b`.
fn well_known(at: &Url, name: &str) -> Url {
    let mut u = at.clone();
    u.set_path(&format!("/.well-known/{name}{}", at.path().trim_end_matches('/')));
    u.set_query(None);
    u.set_fragment(None);
    u
}

fn list(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_owned)).collect()
}

/// Where and how to sign in at a brokerage's server, by its own account.
struct Place {
    resource: String,
    issuer: String,
    meta: Value,
    scopes: Vec<String>,
}

fn find(http: &Client, server: &str, wanted: &SignIn) -> Result<Place, String> {
    let base = named("the brokerage's address", server, server)?;
    let challenge = match Session::open(http.clone(), server, TIMEOUT, BTreeMap::new(), None) {
        Err(Fault::SignIn(h)) => h,
        Err(f) => return Err(format!("the brokerage could not be asked where to sign in: {}", quote(&f.to_string()))),
        Ok(_) => return Err("this server does not ask for a sign-in".into()),
    };
    // What the server says about itself: at the address it gave, or at the usual ones.
    let mut places = vec![];
    match param(&challenge, "resource_metadata") {
        Some(u) => places.push(named("the brokerage's sign-in description", &u, server)?),
        None => {
            places.push(well_known(&base, "oauth-protected-resource"));
            let mut root = base.clone();
            root.set_path("");
            places.push(well_known(&root, "oauth-protected-resource"));
        }
    }
    let about = first(http, "the brokerage's sign-in description", places)?;
    let resource = about["resource"].as_str().unwrap_or(server).to_owned();
    let r = named("the brokerage's own address", &resource, server)?;
    let within = |a: &str, b: &str| a == b || b.strip_prefix(a.trim_end_matches('/')).is_some_and(|x| x.starts_with('/'));
    if r.origin() != base.origin() || !within(r.path(), base.path()) {
        return Err(format!("the brokerage's sign-in is for `{}`, not for {server}", quote(&resource)));
    }
    let issuer = list(&about["authorization_servers"]).into_iter().next().ok_or("the brokerage does not say where to sign in")?;
    let at = named("the sign-in server", &issuer, server)?;
    let mut appended = at.clone();
    appended.set_path(&format!("{}/.well-known/openid-configuration", at.path().trim_end_matches('/')));
    let meta = first(http, "the sign-in server", vec![well_known(&at, "oauth-authorization-server"), well_known(&at, "openid-configuration"), appended])?;
    let same = |a: &str, b: &str| a.trim_end_matches('/') == b.trim_end_matches('/');
    if !meta["issuer"].as_str().is_some_and(|i| same(i, &issuer)) {
        return Err("the sign-in server's description belongs to another server".into());
    }
    if !list(&meta["code_challenge_methods_supported"]).iter().any(|m| m == "S256") {
        return Err("the sign-in server does not offer the protection a sign-in needs (PKCE with S256)".into());
    }
    let mut scopes = if !wanted.scopes.is_empty() {
        wanted.scopes.clone()
    } else if let Some(s) = param(&challenge, "scope").filter(|s| !s.is_empty()) {
        s.split(' ').map(str::to_owned).collect()
    } else {
        list(&about["scopes_supported"])
    };
    // A bot runs for longer than one token lasts.
    if list(&meta["scopes_supported"]).iter().any(|s| s == "offline_access") && !scopes.iter().any(|s| s == "offline_access") {
        scopes.push("offline_access".into());
    }
    Ok(Place { resource, issuer: meta["issuer"].as_str().unwrap_or_default().to_owned(), meta, scopes })
}

/// The first of several addresses that has an answer.
fn first(http: &Client, what: &str, places: Vec<Url>) -> Result<Value, String> {
    let mut last = format!("{what} was not found");
    for u in places {
        match ask(what, http.get(u)) {
            Ok(v) => return Ok(v),
            Err(Failed::Refused(_)) => {}
            Err(Failed::Lost(t)) => last = t,
        }
    }
    Err(last)
}

impl Kept {
    fn read(v: &str, server: &str) -> Option<Kept> {
        serde_json::from_str::<Kept>(v).ok().filter(|k| k.server == server && named("", &k.token_url, server).is_ok())
    }

    /// Asks for tokens; `form` says for what.
    fn ask(&mut self, http: &Client, form: &[(&str, &str)]) -> Result<(), Failed> {
        let mut f: Vec<(&str, &str)> = form.to_vec();
        f.push(("resource", &self.resource));
        f.push(("client_id", &self.client_id));
        let mut r = http.post(&self.token_url);
        if let Some(s) = &self.client_secret {
            if self.basic {
                let part = |s: &str| url_part(s);
                r = r.basic_auth(part(&self.client_id), Some(part(s)));
            } else {
                f.push(("client_secret", s));
            }
        }
        let v = ask("the sign-in server", r.form(&f))?;
        let access = v["access_token"].as_str().filter(|a| !a.is_empty()).ok_or_else(|| Failed::Lost("the sign-in server gave no access".into()))?.to_owned();
        if v["token_type"].as_str().is_some_and(|t| !t.eq_ignore_ascii_case("bearer")) {
            return Err(Failed::Refused("the sign-in server gave a kind of access that is not supported".into()));
        }
        self.access = access;
        if let Some(r) = v["refresh_token"].as_str().filter(|r| !r.is_empty()) {
            self.refresh = Some(r.to_owned());
        }
        self.expires_at = v["expires_in"].as_u64().map(|s| now().saturating_add(s));
        Ok(())
    }
}

fn url_part(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

impl SignIns {
    pub fn new(settings: &Arc<Settings>, section: &'static str) -> Arc<Self> {
        Arc::new(Self { settings: Arc::downgrade(settings), section, pending: Mutex::default(), renewing: Mutex::default() })
    }

    fn kept(&self, connection: &str, server: &str) -> Option<Kept> {
        let c = self.settings.upgrade()?.connection(self.section, connection)?;
        Kept::read(c.values.get(SIGN_IN)?.as_str()?, server)
    }

    /// Whether the saved connection holds a sign-in for `server`. It may have run out.
    pub fn signed_in(&self, connection: &str, server: &str) -> bool {
        self.kept(connection, server).is_some()
    }

    fn save(&self, connection: &str, value: Value) -> Result<(), String> {
        let s = self.settings.upgrade().ok_or("Studio is stopping")?;
        let change = Map::from_iter([(SIGN_IN.to_owned(), value)]);
        s.update_connection(self.section, connection, None, None, &change).map(drop).map_err(|e| e.to_string())
    }

    /// Starts a sign-in for a connection to `server`. Returns the address to open in the
    /// browser, which will come back to `redirect`.
    pub fn begin(&self, connection: &str, server: &str, wanted: &SignIn, redirect: &str) -> Result<String, String> {
        let http = client()?;
        let place = find(&http, server, wanted)?;
        let at = |k: &str, what: &str| -> Result<Url, String> { named(what, place.meta[k].as_str().ok_or_else(|| format!("the sign-in server has no {what}"))?, server) };
        let mut page = at("authorization_endpoint", "sign-in page")?;
        let token_url = at("token_endpoint", "address for tokens")?;
        let register = match place.meta["registration_endpoint"].as_str() {
            Some(_) => at("registration_endpoint", "address for registering")?,
            None => return Err("the brokerage does not let apps register themselves, so EZTrading cannot ask for a sign-in there".into()),
        };
        let scope = place.scopes.join(" ");
        let mut me = json!({
            "client_name": "EZTrading", "redirect_uris": [redirect], "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"], "token_endpoint_auth_method": "none",
        });
        if !scope.is_empty() {
            me["scope"] = scope.clone().into();
        }
        let r = ask("registering EZTrading at the brokerage", http.post(register).json(&me)).map_err(Failed::text)?;
        let client_id = r["client_id"].as_str().filter(|c| !c.is_empty()).ok_or("registering EZTrading at the brokerage gave no id")?.to_owned();
        let (state, verifier) = (random()?, random()?);
        {
            let mut q = page.query_pairs_mut();
            q.append_pair("response_type", "code")
                .append_pair("client_id", &client_id)
                .append_pair("redirect_uri", redirect)
                .append_pair("state", &state)
                .append_pair("code_challenge", &encode(&sha256(verifier.as_bytes())))
                .append_pair("code_challenge_method", "S256")
                .append_pair("resource", &place.resource);
            if !scope.is_empty() {
                q.append_pair("scope", &scope);
            }
        }
        let kept = Kept {
            server: server.to_owned(),
            resource: place.resource,
            token_url: token_url.to_string(),
            client_id,
            client_secret: r["client_secret"].as_str().filter(|s| !s.is_empty()).map(str::to_owned),
            basic: r["token_endpoint_auth_method"] == "client_secret_basic",
            access: String::new(),
            refresh: None,
            expires_at: None,
        };
        let needs_iss = place.meta["authorization_response_iss_parameter_supported"] == true;
        let mut p = lock(&self.pending);
        // Only the newest sign-in of a connection counts.
        p.retain(|_, x| x.began.elapsed() < PATIENCE && x.connection != connection);
        if p.len() >= MAX_PENDING {
            return Err("too many sign-ins are under way; finish one or try again in a while".into());
        }
        p.insert(state, Pending { connection: connection.to_owned(), kept, issuer: place.issuer, needs_iss, verifier, redirect: redirect.to_owned(), began: Instant::now() });
        Ok(page.to_string())
    }

    /// Finishes the sign-in the browser came back from and keeps what it gave. `server_of`
    /// gives the address a connection uses now. Returns the connection's name.
    pub fn finish(&self, a: &Answer, server_of: &dyn Fn(&str) -> Result<String, String>) -> Result<String, String> {
        // Each one counts once, whatever comes of it.
        let p = lock(&self.pending).remove(&a.state).filter(|p| p.began.elapsed() < PATIENCE);
        let mut p = p.ok_or("this sign-in is not one that is under way here: it was used already, took too long, or began in another account. Start it again in Settings")?;
        match a.iss.as_deref() {
            Some(i) if i.trim_end_matches('/') != p.issuer.trim_end_matches('/') => return Err("the answer came from another sign-in server, so it was not used".into()),
            None if p.needs_iss => return Err("the answer does not say which sign-in server it is from, so it was not used".into()),
            _ => {}
        }
        if let Some(e) = &a.error {
            let why = if e == "access_denied" { "access was not given".to_owned() } else { quote(a.error_description.as_deref().unwrap_or(e)) };
            return Err(format!("the brokerage did not sign you in: {why}"));
        }
        let code = a.code.as_deref().filter(|c| !c.is_empty()).ok_or("the brokerage sent no sign-in code")?;
        if server_of(&p.connection)? != p.kept.server {
            return Err(format!("`{}` was changed to another server meanwhile; sign in again", p.connection));
        }
        p.kept.ask(&client()?, &[("grant_type", "authorization_code"), ("code", code), ("redirect_uri", &p.redirect), ("code_verifier", &p.verifier)]).map_err(Failed::text)?;
        self.save(&p.connection, serde_json::to_string(&p.kept).map_err(|e| e.to_string())?.into())?;
        Ok(p.connection)
    }

    fn turn(&self, connection: &str) -> Arc<Mutex<()>> {
        lock(&self.renewing).entry(connection.to_owned()).or_default().clone()
    }

    /// The tokens of a saved connection, for its adapter.
    pub fn source(self: &Arc<Self>, connection: &str, server: &str) -> Arc<dyn TokenSource> {
        Arc::new(Source { all: self.clone(), connection: connection.to_owned(), server: server.to_owned() })
    }
}

struct Source {
    all: Arc<SignIns>,
    connection: String,
    server: String,
}

impl TokenSource for Source {
    fn token(&self, stale: Option<&str>) -> ezt_broker::Result<String> {
        let ended = |why: &str| BrokerError::new(ErrorKind::Auth, format!("{why}: sign in to `{}` in Settings", self.connection));
        let turn = self.all.turn(&self.connection);
        let _turn = lock(&turn);
        // Read again under the lock: another connection of the same account may have renewed it.
        let mut k = self.all.kept(&self.connection, &self.server).ok_or_else(|| ended("not signed in"))?;
        let fresh = k.expires_at.map_or(true, |t| now().saturating_add(EARLY_SECS) < t);
        if fresh && stale != Some(k.access.as_str()) {
            return Ok(k.access);
        }
        let Some(refresh) = k.refresh.clone() else { return Err(ended("the sign-in has run out")) };
        let http = client().map_err(BrokerError::unavailable)?;
        match k.ask(&http, &[("grant_type", "refresh_token"), ("refresh_token", &refresh)]) {
            Ok(()) => {}
            Err(Failed::Refused(_)) => return Err(ended("the brokerage no longer accepts the sign-in")),
            Err(Failed::Lost(t)) => return Err(BrokerError::unavailable(t)),
        }
        // It may have been cleared, or made anew, while the server was answering.
        if self.all.kept(&self.connection, &self.server).and_then(|x| x.refresh).as_deref() != Some(refresh.as_str()) {
            return Err(BrokerError::unavailable("the sign-in was changed in Settings just now"));
        }
        let text = serde_json::to_string(&k).map_err(|e| BrokerError::unavailable(e.to_string()))?;
        self.all.save(&self.connection, text.into()).map_err(|e| BrokerError::unavailable(format!("the renewed sign-in could not be saved: {e}")))?;
        Ok(k.access)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_addresses_are_read() {
        let h = "Bearer error=\"invalid_token\", resource_metadata=\"https://a.example/x?y=1\", scope=\"read trade\"";
        assert_eq!(param(h, "resource_metadata").as_deref(), Some("https://a.example/x?y=1"));
        assert_eq!(param(h, "scope").as_deref(), Some("read trade"));
        assert_eq!(param("Bearer scope=a, x=b", "x").as_deref(), Some("b"));
        assert_eq!(param("Bearer my_scope=\"z\"", "scope"), None);
        let u = Url::parse("https://a.example/mcp/trading/").unwrap();
        assert_eq!(well_known(&u, "oauth-protected-resource").as_str(), "https://a.example/.well-known/oauth-protected-resource/mcp/trading");
        assert_eq!(well_known(&Url::parse("https://a.example").unwrap(), "x").as_str(), "https://a.example/.well-known/x");
        assert!(named("x", "https://b.example/t", "https://a.example").is_ok());
        for bad in ["http://127.0.0.1:80/", "http://b.example/", "javascript:alert(1)", "https://u:p@b.example/", "file:///etc/passwd"] {
            assert!(named("x", bad, "https://a.example").is_err(), "{bad}");
        }
        assert!(named("x", "http://127.0.0.1:80/", "http://127.0.0.1:9/mcp").is_ok());
    }
}
