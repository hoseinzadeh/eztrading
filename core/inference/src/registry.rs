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
use serde_json::{json, Value};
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
}

fn d_max_tokens() -> u32 {
    256
}
fn d_timeout() -> u64 {
    20
}

#[derive(Serialize, Deserialize)]
struct SavedKey {
    key: String,
    /// The host the key was saved for.
    host: String,
}

/// What an import added or replaced.
#[derive(Debug, Default, Clone, Serialize, PartialEq)]
pub struct Imported {
    pub providers: Vec<String>,
    pub connections: Vec<String>,
}

pub struct Registry {
    store: Arc<dyn ConfigStore>,
    secrets: Arc<dyn SecretStore>,
    env: EnvFn,
    clock: ClockFn,
    usage: Mutex<HashMap<String, Arc<Mutex<Usage>>>>,
    /// Stand-in models for tests, by connection name.
    fakes: Mutex<HashMap<String, Arc<dyn Model>>>,
}

impl Registry {
    pub fn new(store: Arc<dyn ConfigStore>, secrets: Arc<dyn SecretStore>, env: EnvFn) -> Self {
        let clock: ClockFn = Arc::new(|| SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0));
        Registry { store, secrets, env, clock, usage: Mutex::default(), fakes: Mutex::default() }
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

    pub fn with_clock(mut self, clock: ClockFn) -> Self {
        self.clock = clock;
        self
    }

    /// Answers calls on `name` with `model` instead of over HTTP (tests).
    pub fn fake(&self, name: &str, model: Arc<dyn Model>) {
        self.fakes.lock().unwrap().insert(name.to_owned(), model);
    }

    fn secret_id(name: &str) -> String {
        format!("inference-{name}")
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
        let spec = ProviderSpec::parse(&mapping.to_string())?;
        if !valid_name(&spec.name) {
            return Err(format!("`{}` is not a valid name (letters, digits, - and _)", spec.name));
        }
        self.store.put(store::PROVIDER, &spec.name, mapping)?;
        Ok(spec)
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

    /// Adds provider mappings and connections from JSON: one mapping, one
    /// connection, a list of them, or `{"providers": [...], "connections":
    /// [...]}`. A record with `provider` and `model` is a connection; anything
    /// else is a mapping. Everything is checked before anything is saved.
    /// Keys are never imported: add them in Settings, or use the mapping's
    /// environment variable.
    pub fn import(&self, doc: &Value) -> Result<Imported, String> {
        let mut mappings = vec![];
        let mut conns = vec![];
        let mut sort = |v: &Value| -> Result<(), String> {
            let o = v.as_object().ok_or("each record must be a JSON object")?;
            if o.contains_key("provider") && o.contains_key("model") {
                conns.push(v.clone());
            } else {
                mappings.push(v.clone());
            }
            Ok(())
        };
        match doc {
            Value::Array(items) => items.iter().try_for_each(&mut sort)?,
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
            Value::Object(_) => sort(doc)?,
            _ => return Err("expected a JSON object or a list".into()),
        }
        if mappings.len() + conns.len() > MAX_IMPORT_RECORDS {
            return Err(format!("one import may hold at most {MAX_IMPORT_RECORDS} records"));
        }
        let mut specs = BTreeMap::new();
        for (i, m) in mappings.iter().enumerate() {
            let spec = ProviderSpec::parse(&m.to_string()).map_err(|e| format!("provider #{}: {e}", i + 1))?;
            if !valid_name(&spec.name) {
                return Err(format!("provider `{}`: not a valid name (letters, digits, - and _)", spec.name));
            }
            specs.insert(spec.name.clone(), (spec, m));
        }
        let mut parsed = vec![];
        for (i, v) in conns.iter().enumerate() {
            let label = v.get("name").and_then(Value::as_str).map_or_else(|| format!("#{}", i + 1), |n| format!("`{n}`"));
            if v.get("api_key").is_some() {
                return Err(format!("connection {label}: keys are not imported; add the key in Settings, or set the mapping's environment variable"));
            }
            let c: ConnectionConfig = serde_json::from_value(v.clone()).map_err(|e| format!("connection {label}: {e}"))?;
            let spec = match specs.get(&c.provider) {
                Some((s, _)) => s.clone(),
                None => self.provider(&c.provider).ok_or_else(|| format!("connection {label}: there is no provider mapping named `{}`", c.provider))?,
            };
            self.check(&c, &spec).map_err(|e| format!("connection {label}: {e}"))?;
            parsed.push(c);
        }
        if parsed.iter().filter(|c| c.default).count() > 1 {
            return Err("only one connection can be the default".into());
        }
        let mut out = Imported::default();
        for (name, (_, raw)) in &specs {
            self.store.put(store::PROVIDER, name, raw)?;
            out.providers.push(name.clone());
        }
        for c in &parsed {
            self.save(c, None, false)?;
            out.connections.push(c.name.clone());
        }
        Ok(out)
    }

    fn effective_base(&self, c: &ConnectionConfig, spec: &ProviderSpec) -> String {
        c.base_url.clone().filter(|u| !u.trim().is_empty()).unwrap_or_else(|| spec.base_url.clone())
    }

    pub fn validate(&self, c: &ConnectionConfig) -> Result<ProviderSpec, String> {
        let spec = self.provider(&c.provider).ok_or_else(|| format!("there is no provider mapping named `{}`", c.provider))?;
        self.check(c, &spec)?;
        Ok(spec)
    }

    fn check(&self, c: &ConnectionConfig, _spec: &ProviderSpec) -> Result<(), String> {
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

    /// Saves a connection. `api_key` replaces the saved key; `clear_key`
    /// removes it. If the connection now talks to another host, a saved key
    /// for the old host is removed unless a new one is given.
    pub fn save(&self, c: &ConnectionConfig, api_key: Option<&str>, clear_key: bool) -> Result<(), String> {
        let spec = self.validate(c)?;
        let host = host_of(&self.effective_base(c, &spec)).ok_or("the base URL has no host")?;
        if c.default {
            for mut other in self.connections().into_iter().filter(|o| o.default && o.name != c.name) {
                other.default = false;
                self.store.put(store::CONNECTION, &other.name, &serde_json::to_value(&other).map_err(|e| e.to_string())?)?;
            }
        }
        self.store.put(store::CONNECTION, &c.name, &serde_json::to_value(c).map_err(|e| e.to_string())?)?;
        match api_key.map(str::trim).filter(|k| !k.is_empty()) {
            Some(k) => self.write_secret(&c.name, &SavedKey { key: k.to_owned(), host })?,
            None if clear_key => self.secrets.delete(&Self::secret_id(&c.name)),
            None => {
                if self.read_secret(&c.name).map_or(false, |s| s.host != host) {
                    self.secrets.delete(&Self::secret_id(&c.name));
                }
            }
        }
        Ok(())
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        if !valid_name(name) {
            return Err("not a valid name".into());
        }
        if !self.store.delete(store::CONNECTION, name)? {
            return Err(format!("there is no AI connection named `{name}`"));
        }
        self.secrets.delete(&Self::secret_id(name));
        self.usage.lock().unwrap().remove(name);
        Ok(())
    }

    fn write_secret(&self, name: &str, s: &SavedKey) -> Result<(), String> {
        self.secrets.put(&Self::secret_id(name), &serde_json::to_string(s).map_err(|e| e.to_string())?)
    }

    fn read_secret(&self, name: &str) -> Option<SavedKey> {
        serde_json::from_str(&self.secrets.get(&Self::secret_id(name))?).ok()
    }

    /// The key to send, and where it came from (`saved`, `environment`).
    fn key_for(&self, c: &ConnectionConfig, spec: &ProviderSpec) -> Option<(String, &'static str)> {
        let host = host_of(&self.effective_base(c, spec))?;
        if let Some(s) = self.read_secret(&c.name) {
            if s.host == host {
                return Some((s.key, "saved"));
            }
        }
        let env = spec.key.env.as_deref()?;
        if host_of(&spec.base_url)? != host {
            return None;
        }
        (self.env)(env).filter(|k| !k.trim().is_empty()).map(|k| (k, "environment"))
    }

    fn usage_of(&self, name: &str) -> Arc<Mutex<Usage>> {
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
                Arc::new(HttpModel {
                    base_url: self.effective_base(&c, &spec),
                    spec,
                    model: c.model.clone(),
                    system: c.system.clone(),
                    max_tokens: c.max_tokens,
                    temperature: c.temperature,
                    timeout: Duration::from_secs(c.timeout_secs.clamp(1, MAX_TIMEOUT_SECS)),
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
                json!({"name": p.name, "label": p.name, "help": format!("{} ({})", p.description, p.base_url), "fields": [key]})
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
        let model = HttpModel {
            base_url: self.effective_base(c, &spec),
            spec,
            model: c.model.clone(),
            system: c.system.clone(),
            max_tokens: c.max_tokens,
            temperature: c.temperature,
            timeout: Duration::from_secs(c.timeout_secs.clamp(1, MAX_TIMEOUT_SECS)),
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
        }
    }

    fn env_with(k: &'static str, v: &'static str) -> EnvFn {
        Arc::new(move |n| (n == k).then(|| v.to_owned()))
    }

    /// A registry in `dir` with the example mappings imported.
    fn with_examples(dir: &Path, env: EnvFn) -> Registry {
        let reg = Registry::in_workspace(dir, env);
        for (_, text) in crate::EXAMPLE_MAPPINGS {
            reg.save_provider(&serde_json::from_str(text).unwrap()).unwrap();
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
            let mode = std::fs::metadata(dir.path().join(".secrets/inference-gpt.json")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(reg.complete("gpt", &Prompt { system: String::new(), prompt: "hi".into() }).unwrap().text, "ok");
        assert!(rx.recv().unwrap().0.contains("authorization: Bearer sk-secret-1"));

        // Pointing the connection elsewhere drops the key instead of sending it there.
        c.base_url = Some("http://127.0.0.1:1".into());
        reg.save(&c, None, false).unwrap();
        assert_eq!(reg.view(&c)["key_source"], "none");
        assert!(!dir.path().join(".secrets/inference-gpt.json").exists());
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
            "providers": [mapping, serde_json::from_str::<Value>(crate::EXAMPLE_MAPPINGS[0].1).unwrap()],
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
        assert!(reg.import(&keyed).unwrap_err().contains("keys are not imported"));
        assert!(reg.import(&json!({"providers": "x"})).is_err());

        // A mapping in use cannot be removed.
        assert!(reg.delete_provider("my-llm").unwrap_err().contains("local"));
        reg.delete("local").unwrap();
        reg.delete("second").unwrap();
        reg.delete_provider("my-llm").unwrap();
        assert!(reg.provider("my-llm").is_none());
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
