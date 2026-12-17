//! AI connections and provider mappings, kept as records in a
//! [`ConfigStore`] (see [`crate::store`]): nothing is built in. Mappings and
//! connections are added by importing JSON ([`Registry::import`]) or from the
//! settings page; keys go in a [`SecretStore`].
//!
//! A key is write-only: it can be saved or cleared, never read back through
//! the API. It is bound to the host it was saved for, so pointing a connection
//! at another server drops the key instead of sending it there. A key from the
//! server's environment (the mapping's `key.env`) is only used for the
//! mapping's own host, for the same reason.

use crate::client::HttpModel;
use crate::gate::{Limits, Usage};
use crate::spec::ProviderSpec;
use crate::store::{self, ConfigStore, DocumentStore, FileSecrets, MemorySecrets, MemoryStore, SecretStore};
use crate::{check_base_url, host_of, valid_name, AiError, Answer, Model, Prompt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Seconds since 1970; a function so tests can move time.
pub type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

pub const MAX_TIMEOUT_SECS: u64 = 120;
/// The most records one import may hold.
pub const MAX_IMPORT_RECORDS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConnectionConfig {
    pub name: String,
    /// The provider mapping to use.
    pub provider: String,
    #[serde(default)]
    pub description: String,
    /// Another server for the same kind of API (a proxy, a self-hosted model,
    /// a regional endpoint). Empty means the mapping's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    pub model: String,
    /// Instructions sent with every call on this connection.
    #[serde(default)]
    pub system: String,
    #[serde(default = "d_max_tokens")]
    pub max_tokens: u32,
    #[serde(default)]
    pub temperature: f64,
    #[serde(default = "d_timeout")]
    pub timeout_secs: u64,
    /// Rate, cost and size limits (stored as fields of the connection itself).
    #[serde(default, flatten)]
    pub limits: Limits,
    /// The connection a strategy gets when it names none.
    #[serde(default)]
    pub default: bool,
    /// Values for the provider mapping's own fields (its `fields`), by key.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub params: Map<String, Value>,
}

fn d_max_tokens() -> u32 {
    256
}
fn d_timeout() -> u64 {
    20
}

/// The field of a connection record that refers to its key, as
/// `{"$secret": "inference/<name>/api_key"}`; the key itself is in the secret store.
pub const KEY_FIELD: &str = "api_key";
/// The field that names the host a key may be sent to. Without it, a key is
/// only sent to the provider mapping's own host.
pub const KEY_HOST_FIELD: &str = "key_host";
/// The format of the database's configuration files.
pub const CONFIG_FILE_FORMAT: &str = "eztrading-config";

/// The name a connection's key is stored under.
pub fn key_secret_name(connection: &str) -> String {
    format!("inference/{connection}/api_key")
}

fn secret_ref(v: &Value) -> Option<&str> {
    let o = v.as_object()?;
    (o.len() == 1).then(|| o.get("$secret")?.as_str()).flatten()
}

/// Checks a connection record's body on its own (what a database can check
/// when it is saved; that its provider mapping exists is checked on use).
pub fn check_connection_body(body: &Value) -> Result<(), String> {
    let c: ConnectionConfig = serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
    check_fields(&c)?;
    if let Some(k) = body.get(KEY_FIELD) {
        match secret_ref(k) {
            Some(n) if n == key_secret_name(&c.name) => {}
            _ => return Err(format!("`{KEY_FIELD}` must be {{\"$secret\": \"{}\"}}; keys are never stored in a record", key_secret_name(&c.name))),
        }
    }
    if let Some(h) = body.get(KEY_HOST_FIELD) {
        if !h.as_str().is_some_and(|h| !h.is_empty() && h.len() <= 255 && h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))) {
            return Err(format!("`{KEY_HOST_FIELD}` must be a host name"));
        }
    }
    Ok(())
}

/// Checks a provider mapping record's body.
pub fn check_provider_body(body: &Value) -> Result<(), String> {
    let spec = ProviderSpec::parse(&body.to_string())?;
    if !valid_name(&spec.name) {
        return Err(format!("`{}` is not a valid name (letters, digits, - and _)", spec.name));
    }
    Ok(())
}

fn check_fields(c: &ConnectionConfig) -> Result<(), String> {
    if !valid_name(&c.name) {
        return Err(format!("`{}` is not a valid name (letters, digits, - and _)", c.name));
    }
    if let Some(u) = c.base_url.as_deref().filter(|u| !u.trim().is_empty()) {
        check_base_url(u)?;
    }
    if c.model.trim().is_empty() {
        return Err("choose a model".into());
    }
    if c.max_tokens == 0 || c.max_tokens > 100_000 {
        return Err("max_tokens must be between 1 and 100000".into());
    }
    if !(0.0..=2.0).contains(&c.temperature) {
        return Err("temperature must be between 0 and 2".into());
    }
    if c.timeout_secs == 0 || c.timeout_secs > MAX_TIMEOUT_SECS {
        return Err(format!("the timeout must be between 1 and {MAX_TIMEOUT_SECS} seconds"));
    }
    c.limits.validate()
}

/// What an import added or replaced.
#[derive(Debug, Default, Clone, Serialize, PartialEq)]
pub struct Imported {
    pub providers: Vec<String>,
    pub connections: Vec<String>,
    /// Names of the keys saved (never their values).
    pub secrets: Vec<String>,
}

pub struct Registry {
    store: Arc<dyn ConfigStore>,
    secrets: Arc<dyn SecretStore>,
    env: EnvFn,
    clock: ClockFn,
    usage: Mutex<HashMap<String, Arc<Mutex<Usage>>>>,
    /// Stand-in models for tests, by connection name.
    fakes: Mutex<HashMap<String, Arc<dyn Model>>>,
    /// Stand-in conversation models for tests, by connection name.
    pub(crate) chat_fakes: Mutex<HashMap<String, Arc<dyn crate::chat::ChatModel>>>,
}

impl Registry {
    pub fn new(store: Arc<dyn ConfigStore>, secrets: Arc<dyn SecretStore>, env: EnvFn) -> Self {
        let clock: ClockFn = Arc::new(|| SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0));
        Registry { store, secrets, env, clock, usage: Mutex::default(), fakes: Mutex::default(), chat_fakes: Mutex::default() }
    }

    /// Records in `<workspace>/.config-store/`, keys in `<workspace>/.secrets/`
    /// (until the database layer's config store backs them).
    pub fn in_workspace(workspace: &Path, env: EnvFn) -> Self {
        Self::new(Arc::new(DocumentStore::new(&workspace.join(".config-store"))), Arc::new(FileSecrets::new(&workspace.join(".secrets"))), env)
    }

    pub fn from_process_env(workspace: &Path) -> Self {
        Self::in_workspace(workspace, Arc::new(|n| std::env::var(n).ok()))
    }

    /// Everything in memory (tests, embedding).
    pub fn in_memory(env: EnvFn) -> Self {
        Self::new(Arc::new(MemoryStore::default()), Arc::new(MemorySecrets::default()), env)
    }

    pub(crate) fn clock(&self) -> ClockFn {
        self.clock.clone()
    }

    pub fn with_clock(mut self, clock: ClockFn) -> Self {
        self.clock = clock;
        self
    }

    /// Answers calls on `name` with `model` instead of over HTTP (tests).
    pub fn fake(&self, name: &str, model: Arc<dyn Model>) {
        self.fakes.lock().unwrap().insert(name.to_owned(), model);
    }

    /// Where the records are kept, for the settings page.
    pub fn storage(&self) -> String {
        self.store.describe()
    }

    fn record(&self, name: &str) -> Option<Value> {
        self.store.get(store::CONNECTION, name).ok()?
    }

    // ---- providers ----

    /// Every stored provider mapping, and the stored records that are not
    /// valid mappings.
    pub fn providers(&self) -> (BTreeMap<String, ProviderSpec>, Vec<String>) {
        let mut out = BTreeMap::new();
        let mut errors = vec![];
        match self.store.list(store::PROVIDER) {
            Ok(records) => {
                for (name, v) in records {
                    match ProviderSpec::parse(&v.to_string()) {
                        Ok(s) if s.name == name => {
                            out.insert(name, s);
                        }
                        Ok(s) => errors.push(format!("{name}: its name is `{}`", s.name)),
                        Err(e) => errors.push(format!("{name}: {e}")),
                    }
                }
            }
            Err(e) => errors.push(e),
        }
        (out, errors)
    }

    pub fn provider(&self, name: &str) -> Option<ProviderSpec> {
        let v = self.store.get(store::PROVIDER, name).ok()??;
        ProviderSpec::parse(&v.to_string()).ok().filter(|s| s.name == name)
    }

    /// A provider mapping as it was saved (for editing).
    pub fn provider_record(&self, name: &str) -> Option<Value> {
        self.store.get(store::PROVIDER, name).ok()?
    }

    /// Adds or replaces a provider mapping, after checking it.
    pub fn save_provider(&self, mapping: &Value) -> Result<ProviderSpec, String> {
        check_provider_body(mapping)?;
        let spec = ProviderSpec::parse(&mapping.to_string())?;
        self.check_key_env_hosts(std::slice::from_ref(&spec))?;
        self.keep_keys_on_their_host(&spec)?;
        self.store.put(store::PROVIDER, &spec.name, mapping)?;
        Ok(spec)
    }

    /// A key from the server's environment goes to one host only: refuses mappings that
    /// would send the same environment variable to two hosts, or move it to another host
    /// when a mapping's address changes. `incoming` are the mappings about to be saved.
    fn check_key_env_hosts(&self, incoming: &[ProviderSpec]) -> Result<(), String> {
        let (stored, _) = self.providers();
        let mut seen: BTreeMap<String, (String, String)> = BTreeMap::new(); // env -> (host, mapping)
        let incoming_names: Vec<&str> = incoming.iter().map(|s| s.name.as_str()).collect();
        let others = stored.values().filter(|s| !incoming_names.contains(&s.name.as_str()));
        for spec in others.chain(incoming.iter()) {
            let (Some(env), Some(host)) = (spec.key.env.as_deref().filter(|e| !e.is_empty()), host_of(&spec.base_url)) else { continue };
            if let Some((h, other)) = seen.get(env) {
                if *h != host {
                    return Err(format!(
                        "the environment variable {env} already holds the key for {h} (mapping `{other}`), so it can't also be used for {host}; leave the mapping's key variable empty and enter the key on each connection, or name another variable"
                    ));
                }
            }
            seen.insert(env.to_owned(), (host, spec.name.clone()));
        }
        for spec in incoming {
            let (Some(old), Some(env)) = (stored.get(&spec.name), spec.key.env.as_deref().filter(|e| !e.is_empty())) else { continue };
            let (old_host, new_host) = (host_of(&old.base_url), host_of(&spec.base_url));
            if old.key.env.as_deref() == Some(env) && old_host != new_host {
                return Err(format!(
                    "the key in {env} was for {}; to point `{}` at {}, leave its key variable empty and enter the key on each connection, or name another variable",
                    old_host.unwrap_or_default(),
                    spec.name,
                    new_host.unwrap_or_default()
                ));
            }
        }
        Ok(())
    }

    /// Before a mapping's address changes: a saved key that was bound to the mapping's own
    /// host (a record without `key_host`) stays bound to the old host, so the key is not sent
    /// to the new one. The connection then shows that it needs its key again.
    fn keep_keys_on_their_host(&self, spec: &ProviderSpec) -> Result<(), String> {
        let Some(old) = self.provider(&spec.name) else { return Ok(()) };
        let Some(old_host) = host_of(&old.base_url) else { return Ok(()) };
        if host_of(&spec.base_url).as_deref() == Some(old_host.as_str()) {
            return Ok(());
        }
        for (name, mut body) in self.store.list(store::CONNECTION)? {
            if body.get("provider").and_then(Value::as_str) == Some(spec.name.as_str()) && body.get(KEY_FIELD).is_some() && body.get(KEY_HOST_FIELD).is_none() {
                body[KEY_HOST_FIELD] = json!(old_host);
                self.store.put(store::CONNECTION, &name, &body)?;
            }
        }
        Ok(())
    }

    /// Removes a provider mapping that no connection uses.
    pub fn delete_provider(&self, name: &str) -> Result<(), String> {
        let users: Vec<String> = self.connections().into_iter().filter(|c| c.provider == name).map(|c| c.name).collect();
        if !users.is_empty() {
            return Err(format!("`{name}` is used by {}; change or delete those connections first", users.join(", ")));
        }
        if self.store.delete(store::PROVIDER, name)? {
            Ok(())
        } else {
            Err(format!("there is no provider mapping named `{name}`"))
        }
    }

    // ---- connections ----

    pub fn connections(&self) -> Vec<ConnectionConfig> {
        let mut out: Vec<ConnectionConfig> = self
            .store
            .list(store::CONNECTION)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(name, v)| serde_json::from_value::<ConnectionConfig>(v).ok().filter(|c| c.name == name))
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// A connection by name; `""` is the default one (the one marked default,
    /// or the only one there is).
    pub fn get(&self, name: &str) -> Option<ConnectionConfig> {
        let all = self.connections();
        if name.is_empty() {
            if let Some(c) = all.iter().find(|c| c.default) {
                return Some(c.clone());
            }
            return if all.len() == 1 { all.into_iter().next() } else { None };
        }
        all.into_iter().find(|c| c.name == name)
    }

    /// Adds provider mappings and connections from JSON, all or nothing. Takes
    /// the database's configuration file (`{"format": "eztrading-config",
    /// "configs": [{"kind", "name", "body"}], "secrets": {...}}`, kinds
    /// `inference_provider` and `inference_connection`), one record, a list,
    /// or `{"providers": [...], "connections": [...]}` with bare bodies. A bare
    /// body with `provider` and `model` is a connection; anything else is a
    /// mapping.
    ///
    /// A connection refers to its key as `{"$secret": "inference/<name>/api_key"}`.
    /// A file may give that key's value as text under `secrets`; reading
    /// values from the environment or a file is left to the database tool
    /// (`ezt-db import`), so this server never reads them on a request's word.
    pub fn import(&self, doc: &Value) -> Result<Imported, String> {
        let mut mappings: Vec<Value> = vec![];
        let mut conns: Vec<Value> = vec![];
        let mut secrets: Vec<(String, String)> = vec![];
        let mut add_record = |v: &Value| -> Result<(), String> {
            let o = v.as_object().ok_or("each record must be a JSON object")?;
            if let Some(kind) = o.get("kind") {
                let name = o.get("name").and_then(Value::as_str).ok_or("a record needs a `name`")?;
                let body = o.get("body").ok_or_else(|| format!("record `{name}` has no `body`"))?;
                if body.get("name").and_then(Value::as_str) != Some(name) {
                    return Err(format!("record `{name}`: its body's `name` must be `{name}`"));
                }
                match kind.as_str() {
                    Some(store::PROVIDER) => mappings.push(body.clone()),
                    Some(store::CONNECTION) => conns.push(body.clone()),
                    _ => return Err(format!("record `{name}`: kind {kind} is not an AI record (expected `{}` or `{}`)", store::PROVIDER, store::CONNECTION)),
                }
            } else if o.contains_key("provider") && o.contains_key("model") {
                conns.push(v.clone());
            } else {
                mappings.push(v.clone());
            }
            Ok(())
        };
        match doc {
            Value::Array(items) => items.iter().try_for_each(&mut add_record)?,
            Value::Object(o) if o.contains_key("format") || o.contains_key("configs") => {
                if let Some(f) = o.get("format").filter(|f| f.as_str() != Some(CONFIG_FILE_FORMAT)) {
                    return Err(format!("unknown file format {f}; expected \"{CONFIG_FILE_FORMAT}\""));
                }
                if o.get("version").and_then(Value::as_i64).is_some_and(|v| v > 1) {
                    return Err("this file is a newer version than this Studio reads (1)".into());
                }
                match o.get("configs") {
                    Some(Value::Array(a)) => a.iter().try_for_each(&mut add_record)?,
                    None => {}
                    Some(_) => return Err("`configs` must be a list".into()),
                }
                match o.get("secrets") {
                    None | Some(Value::Array(_)) => {} // an export's list of names
                    Some(Value::Object(m)) => {
                        for (name, v) in m {
                            match v {
                                Value::String(t) if !t.trim().is_empty() && t.len() <= 4096 && !t.chars().any(char::is_control) => secrets.push((name.clone(), t.trim().to_owned())),
                                Value::String(_) => return Err(format!("secret `{name}` is not a valid key")),
                                _ => return Err(format!("secret `{name}`: give the key as text here, or import the file with `ezt-db import` to read keys from the environment or a file")),
                            }
                        }
                    }
                    Some(_) => return Err("`secrets` must be an object".into()),
                }
            }
            Value::Object(o) if o.contains_key("providers") || o.contains_key("connections") => {
                for (k, v) in o {
                    match (k.as_str(), v) {
                        ("providers", Value::Array(a)) => mappings.extend(a.iter().cloned()),
                        ("connections", Value::Array(a)) => conns.extend(a.iter().cloned()),
                        ("providers" | "connections", _) => return Err(format!("`{k}` must be a list")),
                        _ => return Err(format!("unknown field `{k}`; expected `providers` and `connections`")),
                    }
                }
            }
            Value::Object(_) => add_record(doc)?,
            _ => return Err("expected a JSON object or a list".into()),
        }
        if mappings.len() + conns.len() > MAX_IMPORT_RECORDS {
            return Err(format!("one import may hold at most {MAX_IMPORT_RECORDS} records"));
        }
        let mut specs = BTreeMap::new();
        for (i, m) in mappings.iter().enumerate() {
            check_provider_body(m).map_err(|e| format!("provider #{}: {e}", i + 1))?;
            let spec = ProviderSpec::parse(&m.to_string())?;
            specs.insert(spec.name.clone(), (spec, m));
        }
        let mut parsed = vec![];
        for (i, v) in conns.iter().enumerate() {
            let label = v.get("name").and_then(Value::as_str).map_or_else(|| format!("#{}", i + 1), |n| format!("`{n}`"));
            check_connection_body(v).map_err(|e| format!("connection {label}: {e}"))?;
            let c: ConnectionConfig = serde_json::from_value(v.clone()).map_err(|e| format!("connection {label}: {e}"))?;
            let spec = match specs.get(&c.provider) {
                Some((s, _)) => s.clone(),
                None => self.provider(&c.provider).ok_or_else(|| format!("connection {label}: there is no provider mapping named `{}`", c.provider))?,
            };
            spec.field_values(&c.params).map_err(|e| format!("connection {label}: {e}"))?;
            parsed.push((c, v));
        }
        if parsed.iter().filter(|(c, _)| c.default).count() > 1 {
            return Err("only one connection can be the default".into());
        }
        for (name, _) in &secrets {
            if !parsed.iter().any(|(c, v)| key_secret_name(&c.name) == *name && v.get(KEY_FIELD).is_some()) {
                return Err(format!("secret `{name}` is not the key of a connection in this file"));
            }
        }
        let incoming: Vec<ProviderSpec> = specs.values().map(|(s, _)| s.clone()).collect();
        self.check_key_env_hosts(&incoming)?;
        let mut out = Imported::default();
        for (name, (spec, raw)) in &specs {
            self.keep_keys_on_their_host(spec)?;
            self.store.put(store::PROVIDER, name, raw)?;
            out.providers.push(name.clone());
        }
        for (name, value) in &secrets {
            self.secrets.put(name, value)?;
        }
        if parsed.iter().any(|(c, _)| c.default) {
            for (name, mut other) in self.store.list(store::CONNECTION)?.into_iter().filter(|(_, v)| v["default"] == json!(true)) {
                other["default"] = json!(false);
                self.store.put(store::CONNECTION, &name, &other)?;
            }
        }
        for (c, body) in &parsed {
            self.store.put(store::CONNECTION, &c.name, body)?;
            if body.get(KEY_FIELD).is_none() {
                self.secrets.delete(&key_secret_name(&c.name));
            }
            out.connections.push(c.name.clone());
        }
        out.secrets = secrets.into_iter().map(|(n, _)| n).collect();
        Ok(out)
    }

    /// Every AI record as the database's configuration file. Keys appear only
    /// by name: the file can be shared or checked in.
    pub fn export(&self) -> Result<Value, String> {
        let mut configs = vec![];
        let mut names = vec![];
        for kind in [store::PROVIDER, store::CONNECTION] {
            for (name, body) in self.store.list(kind)? {
                if let Some(n) = body.get(KEY_FIELD).and_then(secret_ref) {
                    names.push(json!({ "name": n, "stored": self.secrets.get(n).is_some() }));
                }
                configs.push(json!({ "kind": kind, "name": name, "body": body }));
            }
        }
        Ok(json!({ "format": CONFIG_FILE_FORMAT, "version": 1, "configs": configs, "secrets": names }))
    }

    pub(crate) fn effective_base(&self, c: &ConnectionConfig, spec: &ProviderSpec) -> String {
        c.base_url.clone().filter(|u| !u.trim().is_empty()).unwrap_or_else(|| spec.base_url.clone())
    }

    pub fn validate(&self, c: &ConnectionConfig) -> Result<ProviderSpec, String> {
        let spec = self.provider(&c.provider).ok_or_else(|| format!("there is no provider mapping named `{}`", c.provider))?;
        self.check(c, &spec)?;
        Ok(spec)
    }

    fn check(&self, c: &ConnectionConfig, spec: &ProviderSpec) -> Result<(), String> {
        check_fields(c)?;
        spec.field_values(&c.params).map(|_| ())
    }

    /// Saves a connection. `api_key` replaces the saved key; `clear_key`
    /// removes it. If the connection now talks to another host, a saved key
    /// for the old host is removed unless a new one is given.
    pub fn save(&self, c: &ConnectionConfig, api_key: Option<&str>, clear_key: bool) -> Result<(), String> {
        let spec = self.validate(c)?;
        let host = host_of(&self.effective_base(c, &spec)).ok_or("the base URL has no host")?;
        let old = self.record(&c.name);
        let secret = key_secret_name(&c.name);
        let new_key = api_key.map(str::trim).filter(|k| !k.is_empty());
        // Which host the stored key (if any) is bound to, after this save.
        let key_host = match (new_key, &old) {
            (Some(_), _) => Some(host.clone()),
            (None, _) if clear_key => None,
            (None, Some(o)) if o.get(KEY_FIELD).is_some() => {
                let bound = o.get(KEY_HOST_FIELD).and_then(Value::as_str).map(str::to_owned).or_else(|| host_of(&spec.base_url));
                bound.filter(|b| *b == host)
            }
            _ => None,
        };
        if let Some(k) = new_key {
            self.secrets.put(&secret, k)?;
        }
        let mut body = serde_json::to_value(c).map_err(|e| e.to_string())?;
        if let Some(h) = &key_host {
            body[KEY_FIELD] = json!({ "$secret": secret });
            body[KEY_HOST_FIELD] = json!(h);
        }
        if c.default {
            for (name, mut other) in self.store.list(store::CONNECTION)?.into_iter().filter(|(n, v)| *n != c.name && v["default"] == json!(true)) {
                other["default"] = json!(false);
                self.store.put(store::CONNECTION, &name, &other)?;
            }
        }
        self.store.put(store::CONNECTION, &c.name, &body)?;
        if key_host.is_none() {
            // Cleared, or the connection now talks to another host: the key is not kept.
            self.secrets.delete(&secret);
        }
        Ok(())
    }

    /// Removes every connection with its saved key, then every provider mapping. Returns how
    /// many records went.
    pub fn clear(&self) -> Result<usize, String> {
        let mut n = 0;
        for (name, _) in self.store.list(store::CONNECTION)? {
            if self.store.delete(store::CONNECTION, &name)? {
                n += 1;
            }
            self.secrets.delete(&key_secret_name(&name));
            self.usage.lock().unwrap().remove(&name);
        }
        for (name, _) in self.store.list(store::PROVIDER)? {
            if self.store.delete(store::PROVIDER, &name)? {
                n += 1;
            }
        }
        Ok(n)
    }

    /// Whether the records are kept in the platform database rather than workspace files.
    pub fn in_database(&self) -> bool {
        self.store.describe().starts_with("the database")
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        if !valid_name(name) {
            return Err("not a valid name".into());
        }
        if !self.store.delete(store::CONNECTION, name)? {
            return Err(format!("there is no AI connection named `{name}`"));
        }
        self.secrets.delete(&key_secret_name(name));
        self.usage.lock().unwrap().remove(name);
        Ok(())
    }

    /// The key to send, and where it came from (`saved`, `environment`).
    /// A stored key goes only to the host its record names (`key_host`), or,
    /// if it names none, to the mapping's own host.
    pub(crate) fn key_for(&self, c: &ConnectionConfig, spec: &ProviderSpec) -> Option<(String, &'static str)> {
        let host = host_of(&self.effective_base(c, spec))?;
        let own = host_of(&spec.base_url)?;
        if let Some(rec) = self.record(&c.name) {
            if let Some(name) = rec.get(KEY_FIELD).and_then(secret_ref) {
                let bound = rec.get(KEY_HOST_FIELD).and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| own.clone());
                if bound == host && name == key_secret_name(&c.name) {
                    if let Some(k) = self.secrets.get(name).filter(|k| !k.trim().is_empty()) {
                        return Some((k, "saved"));
                    }
                }
            }
        }
        let env = spec.key.env.as_deref()?;
        if own != host {
            return None;
        }
        (self.env)(env).filter(|k| !k.trim().is_empty()).map(|k| (k, "environment"))
    }

    pub(crate) fn usage_of(&self, name: &str) -> Arc<Mutex<Usage>> {
        self.usage.lock().unwrap().entry(name.to_owned()).or_default().clone()
    }

    /// A connection as the settings page shows it: never the key, only
    /// whether there is one.
    pub fn view(&self, c: &ConnectionConfig) -> Value {
        let spec = self.validate(c);
        let (key_source, problem) = match &spec {
            Ok(s) => match self.key_for(c, s) {
                Some((_, src)) => (src, None),
                None if s.key.required => ("none", Some("needs an API key".to_owned())),
                None => ("none", None),
            },
            Err(e) => ("none", Some(e.clone())),
        };
        let usage = self.usage_of(&c.name).lock().unwrap().clone();
        json!({
            "config": c,
            "key_source": key_source,
            "key_env": spec.as_ref().ok().and_then(|s| s.key.env.clone()),
            "host": spec.as_ref().ok().and_then(|s| host_of(&self.effective_base(c, s))),
            "ready": problem.is_none(),
            "problem": problem,
            "usage": usage,
        })
    }

    /// Asks a connection (`""` for the default one), within its limits.
    pub fn complete(&self, name: &str, prompt: &Prompt) -> Result<Answer, AiError> {
        let c = self.get(name).ok_or_else(|| AiError::NoConnection(name.to_owned()))?;
        let fake = self.fakes.lock().unwrap().get(&c.name).cloned();
        let model: Arc<dyn Model> = match fake {
            Some(m) => m,
            None => {
                let spec = self.validate(&c).map_err(|e| AiError::Off(format!("AI connection `{}` cannot be used: {e}", c.name)))?;
                let key = self.key_for(&c, &spec).map(|(k, _)| k);
                if spec.key.required && key.is_none() {
                    return Err(AiError::NoKey(c.name.clone()));
                }
                let params = spec.field_values(&c.params).unwrap_or_default();
                Arc::new(HttpModel {
                    base_url: self.effective_base(&c, &spec),
                    spec,
                    model: c.model.clone(),
                    system: c.system.clone(),
                    max_tokens: c.max_tokens,
                    temperature: c.temperature,
                    timeout: Duration::from_secs(c.timeout_secs.clamp(1, MAX_TIMEOUT_SECS)),
                    params,
                    key,
                })
            }
        };
        let usage = self.usage_of(&c.name);
        let chars = c.system.chars().count() + prompt.system.chars().count() + prompt.prompt.chars().count();
        usage.lock().unwrap().admit(&c.limits, chars, (self.clock)()).map_err(AiError::Limit)?;
        let result = model.complete(prompt);
        usage.lock().unwrap().record(&c.limits, result.as_ref().map(|a| (a.input_tokens, a.output_tokens)).map_err(|e| e.to_string()));
        result
    }

    /// The settings section for AI connections, in the form a settings page
    /// registers from JSON: one connection type ("backend") per provider
    /// mapping, with the fields every connection shares. A connection's
    /// values, as one JSON object with the mapping under `provider`,
    /// deserialize into [`ConnectionConfig`] (the API key aside).
    pub fn schema(&self) -> Value {
        let backends: Vec<Value> = self
            .providers()
            .0
            .values()
            .map(|p| {
                let mut key = json!({"key": "api_key", "label": "API key", "kind": "secret", "required": p.key.required,
                    "help": "Kept on this server only, never shown again, and sent only to the address it was saved for."});
                if let Some(env) = p.key.env.as_deref().filter(|e| !e.is_empty()) {
                    key["env"] = json!(env);
                }
                json!({"name": p.name, "label": p.name, "help": format!("{} ({})", p.description, p.base_url), "fields": [key], "params": p.field_forms()})
            })
            .collect();
        let d = Limits::default();
        json!({
            "section": "inference",
            "title": "AI / inference",
            "help": "Connections that strategies can ask for a judgment (AI.ask, AI.choose, ...). Any HTTP inference API works once a provider mapping describes it; import mappings as JSON (examples in examples/inference-providers/).",
            "key": "provider",
            "multiple": true,
            "backends": backends,
            "common": [
                {"key": "model", "label": "Model", "kind": "text", "required": true, "help": "The provider's id of the model."},
                {"key": "base_url", "label": "Server address", "kind": "url", "help": "Leave empty for the provider's own server. https://, or http:// to this machine or a private network."},
                {"key": "description", "label": "Description", "kind": "text"},
                {"key": "system", "label": "Instructions", "kind": "text", "help": "Sent with every call on this connection."},
                {"key": "max_tokens", "label": "Longest answer (tokens)", "kind": "integer", "default": d_max_tokens(), "min": 1, "max": 100000},
                {"key": "temperature", "label": "Temperature", "kind": "number", "default": 0.0, "min": 0.0, "max": 2.0},
                {"key": "timeout_secs", "label": "Timeout (seconds)", "kind": "integer", "default": d_timeout(), "min": 1, "max": MAX_TIMEOUT_SECS},
                {"key": "calls_per_minute", "label": "Calls per minute", "kind": "integer", "default": d.calls_per_minute, "min": 1, "max": 100000},
                {"key": "calls_per_day", "label": "Calls per day", "kind": "integer", "default": d.calls_per_day, "min": 1, "max": 10000000},
                {"key": "max_prompt_chars", "label": "Longest question (characters)", "kind": "integer", "default": d.max_prompt_chars, "min": 100, "max": 1000000},
                {"key": "input_cost_per_mtok", "label": "Price per million input tokens", "kind": "number", "min": 0.0},
                {"key": "output_cost_per_mtok", "label": "Price per million output tokens", "kind": "number", "min": 0.0},
                {"key": "max_cost_per_day", "label": "Most to spend per day", "kind": "number", "min": 0.0, "help": "Needs both prices."},
                {"key": "default", "label": "Default connection", "kind": "bool", "default": false, "help": "Used when a strategy names no connection."}
            ],
            "actions": [{"id": "test_connection", "label": "Test connection"}]
        })
    }

    /// Asks one short question through a connection that may not be saved yet
    /// (a settings page's Test button). `api_key` overrides the saved key.
    /// Not counted toward the connection's limits.
    pub fn try_config(&self, c: &ConnectionConfig, api_key: Option<&str>, prompt: &Prompt) -> Result<Answer, AiError> {
        if let Some(m) = self.fakes.lock().unwrap().get(&c.name).cloned() {
            return m.complete(prompt);
        }
        let spec = self.validate(c).map_err(AiError::Off)?;
        let key = match api_key.filter(|k| !k.trim().is_empty()) {
            Some(k) => Some(k.trim().to_owned()),
            None => self.key_for(c, &spec).map(|(k, _)| k),
        };
        if spec.key.required && key.is_none() {
            return Err(AiError::NoKey(c.name.clone()));
        }
        let params = spec.field_values(&c.params).unwrap_or_default();
        let model = HttpModel {
            base_url: self.effective_base(c, &spec),
            spec,
            model: c.model.clone(),
            system: c.system.clone(),
            max_tokens: c.max_tokens,
            temperature: c.temperature,
            timeout: Duration::from_secs(c.timeout_secs.clamp(1, MAX_TIMEOUT_SECS)),
            params,
            key,
        };
        model.complete(prompt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::stand_in;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn conn(name: &str, provider: &str, base_url: Option<&str>) -> ConnectionConfig {
        ConnectionConfig {
            name: name.into(),
            provider: provider.into(),
            description: String::new(),
            base_url: base_url.map(str::to_owned),
            model: "m".into(),
            system: String::new(),
            max_tokens: 20,
            temperature: 0.0,
            timeout_secs: 5,
            limits: Limits::default(),
            default: false,
            params: Map::new(),
        }
    }

    fn env_with(k: &'static str, v: &'static str) -> EnvFn {
        Arc::new(move |n| (n == k).then(|| v.to_owned()))
    }

    /// A registry in `dir` with the example mappings imported.
    fn with_examples(dir: &Path, env: EnvFn) -> Registry {
        let reg = Registry::in_workspace(dir, env);
        for (_, text) in crate::EXAMPLE_FILES {
            reg.import(&serde_json::from_str(text).unwrap()).unwrap();
        }
        reg
    }

    #[test]
    fn keys_are_write_only_and_bound_to_their_host() {
        let dir = tempfile::tempdir().unwrap();
        let reg = with_examples(dir.path(), env_with("X", "y"));
        let (url, rx) = stand_in(200, r#"{"choices":[{"message":{"content":"ok"}}]}"#, Duration::ZERO);
        let mut c = conn("gpt", "openai-chat", Some(&url));
        reg.save(&c, Some("sk-secret-1"), false).unwrap();
        let v = reg.view(&c);
        assert_eq!(v["key_source"], "saved");
        assert!(!v.to_string().contains("sk-secret-1"), "{v}");
        assert!(!std::fs::read_to_string(dir.path().join(".config-store/inference_connection/gpt.json")).unwrap().contains("sk-secret"));
        assert_eq!(std::fs::read_to_string(dir.path().join(".secrets/.gitignore")).unwrap(), "*\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(".secrets/inference--gpt--api_key.json")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(reg.complete("gpt", &Prompt { system: String::new(), prompt: "hi".into() }).unwrap().text, "ok");
        assert!(rx.recv().unwrap().0.contains("authorization: Bearer sk-secret-1"));

        // Pointing the connection elsewhere drops the key instead of sending it there.
        c.base_url = Some("http://127.0.0.1:1".into());
        reg.save(&c, None, false).unwrap();
        assert_eq!(reg.view(&c)["key_source"], "none");
        assert!(!dir.path().join(".secrets/inference--gpt--api_key.json").exists());
        assert!(reg.record("gpt").unwrap().get(KEY_FIELD).is_none());
    }

    #[test]
    fn environment_keys_only_go_to_the_mappings_own_host() {
        let dir = tempfile::tempdir().unwrap();
        let reg = with_examples(dir.path(), env_with("ANTHROPIC_API_KEY", "env-key"));
        let own = conn("a", "anthropic", None);
        reg.save(&own, None, false).unwrap();
        assert_eq!(reg.view(&own)["key_source"], "environment");
        let (url, _rx) = stand_in(200, "{}", Duration::ZERO);
        let other = conn("b", "anthropic", Some(&url));
        reg.save(&other, None, false).unwrap();
        assert_eq!(reg.view(&other)["key_source"], "none");
        assert_eq!(reg.complete("b", &Prompt::default()).unwrap_err(), AiError::NoKey("b".into()));
    }

    #[test]
    fn default_connection_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let reg = with_examples(dir.path(), Arc::new(|_| None));
        assert_eq!(reg.complete("", &Prompt::default()).unwrap_err(), AiError::NoConnection(String::new()));
        reg.save(&conn("one", "ollama", None), None, false).unwrap();
        assert_eq!(reg.get("").unwrap().name, "one");
        reg.save(&conn("two", "ollama", None), None, false).unwrap();
        assert!(reg.get("").is_none());
        reg.save(&ConnectionConfig { default: true, ..conn("two", "ollama", None) }, None, false).unwrap();
        reg.save(&ConnectionConfig { default: true, ..conn("one", "ollama", None) }, None, false).unwrap();
        assert_eq!(reg.get("").unwrap().name, "one");
        assert!(!reg.get("two").unwrap().default);

        assert!(reg.save(&conn("../x", "ollama", None), None, false).is_err());
        assert!(reg.save(&conn("x", "nope", None), None, false).unwrap_err().contains("no provider"));
        assert!(reg.save(&conn("x", "ollama", Some("http://example.com")), None, false).is_err());
        assert!(reg.save(&ConnectionConfig { timeout_secs: 999, ..conn("x", "ollama", None) }, None, false).is_err());
        reg.delete("two").unwrap();
        assert!(reg.get("two").is_none());
    }

    #[test]
    fn nothing_is_built_in_and_json_imports_providers_and_connections() {
        let reg = Registry::in_memory(Arc::new(|_| None));
        assert!(reg.providers().0.is_empty() && reg.schema()["backends"].as_array().unwrap().is_empty());
        assert!(reg.save(&conn("x", "ollama", None), None, false).unwrap_err().contains("no provider"));

        let mapping = json!({"name":"my-llm","base_url":"http://10.0.0.5:9000","path":"/gen","body":{"q":"{{prompt}}"},"response":{"text":"out"}});
        let doc = json!({
            "providers": [mapping, crate::example_mapping("anthropic")],
            "connections": [{"name": "local", "provider": "my-llm", "model": "m1", "default": true}]
        });
        let got = reg.import(&doc).unwrap();
        assert_eq!(got.providers, vec!["anthropic", "my-llm"]);
        assert_eq!(got.connections, vec!["local"]);
        assert_eq!(reg.get("").unwrap().name, "local");
        assert!(reg.schema()["backends"].as_array().unwrap().iter().any(|v| v["name"] == "my-llm"));
        assert_eq!(reg.provider_record("my-llm").unwrap()["path"], "/gen");

        // One record alone, or a list, works too.
        reg.import(&json!({"name": "second", "provider": "my-llm", "model": "m2"})).unwrap();
        assert!(reg.get("second").is_some());

        // Nothing is saved when any record is bad, and keys are never imported.
        let bad = json!([{"name":"ok-one","base_url":"https://a.example","path":"/x","body":{"p":"{{prompt}}"},"response":{"text":"a"}},
                         {"name": "c", "provider": "nope", "model": "m"}]);
        assert!(reg.import(&bad).unwrap_err().contains("no provider mapping named `nope`"));
        assert!(reg.provider("ok-one").is_none());
        let keyed = json!({"name": "k", "provider": "my-llm", "model": "m", "api_key": "sk-1"});
        assert!(reg.import(&keyed).unwrap_err().contains("keys are never stored in a record"));
        assert!(reg.import(&json!({"providers": "x"})).is_err());

        // The database's file format, with a key given as text.
        let file = json!({
            "format": "eztrading-config", "version": 1,
            "configs": [{"kind": "inference_connection", "name": "third",
                         "body": {"name": "third", "provider": "anthropic", "model": "m3", "api_key": {"$secret": "inference/third/api_key"}}}],
            "secrets": {"inference/third/api_key": "sk-imported"}
        });
        let got = reg.import(&file).unwrap();
        assert_eq!((got.connections.clone(), got.secrets.clone()), (vec!["third".to_owned()], vec!["inference/third/api_key".to_owned()]));
        assert_eq!(reg.view(&reg.get("third").unwrap())["key_source"], "saved");
        let out = reg.export().unwrap();
        assert!(!out.to_string().contains("sk-imported"), "{out}");
        assert_eq!(out["secrets"], json!([{"name": "inference/third/api_key", "stored": true}]));
        // ...and exported again, it imports as is.
        reg.import(&out).unwrap();
        assert_eq!(reg.view(&reg.get("third").unwrap())["key_source"], "saved");
        // Keys from the environment or a file are left to the database tool; stray secrets are refused.
        let env = json!({"format": "eztrading-config", "configs": file["configs"].clone(), "secrets": {"inference/third/api_key": {"env": "HOME"}}});
        assert!(reg.import(&env).unwrap_err().contains("ezt-db import"));
        let stray = json!({"format": "eztrading-config", "configs": [], "secrets": {"data/x/api_key": "k"}});
        assert!(reg.import(&stray).unwrap_err().contains("not the key of a connection"));
        let other_kind = json!({"kind": "broker", "name": "x", "body": {"name": "x"}});
        assert!(reg.import(&other_kind).unwrap_err().contains("not an AI record"));
        reg.delete("third").unwrap();

        // A mapping in use cannot be removed.
        assert!(reg.delete_provider("my-llm").unwrap_err().contains("local"));
        reg.delete("local").unwrap();
        reg.delete("second").unwrap();
        reg.delete_provider("my-llm").unwrap();
        assert!(reg.provider("my-llm").is_none());
    }

    #[test]
    fn an_imported_key_without_a_host_only_goes_to_the_mappings_own_host() {
        let reg = Registry::in_memory(Arc::new(|_| None));
        let (url, _rx) = stand_in(200, "{}", Duration::ZERO);
        let mapping = crate::example_mapping("anthropic");
        let conn = |base: Option<&str>| {
            let mut b = json!({"name": "c", "provider": "anthropic", "model": "m", "api_key": {"$secret": "inference/c/api_key"}});
            if let Some(u) = base {
                b["base_url"] = json!(u);
            }
            b
        };
        let file = |c: Value| json!({"format": "eztrading-config", "configs": [{"kind": "inference_provider", "name": "anthropic", "body": mapping}, {"kind": "inference_connection", "name": "c", "body": c}], "secrets": {"inference/c/api_key": "k"}});
        reg.import(&file(conn(None))).unwrap();
        assert_eq!(reg.view(&reg.get("c").unwrap())["key_source"], "saved");
        reg.import(&file(conn(Some(&url)))).unwrap();
        assert_eq!(reg.view(&reg.get("c").unwrap())["key_source"], "none");
        let mut bound = conn(Some(&url));
        bound["key_host"] = json!(host_of(&url).unwrap());
        reg.import(&file(bound)).unwrap();
        assert_eq!(reg.view(&reg.get("c").unwrap())["key_source"], "saved");
    }

    #[test]
    fn editing_a_mapping_never_moves_a_key_to_another_host() {
        let reg = Registry::in_memory(env_with("OPENAI_API_KEY", "env-key"));
        let openai = crate::example_mapping("openai-chat");
        // A key imported without a host is bound to the mapping's own host.
        reg.import(&json!({"format": "eztrading-config", "configs": [
            {"kind": "inference_provider", "name": "openai-chat", "body": openai},
            {"kind": "inference_connection", "name": "c", "body": {"name": "c", "provider": "openai-chat", "model": "m", "api_key": {"$secret": "inference/c/api_key"}}}],
            "secrets": {"inference/c/api_key": "sk-for-openai"}})).unwrap();
        assert_eq!(reg.view(&reg.get("c").unwrap())["key_source"], "saved");
        let (url, rx) = stand_in(200, r#"{"choices":[{"message":{"content":"ok"}}]}"#, Duration::ZERO);

        // The environment's key can't follow the mapping to another address...
        let mut moved = openai.clone();
        moved["base_url"] = json!(url);
        assert!(reg.save_provider(&moved).unwrap_err().contains("OPENAI_API_KEY"));
        // ...nor be shared with a copy of the mapping that talks to another server.
        let mut copy = moved.clone();
        copy["name"] = json!("deepseek");
        assert!(reg.save_provider(&copy).unwrap_err().contains("OPENAI_API_KEY"));
        let mut imported = copy.clone();
        imported["name"] = json!("other");
        assert!(reg.import(&json!({"providers": [imported]})).unwrap_err().contains("OPENAI_API_KEY"));
        assert!(reg.provider("deepseek").is_none() && reg.provider("other").is_none());

        // Without the variable the copy is fine, and a key entered for it goes only there.
        copy["key"] = json!({"required": true});
        reg.save_provider(&copy).unwrap();
        let ds = conn("ds", "deepseek", None);
        reg.save(&ds, Some("sk-for-deepseek"), false).unwrap();
        assert_eq!(reg.view(&ds)["key_source"], "saved");
        assert_eq!(reg.complete("ds", &Prompt { system: String::new(), prompt: "hi".into() }).unwrap().text, "ok");
        assert!(rx.recv().unwrap().0.contains("authorization: Bearer sk-for-deepseek"));

        // Moving the mapping itself keeps the saved key on the old host: it needs entering again.
        moved["key"] = json!({"required": false});
        reg.save_provider(&moved).unwrap();
        assert_eq!(reg.record("c").unwrap()[KEY_HOST_FIELD], "api.openai.com");
        assert_eq!(reg.view(&reg.get("c").unwrap())["key_source"], "none");
        // Back on its own host, the key is used again.
        reg.save_provider(&openai).unwrap();
        assert_eq!(reg.view(&reg.get("c").unwrap())["key_source"], "saved");
    }

    #[test]
    fn the_deepseek_example_imports_without_a_key_and_sends_its_fields() {
        let reg = Registry::in_memory(env_with("X", "y"));
        let doc: Value = serde_json::from_str(crate::DEEPSEEK_EXAMPLE).unwrap();
        let imp = reg.import(&doc).unwrap();
        assert_eq!((imp.providers, imp.connections), (vec!["deepseek".to_string()], vec!["DeepSeek".to_string()]));
        // Imported without a key: it is not ready until one is entered in Settings.
        let c = reg.get("DeepSeek").unwrap();
        let v = reg.view(&c);
        assert_eq!((v["key_source"].as_str(), v["ready"].as_bool(), v["problem"].as_str()), (Some("none"), Some(false), Some("needs an API key")));
        assert_eq!(reg.complete("DeepSeek", &Prompt::default()).unwrap_err(), AiError::NoKey("DeepSeek".into()));
        // The settings page gets the mapping's own fields for the connection form.
        let schema = reg.schema();
        let ds = schema["backends"].as_array().unwrap().iter().find(|b| b["name"] == "deepseek").unwrap();
        assert_eq!(ds["params"][0]["key"], "thinking");
        assert_eq!(ds["params"][1]["options"], json!(["", "low", "high", "max"]));

        // A key entered in Settings (here for a stand-in server): thinking off, no effort sent.
        let (url, rx) = stand_in(200, r#"{"choices":[{"message":{"content":"ok"}}]}"#, Duration::ZERO);
        let mut c = ConnectionConfig { base_url: Some(url), ..c };
        reg.save(&c, Some("sk-ds"), false).unwrap();
        assert_eq!(reg.view(&c)["key_source"], "saved");
        assert_eq!(reg.complete("DeepSeek", &Prompt { system: String::new(), prompt: "hi".into() }).unwrap().text, "ok");
        let (head, body) = rx.recv().unwrap();
        assert!(head.contains("authorization: Bearer sk-ds"));
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!((body["model"].as_str(), &body["thinking"]), (Some("deepseek-flash"), &json!({"type": "disabled"})));
        assert!(body.get("reasoning_effort").is_none(), "{body}");

        // Values chosen in the form are checked against the mapping and sent.
        c.params = json!({"thinking": "maybe"}).as_object().unwrap().clone();
        assert!(reg.save(&c, None, false).unwrap_err().contains("one of: disabled, enabled"));
        c.params = json!({"thinking": "enabled", "reasoning_effort": "high"}).as_object().unwrap().clone();
        reg.save(&c, None, false).unwrap();
        assert_eq!(reg.record("DeepSeek").unwrap()["params"], json!({"thinking": "enabled", "reasoning_effort": "high"}));
        let (url2, rx2) = stand_in(200, r#"{"choices":[{"message":{"content":"ok"}}]}"#, Duration::ZERO);
        c.base_url = Some(url2);
        reg.save(&c, Some("sk-ds"), false).unwrap();
        reg.complete("DeepSeek", &Prompt { system: String::new(), prompt: "hi".into() }).unwrap();
        let body: Value = serde_json::from_str(&rx2.recv().unwrap().1).unwrap();
        assert_eq!((&body["thinking"], body["reasoning_effort"].as_str()), (&json!({"type": "enabled"}), Some("high")));

        // An import whose connection gives a field the mapping doesn't have changes nothing.
        let mut bad = doc.clone();
        bad["configs"][1]["body"]["params"] = json!({"nope": true});
        assert!(reg.import(&bad).unwrap_err().contains("no field `nope`"));
    }

    #[test]
    fn limits_are_enforced_per_connection() {
        struct Echo;
        impl Model for Echo {
            fn complete(&self, p: &Prompt) -> Result<Answer, AiError> {
                Ok(Answer { text: p.prompt.clone(), input_tokens: 10, output_tokens: 10 })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let now = Arc::new(AtomicU64::new(1_000_000));
        let n2 = now.clone();
        let reg = with_examples(dir.path(), Arc::new(|_| None)).with_clock(Arc::new(move || n2.load(Ordering::SeqCst)));
        let c = ConnectionConfig { limits: Limits { calls_per_minute: 2, ..Limits::default() }, ..conn("e", "ollama", None) };
        reg.save(&c, None, false).unwrap();
        reg.fake("e", Arc::new(Echo));
        let p = Prompt { system: String::new(), prompt: "x".into() };
        reg.complete("e", &p).unwrap();
        reg.complete("e", &p).unwrap();
        assert!(matches!(reg.complete("e", &p), Err(AiError::Limit(_))));
        now.fetch_add(60, Ordering::SeqCst);
        reg.complete("e", &p).unwrap();
        assert_eq!(reg.view(&c)["usage"]["calls_total"], 3);
    }
}
