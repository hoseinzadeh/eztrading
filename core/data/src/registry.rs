//! The providers the user set up: listing, importing, editing and testing them, and saving
//! where their keys come from. Everything the settings page needs. Nothing is built in;
//! records live in a [`crate::ConfigSource`] (the platform database).

use crate::barsize::BarSize;
use crate::config::{Config, IMPORT_FORMAT, KEYS, PROVIDERS};
use crate::keys::{check_record, hosts_key, KeySource, KeyStatus, Keys, SecretStore};
use crate::source::{self, Source};
use crate::spec::{valid_key_name, valid_name, Spec};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;

/// What the settings page shows for one provider. Never holds a key value.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderInfo {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs_url: Option<String>,
    /// Where requests go (after any `*_URL` override from the environment).
    pub hosts: Vec<String>,
    /// Bar sizes the API serves itself.
    pub bar_sizes: Vec<String>,
    pub history: bool,
    pub news: bool,
    /// Whether a trading calendar can be filled from it.
    pub trading_hours: bool,
    pub quotes: bool,
    pub streaming: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll_secs: Option<u64>,
    pub keys: Vec<KeyStatus>,
    /// Every key has a value and the mapping is valid.
    pub ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TestResult {
    pub ok: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_bar: Option<i64>,
}

/// Why an imported file may not name an environment variable or a file for a key: the file's
/// author, not the user, would choose what is read on the server and sent to the provider.
const NO_LOCAL_SOURCES: &str = "an imported file can't make the server read an environment variable or a file for a key; choose where the key comes from in Settings (or in [servers.datasrv.keys]), or give the value itself";

/// Checks a provider record (kind `data_provider`) before it is saved or imported.
pub fn check_mapping(body: &Value) -> Result<(), String> {
    let spec = Spec::parse(body)?;
    if !valid_name(&spec.name) {
        return Err(format!("`{}` is not a provider name", spec.name));
    }
    Ok(())
}

/// Checks a key-settings record (kind `data_provider_keys`) before it is saved or imported.
pub fn check_keys(body: &Value) -> Result<(), String> {
    check_record(body)
}

#[derive(Clone)]
pub struct Registry {
    config: Config,
    keys: Keys,
    /// Providers may only be on public `https` addresses (see [`Registry::public_only`]).
    public_only: bool,
}

impl Registry {
    /// Providers kept in `config`, keys from `keys`.
    pub fn new(config: Config, keys: Keys) -> Self {
        Self { config, keys, public_only: false }
    }

    /// For providers written by someone who must not reach this machine's own network: requests
    /// go to public `https` addresses only.
    pub fn public_only(mut self) -> Self {
        self.public_only = true;
        self
    }

    /// Providers and key settings kept in `config`, keys also from the process environment
    /// (only those the user allows, see [`Keys`]).
    pub fn with_config(config: Config) -> Self {
        Self::new(config.clone(), Keys::from_process_env().with_store(SecretStore::new(config)))
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn keys(&self) -> &Keys {
        &self.keys
    }

    /// Provider names, sorted.
    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.config.list(PROVIDERS).unwrap_or_default().into_iter().filter(|n| valid_name(n)).collect();
        v.sort();
        v
    }

    pub fn spec(&self, name: &str) -> Result<Spec, String> {
        if !valid_name(name) {
            return Err(format!("`{name}` is not a provider name"));
        }
        let v = self.config.get(PROVIDERS, name)?.ok_or_else(|| format!("no data provider called `{name}`; add one in Settings or import its mapping"))?;
        let spec = Spec::parse(&v).map_err(|e| format!("{name}: {e}"))?;
        if spec.name != name {
            return Err(format!("the provider saved as `{name}` says its name is `{}`", spec.name));
        }
        Ok(spec)
    }

    /// The saved mapping as JSON, for editing or exporting. Holds no key values.
    pub fn export(&self, name: &str) -> Result<Value, String> {
        let spec = self.spec(name)?;
        serde_json::to_value(&spec).map_err(|e| e.to_string())
    }

    pub fn info(&self, name: &str) -> ProviderInfo {
        match self.spec(name) {
            Ok(spec) => {
                let (hosts, user_hosts) = Source::hosts(&spec, &self.keys);
                let keys = self.keys.status(&spec, &hosts, &user_hosts);
                let missing: Vec<&str> = keys.iter().filter(|k| k.origin.is_none()).map(|k| k.name.as_str()).collect();
                ProviderInfo {
                    name: spec.name.clone(),
                    description: spec.description.clone(),
                    docs_url: spec.docs_url.clone(),
                    bar_sizes: spec.native_sizes().iter().map(BarSize::to_string).collect(),
                    history: !spec.history.is_empty(),
                    news: spec.news.is_some(),
                    trading_hours: spec.trading_hours.is_some(),
                    quotes: spec.quote.is_some(),
                    streaming: spec.stream.is_some(),
                    poll_secs: spec.quote.as_ref().and_then(|q| q.poll_secs),
                    ready: missing.is_empty(),
                    error: (!missing.is_empty()).then(|| format!("missing API key: {}", missing.join(", "))),
                    hosts,
                    keys,
                }
            }
            Err(e) => ProviderInfo {
                name: name.to_owned(),
                description: String::new(),
                docs_url: None,
                hosts: vec![],
                bar_sizes: vec![],
                history: false,
                news: false,
                trading_hours: false,
                quotes: false,
                streaming: false,
                poll_secs: None,
                keys: vec![],
                ready: false,
                error: Some(e),
            },
        }
    }

    pub fn list(&self) -> Vec<ProviderInfo> {
        self.names().iter().map(|n| self.info(n)).collect()
    }

    /// Validates and saves a mapping (creating or replacing the provider of that name).
    pub fn save(&self, v: &Value) -> Result<Spec, String> {
        let spec = Spec::parse(v)?;
        if !valid_name(&spec.name) {
            return Err(format!("`{}` is not a provider name", spec.name));
        }
        let v = serde_json::to_value(&spec).map_err(|e| e.to_string())?;
        self.config.put(PROVIDERS, &spec.name, &v)?;
        Ok(spec)
    }

    /// Imports JSON text, all of it or none of it: one mapping, a list of mappings, or an import
    /// file in the platform's format (`{"format": "eztrading-config", "configs": [...],
    /// "secrets": {...}}`) holding providers (kind `data_provider`), their key settings (kind
    /// `data_provider_keys`) and the secrets those refer to. Returns the providers imported.
    pub fn import(&self, text: &str) -> Result<Vec<String>, String> {
        let v: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
        if v.get("format").is_some() {
            return self.import_document(&v);
        }
        let items = match v {
            Value::Array(a) => a,
            one => vec![one],
        };
        if items.is_empty() {
            return Err("no mappings to import".into());
        }
        let mut specs = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let spec = Spec::parse(item).map_err(|e| if items.len() > 1 { format!("mapping {}: {e}", i + 1) } else { e })?;
            if !valid_name(&spec.name) {
                return Err(format!("`{}` is not a provider name", spec.name));
            }
            if specs.iter().any(|s: &Spec| s.name == spec.name) {
                return Err(format!("`{}` appears twice", spec.name));
            }
            specs.push(spec);
        }
        let configs = specs
            .iter()
            .map(|s| Ok(serde_json::json!({ "kind": PROVIDERS, "name": s.name, "body": serde_json::to_value(s).map_err(|e| e.to_string())? })))
            .collect::<Result<Vec<_>, String>>()?;
        self.config.import(&serde_json::json!({ "format": IMPORT_FORMAT, "version": 1, "configs": configs }))?;
        Ok(specs.into_iter().map(|s| s.name).collect())
    }

    fn import_document(&self, doc: &Value) -> Result<Vec<String>, String> {
        let o = doc.as_object().ok_or("an import file is a JSON object")?;
        if o.get("format").and_then(Value::as_str) != Some(IMPORT_FORMAT) {
            return Err(format!("unknown import format; use \"format\": \"{IMPORT_FORMAT}\""));
        }
        let mut names = vec![];
        let mut keyed = vec![];
        for c in o.get("configs").and_then(Value::as_array).into_iter().flatten() {
            let kind = c.get("kind").and_then(Value::as_str).unwrap_or_default();
            let name = c.get("name").and_then(Value::as_str).unwrap_or_default();
            let body = c.get("body").unwrap_or(&Value::Null);
            match kind {
                PROVIDERS => {
                    let spec = Spec::parse(body).map_err(|e| format!("{name}: {e}"))?;
                    if spec.name != name || !valid_name(name) {
                        return Err(format!("the provider `{name}` must be named `{name}` in its mapping too (lower-case letters, digits, - and _)"));
                    }
                    if names.contains(&spec.name) {
                        return Err(format!("`{name}` appears twice"));
                    }
                    names.push(spec.name);
                }
                KEYS => {
                    check_record(body).map_err(|e| format!("{name}: {e}"))?;
                    if body.as_object().into_iter().flat_map(|m| m.values()).any(|k| k.get("env").is_some() || k.get("file").is_some()) {
                        return Err(format!("{name}: {NO_LOCAL_SOURCES}"));
                    }
                    keyed.push(name.to_owned());
                }
                other => return Err(format!("this file has records of kind `{other}`, which are not market-data providers; load it with `ezt-db import`")),
            }
        }
        if names.is_empty() {
            return Err("the file has no data providers (kind `data_provider`)".into());
        }
        for k in keyed {
            if !names.contains(&k) && !self.names().contains(&k) {
                return Err(format!("key settings for `{k}`, which is neither in the file nor set up"));
            }
        }
        for name in o.get("secrets").and_then(Value::as_object).into_iter().flat_map(|m| m.keys()) {
            if !name.starts_with(&format!("{PROVIDERS}/")) {
                return Err(format!("the secret `{name}` does not belong to a data provider (its name must start with `{PROVIDERS}/`)"));
            }
            if !o["secrets"][name].is_string() {
                return Err(format!("secret `{name}`: {NO_LOCAL_SOURCES}"));
            }
        }
        self.config.import(doc)?;
        Ok(names)
    }

    /// Imports a JSON file (see [`Registry::import`]).
    pub fn import_file(&self, path: &Path) -> Result<Vec<String>, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        self.import(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Removes a provider and its key settings.
    pub fn remove(&self, name: &str) -> Result<(), String> {
        if !valid_name(name) {
            return Err(format!("`{name}` is not a provider name"));
        }
        if !self.config.delete(PROVIDERS, name)? {
            return Err(format!("no data provider called `{name}`"));
        }
        if let Some(store) = self.keys.store() {
            store.remove(name, None)?;
        }
        // Its saved history goes with it.
        self.clear_history_cache(Some(name))?;
        Ok(())
    }

    pub fn open(&self, name: &str) -> Result<Source, source::Error> {
        let spec = self.spec(name).map_err(|e| source::Error::new(source::ErrorKind::Config, e))?;
        let source = Source::connect(&spec, &self.keys)?;
        Ok(if self.public_only { source.public_only() } else { source })
    }

    /// Saves a key's value for a provider, bound to the hosts it currently uses.
    pub fn set_key(&self, provider: &str, key: &str, value: &str) -> Result<(), String> {
        self.set_key_source(provider, key, &KeySource::Store(value.to_owned()))
    }

    /// Says where a provider's key comes from (its value, an environment variable or a file on
    /// the server), bound to the hosts the provider currently uses.
    pub fn set_key_source(&self, provider: &str, key: &str, source: &KeySource) -> Result<(), String> {
        let spec = self.spec(provider)?;
        if !valid_key_name(key) || !spec.keys.iter().any(|k| k.name == key) {
            return Err(format!("{provider} has no key called `{key}`"));
        }
        source.check()?;
        let store = self.keys.store().ok_or("keys cannot be saved here")?;
        let (hosts, _) = Source::hosts(&spec, &self.keys);
        store.set_source(provider, key, source, &hosts_key(&hosts))
    }

    pub fn clear_key(&self, provider: &str, key: Option<&str>) -> Result<(), String> {
        if !valid_name(provider) {
            return Err(format!("`{provider}` is not a provider name"));
        }
        let store = self.keys.store().ok_or("keys cannot be saved here")?;
        store.remove(provider, key)
    }

    /// Fetches a quote (or the latest bars) for `symbol` to show whether the provider works.
    pub fn test(&self, name: &str, symbol: &str, now: i64) -> TestResult {
        let fail = |message: String| TestResult { ok: false, message, price: None, bars: None, last_bar: None };
        let src = match self.open(name) {
            Ok(s) => s,
            Err(e) => return fail(e.message),
        };
        let sizes: Vec<_> = src.spec().native_sizes().into_iter().filter(|s| src.spec().history_for(s).is_some()).collect();
        let daily = crate::BarSize::parse("1day").filter(|d| sizes.contains(d));
        let mut without_quotes = "";
        if src.spec().quote.is_some() {
            match src.quote(symbol) {
                Ok(q) => return TestResult { ok: true, message: format!("{symbol}: {}", q.price().unwrap_or_default()), price: q.price(), bars: None, last_bar: q.time },
                // Free plans often have daily history and no live quotes: say so instead of failing.
                Err(e) if e.kind == source::ErrorKind::Auth && daily.is_some() => without_quotes = ". This key can load history but was refused live quotes",
                Err(e) => return fail(e.message),
            }
        }
        let Some(size) = daily.filter(|_| !without_quotes.is_empty()).or(sizes.first().copied()) else {
            return TestResult { ok: true, message: "only streams prices; nothing to fetch".into(), price: None, bars: None, last_bar: None };
        };
        match src.latest(symbol, &size, 5, now) {
            Ok(h) => TestResult {
                ok: !h.bars.is_empty(),
                message: format!("{symbol}: {} {size} bar(s){}", h.bars.len(), if h.bars.is_empty() { "" } else { without_quotes }),
                price: h.bars.last().map(|b| b.close),
                bars: Some(h.bars.len()),
                last_bar: h.bars.last().map(|b| b.time),
            },
            Err(e) => fail(e.message),
        }
    }

    /// JSON Schema of a mapping, for the settings form.
    pub fn schema() -> Value {
        Spec::schema()
    }

    /// The market-data section of a settings page, in the same shape as the database section
    /// (`com::db::settings_schema`): the providers with their fields, and the actions.
    ///
    /// ```json
    /// { "section": "data", "title": "Market data", "key": "provider",
    ///   "backends": [ { "name": "myprovider", "label": "myprovider", "help": "...", "ready": true,
    ///                   "fields": [ { "key": "MY_API_KEY", "label": "API key", "kind": "secret",
    ///                                 "required": true, "help": "...", "set": true } ] } ],
    ///   "common": [ { "key": "mapping", "label": "API mapping", "kind": "json", ... } ],
    ///   "mapping_schema": { ...JSON Schema of a mapping... },
    ///   "actions": [ { "id": "test_connection", "label": "Test connection" }, ... ] }
    /// ```
    ///
    /// `secret` fields are never sent back: `set` says whether a value exists, `origin` where it
    /// comes from (`settings`, `environment`, `file` or `explicit`) and `source` which variable or
    /// file the settings name. `sources` lists what a page may offer: an environment variable
    /// (`env`), a file on the server (`file`) or the value saved by the server (`store`), the
    /// same choices as a brokerage connection's credentials.
    pub fn settings_schema(&self) -> Value {
        let backends: Vec<Value> = self
            .list()
            .into_iter()
            .map(|p| {
                let mut fields: Vec<Value> = p
                    .keys
                    .iter()
                    .map(|k| {
                        serde_json::json!({
                            "key": k.name, "label": k.label, "kind": "secret", "required": true, "help": k.help,
                            "sources": ["env", "file", "store"],
                            "set": k.origin.is_some(), "origin": k.origin, "source": k.source, "note": k.note,
                        })
                    })
                    .collect();
                if let Ok(spec) = self.spec(&p.name) {
                    fields.push(serde_json::json!({
                        "key": "base_url", "label": "API address", "kind": "text", "required": true, "default": spec.base_url,
                        "help": "Where requests go. Saved keys are tied to this address and must be entered again if it changes.",
                    }));
                }
                serde_json::json!({
                    "name": p.name, "label": p.name, "help": p.description, "ready": p.ready, "error": p.error,
                    "bar_sizes": p.bar_sizes, "fields": fields,
                })
            })
            .collect();
        serde_json::json!({
            "section": "data",
            "title": "Market data",
            "key": "provider",
            "backends": backends,
            "common": [
                { "key": "mapping", "label": "API mapping", "kind": "json", "required": true,
                  "help": "How EZTrading asks this API for bars and quotes. See docs/data-providers.md." },
            ],
            "mapping_schema": Spec::schema(),
            "actions": [
                { "id": "test_connection", "label": "Test connection" },
                { "id": "add", "label": "Add provider" },
                { "id": "import", "label": "Import JSON" },
                { "id": "remove", "label": "Remove provider" },
            ],
        })
    }
}
