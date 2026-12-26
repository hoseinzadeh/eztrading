//! A connection is one brokerage account: which
//! [`Mapping`] (API) it uses, which environment (paper by default), where each
//! credential comes from, and the safety limits.
//!
//! ```json
//! { "name": "tradier-sandbox", "mapping": "tradier", "environment": "paper",
//!   "credentials": { "token": "TRADIER_TOKEN", "account": "TRADIER_ACCOUNT" },
//!   "limits": { "max_order_value": 2000, "max_position_value": 5000 } }
//! ```
//!
//! Credentials are only ever read from the sources named here, by the user: an
//! environment variable (`"TRADIER_TOKEN"` or `{"env": "TRADIER_TOKEN"}`), a file on
//! the server (`{"file": "/etc/eztrading/tradier-token"}`) or a secret saved by the
//! server (`{"store": "id"}`). A credential the mapping marks as not secret (an
//! account number) may also be given as it is (`{"value": "VA12345678"}`). A connection kept in
//! Studio's settings refers to its own saved value (`{"setting": "token"}`), which Studio
//! resolves. The mapping cannot name any of these.

use crate::mapping::{check_url, host, valid_name};
use crate::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Gives the access token of a browser sign-in (OAuth), renewing it when needed.
pub trait TokenSource: Send + Sync {
    /// A token to use now. `stale` is one the server has just refused: a different one is
    /// wanted, or an [`ErrorKind::Auth`] error when only a new sign-in would help.
    fn token(&self, stale: Option<&str>) -> Result<String>;
}

/// Where the value of one credential comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialRef {
    /// An environment variable of the server process.
    Env(String),
    /// A file on the server holding the value (surrounding whitespace is ignored).
    File(String),
    /// A secret the server keeps (for example one entered in the dashboard's settings).
    Store(String),
    /// The value itself; only for a credential the mapping marks `"secret": false`.
    Value(String),
    /// A value saved with the connection in the dashboard's settings (encrypted when secret);
    /// the program that holds the settings resolves it.
    Setting(String),
}

impl CredentialRef {
    pub fn describe(&self) -> String {
        match self {
            CredentialRef::Env(n) => format!("the environment variable `{n}`"),
            CredentialRef::File(p) => format!("the file `{p}`"),
            CredentialRef::Store(k) => format!("the saved secret `{k}`"),
            CredentialRef::Value(_) => "the value in the connection".into(),
            CredentialRef::Setting(k) => format!("the {k} saved in Settings"),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum RawRef {
    Name(String),
    Source(RawSource),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    store: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    setting: Option<String>,
}

impl RawSource {
    fn one(&self) -> Option<CredentialRef> {
        match (&self.env, &self.file, &self.store, &self.value, &self.setting) {
            (Some(n), None, None, None, None) => Some(CredentialRef::Env(n.clone())),
            (None, Some(p), None, None, None) => Some(CredentialRef::File(p.clone())),
            (None, None, Some(k), None, None) => Some(CredentialRef::Store(k.clone())),
            (None, None, None, Some(v), None) => Some(CredentialRef::Value(v.clone())),
            (None, None, None, None, Some(k)) => Some(CredentialRef::Setting(k.clone())),
            _ => None,
        }
    }
}

impl Serialize for CredentialRef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut r = RawSource { env: None, file: None, store: None, value: None, setting: None };
        match self {
            CredentialRef::Env(n) => r.env = Some(n.clone()),
            CredentialRef::File(p) => r.file = Some(p.clone()),
            CredentialRef::Store(k) => r.store = Some(k.clone()),
            CredentialRef::Value(v) => r.value = Some(v.clone()),
            CredentialRef::Setting(k) => r.setting = Some(k.clone()),
        }
        r.serialize(s)
    }
}

impl<'de> Deserialize<'de> for CredentialRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error;
        match RawRef::deserialize(d)? {
            RawRef::Name(n) => Ok(CredentialRef::Env(n)),
            RawRef::Source(r) => r.one().ok_or_else(|| D::Error::custom("a credential is an environment variable name, or one of {\"env\": NAME}, {\"file\": PATH}, {\"store\": ID}, {\"value\": VALUE}")),
        }
    }
}

fn file_ok(p: &str) -> bool {
    p.starts_with('/') && p.len() <= 400 && !p.chars().any(|c| c.is_control()) && !p.split('/').any(|x| x == "..")
}

fn env_name_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= 100 && n.starts_with(|c: char| c.is_ascii_uppercase() || c == '_') && n.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ConnectionFile {
    name: String,
    #[serde(default)]
    description: String,
    /// A mapping name (`mappings/<api>.json`) or the mapping itself.
    mapping: Value,
    #[serde(default)]
    environment: Option<Environment>,
    #[serde(default)]
    credentials: BTreeMap<String, CredentialRef>,
    #[serde(default)]
    limits: Limits,
    /// Only for a paper connection to a local stand-in: replaces every URL of the environment.
    #[serde(default)]
    base_url: Option<String>,
}

/// A checked connection: an account on one API.
#[derive(Debug, Clone)]
pub struct ConnectionSpec {
    pub name: String,
    pub description: String,
    pub mapping: Mapping,
    pub environment: Environment,
    pub credentials: BTreeMap<String, CredentialRef>,
    pub limits: Limits,
    pub base_url_override: Option<String>,
}

impl ConnectionSpec {
    /// The mapping name a connection file refers to, if it refers to one by name.
    pub fn mapping_name(v: &Value) -> Option<&str> {
        v.get("mapping").and_then(Value::as_str)
    }

    /// Parse a connection, loading its mapping by name with `load` when needed.
    pub fn load(v: &Value, load: &dyn Fn(&str) -> std::result::Result<Value, String>) -> std::result::Result<ConnectionSpec, String> {
        match Self::mapping_name(v) {
            Some(name) => {
                if !valid_name(name) {
                    return Err(format!("`mapping` `{name}` must be letters, digits, `-` or `_`"));
                }
                let m = load(name).map_err(|e| format!("mapping `{name}`: {e}"))?;
                let mut full = v.clone();
                full["mapping"] = m;
                Self::parse(&full)
            }
            None => Self::parse(v),
        }
    }

    /// Parse and check a connection whose `mapping` is already inline.
    pub fn parse(v: &Value) -> std::result::Result<ConnectionSpec, String> {
        if v.get("mapping").is_none() && (v.get("adapter").is_some() || v.get("place_order").is_some()) {
            return Err("this is an older connection format; a connection now names a `mapping` and its `credentials` (see docs/brokers.md)".into());
        }
        let f: ConnectionFile = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        if !f.mapping.is_object() {
            return Err("`mapping` must name a mapping file or be a mapping".into());
        }
        let mapping = Mapping::parse(&f.mapping).map_err(|e| format!("mapping `{}`: {e}", f.mapping.get("api").and_then(Value::as_str).unwrap_or("?")))?;
        if !valid_name(&f.name) {
            return Err("`name` must be letters, digits, `-` or `_` (at most 40)".into());
        }
        let environment = f.environment.unwrap_or(Environment::Paper);
        if environment == Environment::Simulated {
            return Err("`environment` must be `paper` or `live`".into());
        }
        if mapping.env(environment).is_none() {
            let name = if environment == Environment::Live { "live" } else { "paper" };
            return Err(format!("the `{}` mapping has no `{name}` environment", mapping.api));
        }
        for (slot, r) in &f.credentials {
            if !mapping.credentials.contains_key(slot) {
                return Err(format!("`credentials.{slot}`: the `{}` mapping has no such credential (it has: {})", mapping.api, mapping.credentials.keys().cloned().collect::<Vec<_>>().join(", ")));
            }
            match r {
                CredentialRef::Env(n) if !env_name_ok(n) => return Err(format!("`credentials.{slot}`: `{n}` is not an environment variable name (A-Z, 0-9, _)")),
                CredentialRef::Store(k) if !valid_name(k) => return Err(format!("`credentials.{slot}`: `{k}` is not a saved-secret id")),
                CredentialRef::File(p) if !file_ok(p) => return Err(format!("`credentials.{slot}`: `{p}` must be an absolute file path")),
                CredentialRef::Setting(k) if k != slot => return Err(format!("`credentials.{slot}`: a saved setting can only be the connection's own `{slot}`")),
                CredentialRef::Value(_) if mapping.credentials[slot].secret => {
                    return Err(format!("`credentials.{slot}` ({}) is a secret: name an environment variable, a file or a saved secret that holds it, never the value", mapping.credentials[slot].label))
                }
                CredentialRef::Value(v) if !mapping.credentials[slot].charset.check(v) => return Err(format!("`credentials.{slot}`: the value has characters the mapping does not allow")),
                _ => {}
            }
        }
        for (slot, s) in &mapping.credentials {
            if !s.optional && !f.credentials.contains_key(slot) {
                return Err(format!("`credentials.{slot}` ({}) is needed: name the environment variable, file or saved secret that holds it", s.label));
            }
        }
        if let Some(b) = &f.base_url {
            if environment == Environment::Live {
                return Err("a live connection always uses the mapping's own hosts; `base_url` is only for a paper connection to a test server".into());
            }
            check_url("`base_url`", b, false)?;
            if mapping.live_only_hosts().contains(&host(b)) {
                return Err(format!("a paper connection cannot point at {} (real money); use environment `live` for that", host(b)));
            }
        }
        Ok(ConnectionSpec {
            name: f.name,
            description: f.description,
            mapping,
            environment,
            credentials: f.credentials,
            limits: f.limits,
            base_url_override: f.base_url.map(|b| b.trim_end_matches('/').to_owned()),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn description(&self) -> &str {
        if self.description.is_empty() {
            &self.mapping.description
        } else {
            &self.description
        }
    }

    pub fn environment(&self) -> Environment {
        self.environment
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// The base URL requests go to.
    pub fn base_url(&self) -> String {
        self.urls().0
    }

    /// The base URL and the other named URLs, after any test-server override.
    pub fn urls(&self) -> (String, BTreeMap<String, String>) {
        let e = self.mapping.env(self.environment).expect("checked in parse");
        match &self.base_url_override {
            Some(b) => (b.clone(), e.urls.keys().map(|k| (k.clone(), b.clone())).collect()),
            None => (e.base_url.trim_end_matches('/').to_owned(), e.urls.iter().map(|(k, v)| (k.clone(), v.trim_end_matches('/').to_owned())).collect()),
        }
    }

    /// Every host this connection may send requests (and so credentials) to.
    pub fn hosts(&self) -> Vec<String> {
        let (b, u) = self.urls();
        let mut h: Vec<String> = std::iter::once(b).chain(u.into_values()).map(|x| host(&x)).collect();
        h.sort();
        h.dedup();
        h
    }

    /// Environment variables the connection reads (as the user named them).
    pub fn env_names(&self) -> Vec<String> {
        let mut out: Vec<String> = self.credentials.values().filter_map(|r| if let CredentialRef::Env(n) = r { Some(n.clone()) } else { None }).collect();
        out.sort();
        out.dedup();
        out
    }

    /// Credentials whose source has no value, as (slot, where it should come from).
    pub fn missing(&self, resolve: &dyn Fn(&CredentialRef) -> Option<String>) -> Vec<(String, CredentialRef)> {
        self.credentials.iter().filter(|(_, r)| resolve(r).filter(|v| !v.trim().is_empty()).is_none()).map(|(s, r)| (s.clone(), r.clone())).collect()
    }

    pub fn supports_options(&self) -> bool {
        self.mapping.supports_options()
    }

    /// Open the connection; `resolve` reads each credential from its source.
    pub fn connect(&self, resolve: &dyn Fn(&CredentialRef) -> Option<String>) -> Result<Box<dyn Broker>> {
        self.connect_with(resolve, None)
    }

    /// [`Self::connect`] for a mapping with `sign_in`: `tokens` keeps what the sign-in gave.
    pub fn connect_with(&self, resolve: &dyn Fn(&CredentialRef) -> Option<String>, tokens: Option<Arc<dyn TokenSource>>) -> Result<Box<dyn Broker>> {
        Ok(Box::new(RestBroker::connect_with(self, resolve, tokens)?))
    }

    /// The connection as a settings form shows it: no credential values, only where they come from.
    pub fn settings_view(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "description": self.description,
            "mapping": self.mapping.api,
            "environment": self.environment,
            "real_money": self.environment == Environment::Live,
            "hosts": self.hosts(),
            "credentials": self.credentials,
            "limits": self.limits,
        })
    }

    /// The connection file to save for a settings form's values (the mapping by name).
    pub fn to_file(&self) -> Value {
        let mut v = serde_json::json!({
            "name": self.name,
            "mapping": self.mapping.api,
            "environment": self.environment,
            "credentials": self.credentials,
            "limits": self.limits,
        });
        if !self.description.is_empty() {
            v["description"] = self.description.clone().into();
        }
        if let Some(b) = &self.base_url_override {
            v["base_url"] = b.clone().into();
        }
        v
    }
}

/// Reads a credential file: at most 16 KiB, surrounding whitespace removed.
pub fn read_secret_file(path: &str) -> Option<String> {
    use std::io::Read;
    if !file_ok(path) {
        return None;
    }
    let f = std::fs::File::open(path).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    f.take(16 * 1024 + 1).read_to_string(&mut text).ok()?;
    if text.len() > 16 * 1024 {
        return None;
    }
    let v = text.trim();
    (!v.is_empty()).then(|| v.to_owned())
}

/// Reads credentials from environment variables, files and values in the connection
/// (saved secrets are not available).
pub fn env_only(env: &dyn Fn(&str) -> Option<String>) -> impl Fn(&CredentialRef) -> Option<String> + '_ {
    move |r| match r {
        CredentialRef::Env(n) => env(n),
        CredentialRef::File(p) => read_secret_file(p),
        CredentialRef::Store(_) | CredentialRef::Setting(_) => None,
        CredentialRef::Value(v) => Some(v.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The example Tradier mapping (in `examples/brokers/tradier.json`); nothing is built in.
    fn tradier() -> Value {
        let file: Value = serde_json::from_str(include_str!("../../../examples/brokers/tradier.json")).unwrap();
        file["configs"].as_array().unwrap().iter().find(|r| r["kind"] == "broker_mapping").unwrap()["body"].clone()
    }

    fn mapping(api: &str) -> std::result::Result<Value, String> {
        (api == "tradier").then(tradier).ok_or_else(|| format!("no mapping `{api}`"))
    }

    fn conn(extra: Value) -> std::result::Result<ConnectionSpec, String> {
        let mut v = json!({"name": "t", "mapping": "tradier", "credentials": {"token": "TRADIER_TOKEN", "account": "TRADIER_ACCOUNT"}});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        ConnectionSpec::load(&v, &mapping)
    }

    #[test]
    fn paper_is_the_default_and_live_is_marked_real_money() {
        let c = conn(json!({})).unwrap();
        assert_eq!(c.environment(), Environment::Paper);
        assert_eq!(c.hosts(), ["sandbox.tradier.com"]);
        assert_eq!(c.settings_view()["real_money"], false);
        let live = conn(json!({"environment": "live"})).unwrap();
        assert_eq!(live.settings_view()["real_money"], true);
        assert_eq!(live.hosts(), ["api.tradier.com"]);
        let schema = live.mapping.settings_schema();
        let envs = schema["environments"].as_array().unwrap();
        assert!(envs.iter().any(|e| e["id"] == "live" && e["real_money"] == true && e["default"] == false));
        assert!(envs.iter().any(|e| e["id"] == "paper" && e["real_money"] == false && e["default"] == true));
        let field = |k: &str| schema["fields"].as_array().unwrap().iter().find(|c| c["key"] == k).unwrap().clone();
        let token = field("credentials.token");
        assert_eq!((token["kind"].clone(), token["required"].clone(), token["needed"].clone()), (json!("secret"), json!(false), json!(true)));
        assert!(token["help"].as_str().unwrap().contains("${NAME}"));
        assert_eq!(field("credentials.account")["kind"], "secret");
        // the same section shape as the database settings
        let section = crate::mapping::settings_schema(std::slice::from_ref(&live.mapping));
        assert_eq!((section["section"].clone(), section["key"].clone(), section["backends"][0]["name"].clone()), (json!("brokers"), json!("mapping"), json!("tradier")));
        assert!(section["common"].as_array().unwrap().iter().any(|f| f["key"] == "environment" && f["default"] == "paper"));
        assert_eq!(section["actions"][0]["id"], "test_connection");
    }

    #[test]
    fn credentials_come_only_from_names_the_user_gave() {
        // a mapping cannot read the environment
        let mut m = tradier();
        m["headers"]["X-Leak"] = "${HOME}".into();
        let e = ConnectionSpec::parse(&json!({"name": "t", "mapping": m, "credentials": {"token": "A", "account": "B"}})).unwrap_err();
        assert!(e.contains("cannot read environment variables"), "{e}");
        // nor use a credential it did not declare
        let mut m = tradier();
        m["headers"]["X-Other"] = "{cred.password}".into();
        assert!(ConnectionSpec::parse(&json!({"name": "t", "mapping": m, "credentials": {"token": "A", "account": "B"}})).is_err());
        // every required credential needs a source, and only declared slots are accepted
        assert!(conn(json!({"credentials": {"token": "TRADIER_TOKEN"}})).unwrap_err().contains("account"));
        assert!(conn(json!({"credentials": {"token": "T", "account": "A", "pin": "P"}})).is_err());
        assert!(conn(json!({"credentials": {"token": "lower-case", "account": "A"}})).is_err());
        // saved secrets are named, not inlined
        let c = conn(json!({"credentials": {"token": {"store": "tradier-token"}, "account": {"env": "ACCT"}}})).unwrap();
        assert_eq!(c.env_names(), ["ACCT"]);
        let file = c.to_file();
        assert_eq!(file["credentials"]["token"], json!({"store": "tradier-token"}));
        assert_eq!(ConnectionSpec::load(&file, &mapping).unwrap().credentials, c.credentials);
        // a file on the server, or the value itself for a credential that is not secret
        let c = conn(json!({"credentials": {"token": {"file": "/run/secrets/tradier"}, "account": {"value": "VA123"}}})).unwrap();
        assert_eq!(c.to_file()["credentials"]["account"], json!({"value": "VA123"}));
        assert!(conn(json!({"credentials": {"token": {"value": "abcdef"}, "account": "A"}})).unwrap_err().contains("is a secret"));
        assert!(conn(json!({"credentials": {"token": {"file": "relative/path"}, "account": "A"}})).is_err());
        assert!(conn(json!({"credentials": {"token": {"file": "/a/../etc/passwd"}, "account": "A"}})).is_err());
        assert!(conn(json!({"credentials": {"token": "T", "account": {"value": "VA/123"}}})).is_err());
        assert!(conn(json!({"credentials": {"token": {"env": "T", "store": "x"}, "account": "A"}})).is_err());
        // the old format is told apart from the new one
        let old = json!({"name": "t", "adapter": "tradier", "token": "${TRADIER_TOKEN}"});
        assert!(ConnectionSpec::parse(&old).unwrap_err().contains("older connection format"));
    }

    #[test]
    fn requests_only_go_to_the_mapping_hosts() {
        // a path cannot leave the declared hosts
        let mut m = tradier();
        m["account"]["path"] = "https://evil.example/steal".into();
        assert!(Mapping::parse(&m).unwrap_err().contains("must start with `/`"));
        // a paper connection may point at a local test server, never at the live host
        assert!(conn(json!({"base_url": "http://127.0.0.1:9999"})).is_ok());
        assert!(conn(json!({"base_url": "https://api.tradier.com"})).unwrap_err().contains("real money"));
        assert!(conn(json!({"base_url": "http://example.com"})).is_err());
        // a live connection never takes another URL
        assert!(conn(json!({"environment": "live", "base_url": "http://127.0.0.1:9999"})).is_err());
        // live hosts must be https
        let mut m = tradier();
        m["environments"]["live"]["base_url"] = "http://api.tradier.com".into();
        assert!(Mapping::parse(&m).is_err());
    }

    #[test]
    fn unknown_placeholders_and_bad_mappings_are_refused_with_the_reason() {
        let mut m = tradier();
        m["quote"]["query"]["x"] = "{whatever}".into();
        assert!(Mapping::parse(&m).unwrap_err().contains("{whatever}"));
        let mut m = tradier();
        m.as_object_mut().unwrap().remove("order_by_client_id");
        assert!(Mapping::parse(&m).unwrap_err().contains("lookup_first"));
        let mut m = tradier();
        m.as_object_mut().unwrap().remove("sides");
        assert!(Mapping::parse(&m).unwrap_err().contains("sides.option"));
    }
}
