//! AI connections: `<workspace>/inference/<name>.json`, edited in the Studio's
//! settings, plus their keys in `<workspace>/.secrets/`.
//!
//! A key is write-only: it can be saved or cleared, never read back through
//! the API. It is bound to the host it was saved for, so pointing a connection
//! at another server drops the key instead of sending it there. A key from the
//! server's environment (the mapping's `key.env`) is only used for the
//! mapping's own host, for the same reason.

use crate::client::HttpModel;
use crate::gate::{Limits, Usage};
use crate::spec::ProviderSpec;
use crate::{check_base_url, host_of, valid_name, AiError, Answer, Model, Prompt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Seconds since 1970; a function so tests can move time.
pub type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

const MAX_FILE_BYTES: u64 = 64 * 1024;
pub const MAX_TIMEOUT_SECS: u64 = 120;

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

pub struct Registry {
    workspace: PathBuf,
    env: EnvFn,
    clock: ClockFn,
    usage: Mutex<HashMap<String, Arc<Mutex<Usage>>>>,
    /// Stand-in models for tests, by connection name.
    fakes: Mutex<HashMap<String, Arc<dyn Model>>>,
}

impl Registry {
    pub fn new(workspace: &Path, env: EnvFn) -> Self {
        let clock: ClockFn = Arc::new(|| SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0));
        Registry { workspace: workspace.to_owned(), env, clock, usage: Mutex::default(), fakes: Mutex::default() }
    }

    pub fn from_process_env(workspace: &Path) -> Self {
        Self::new(workspace, Arc::new(|n| std::env::var(n).ok()))
    }

    pub fn with_clock(mut self, clock: ClockFn) -> Self {
        self.clock = clock;
        self
    }

    /// Answers calls on `name` with `model` instead of over HTTP (tests).
    pub fn fake(&self, name: &str, model: Arc<dyn Model>) {
        self.fakes.lock().unwrap().insert(name.to_owned(), model);
    }

    fn conn_dir(&self) -> PathBuf {
        self.workspace.join("inference")
    }
    fn secrets_dir(&self) -> PathBuf {
        self.workspace.join(".secrets")
    }
    fn secret_path(&self, name: &str) -> PathBuf {
        self.secrets_dir().join(format!("inference-{name}.json"))
    }

    // ---- providers ----

    /// The mappings shipped with EZTrading, then the workspace's own
    /// `inference-providers/*.json` (which replace shipped ones of the same name).
    pub fn providers(&self) -> (BTreeMap<String, ProviderSpec>, Vec<String>) {
        let mut out = BTreeMap::new();
        let mut errors = vec![];
        for (name, text) in crate::builtin::BUILTIN {
            match ProviderSpec::parse(text) {
                Ok(s) => {
                    out.insert(s.name.clone(), s);
                }
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        }
        for (path, text) in read_dir_json(&self.workspace.join("inference-providers")) {
            let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            match ProviderSpec::parse(&text) {
                Ok(s) if s.name == stem => {
                    out.insert(s.name.clone(), s);
                }
                Ok(s) => errors.push(format!("{stem}.json: its name is `{}`, not `{stem}`", s.name)),
                Err(e) => errors.push(format!("{stem}.json: {e}")),
            }
        }
        (out, errors)
    }

    pub fn provider(&self, name: &str) -> Option<ProviderSpec> {
        self.providers().0.remove(name)
    }

    // ---- connections ----

    pub fn connections(&self) -> Vec<ConnectionConfig> {
        let mut out = vec![];
        for (path, text) in read_dir_json(&self.conn_dir()) {
            if let Ok(c) = serde_json::from_str::<ConnectionConfig>(&text) {
                if path.file_stem().map_or(false, |s| s.to_string_lossy() == c.name) {
                    out.push(c);
                }
            }
        }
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

    fn effective_base(&self, c: &ConnectionConfig, spec: &ProviderSpec) -> String {
        c.base_url.clone().filter(|u| !u.trim().is_empty()).unwrap_or_else(|| spec.base_url.clone())
    }

    pub fn validate(&self, c: &ConnectionConfig) -> Result<ProviderSpec, String> {
        if !valid_name(&c.name) {
            return Err(format!("`{}` is not a valid name (letters, digits, - and _)", c.name));
        }
        let spec = self.provider(&c.provider).ok_or_else(|| format!("there is no provider mapping named `{}`", c.provider))?;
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
        c.limits.validate()?;
        Ok(spec)
    }

    /// Saves a connection. `api_key` replaces the saved key; `clear_key`
    /// removes it. If the connection now talks to another host, a saved key
    /// for the old host is removed unless a new one is given.
    pub fn save(&self, c: &ConnectionConfig, api_key: Option<&str>, clear_key: bool) -> Result<(), String> {
        let spec = self.validate(c)?;
        let host = host_of(&self.effective_base(c, &spec)).ok_or("the base URL has no host")?;
        std::fs::create_dir_all(self.conn_dir()).map_err(|e| e.to_string())?;
        if c.default {
            for mut other in self.connections().into_iter().filter(|o| o.default && o.name != c.name) {
                other.default = false;
                write_json(&self.conn_dir().join(format!("{}.json", other.name)), &other)?;
            }
        }
        write_json(&self.conn_dir().join(format!("{}.json", c.name)), c)?;
        match api_key.map(str::trim).filter(|k| !k.is_empty()) {
            Some(k) => self.write_secret(&c.name, &SavedKey { key: k.to_owned(), host })?,
            None if clear_key => self.remove_secret(&c.name),
            None => {
                if self.read_secret(&c.name).map_or(false, |s| s.host != host) {
                    self.remove_secret(&c.name);
                }
            }
        }
        Ok(())
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        if !valid_name(name) {
            return Err("not a valid name".into());
        }
        let path = self.conn_dir().join(format!("{name}.json"));
        if !path.exists() {
            return Err(format!("there is no AI connection named `{name}`"));
        }
        std::fs::remove_file(path).map_err(|e| e.to_string())?;
        self.remove_secret(name);
        self.usage.lock().unwrap().remove(name);
        Ok(())
    }

    fn write_secret(&self, name: &str, s: &SavedKey) -> Result<(), String> {
        let dir = self.secrets_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let ignore = dir.join(".gitignore");
        if !ignore.exists() {
            let _ = std::fs::write(ignore, "*\n");
        }
        let path = self.secret_path(name);
        let text = serde_json::to_string(s).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::remove_file(&path);
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).map_err(|e| e.to_string())?;
            f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        }
        #[cfg(not(unix))]
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn read_secret(&self, name: &str) -> Option<SavedKey> {
        serde_json::from_str(&std::fs::read_to_string(self.secret_path(name)).ok()?).ok()
    }

    fn remove_secret(&self, name: &str) {
        let _ = std::fs::remove_file(self.secret_path(name));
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
            "help": "Connections that strategies can ask for a judgment (AI.ask, AI.choose, ...). Any HTTP inference API works once a provider mapping in inference-providers/ describes it.",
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

fn write_json<T: Serialize>(path: &Path, v: &T) -> Result<(), String> {
    let text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text + "\n").map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

fn read_dir_json(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map_or(false, |x| x == "json") && e.metadata().map_or(false, |m| m.is_file() && m.len() <= MAX_FILE_BYTES) {
                if let Ok(t) = std::fs::read_to_string(&p) {
                    out.push((p, t));
                }
            }
        }
    }
    out.sort();
    out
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

    #[test]
    fn keys_are_write_only_and_bound_to_their_host() {
        let dir = tempfile::tempdir().unwrap();
        let reg = Registry::new(dir.path(), env_with("X", "y"));
        let (url, rx) = stand_in(200, r#"{"choices":[{"message":{"content":"ok"}}]}"#, Duration::ZERO);
        let mut c = conn("gpt", "openai-chat", Some(&url));
        reg.save(&c, Some("sk-secret-1"), false).unwrap();
        let v = reg.view(&c);
        assert_eq!(v["key_source"], "saved");
        assert!(!v.to_string().contains("sk-secret-1"), "{v}");
        assert!(!std::fs::read_to_string(dir.path().join("inference/gpt.json")).unwrap().contains("sk-secret"));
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
        let reg = Registry::new(dir.path(), env_with("ANTHROPIC_API_KEY", "env-key"));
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
        let reg = Registry::new(dir.path(), Arc::new(|_| None));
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
    fn workspace_mappings_add_and_replace_providers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("inference-providers")).unwrap();
        std::fs::write(
            dir.path().join("inference-providers/my-llm.json"),
            r#"{"name":"my-llm","base_url":"http://10.0.0.5:9000","path":"/gen","body":{"q":"{{prompt}}"},"response":{"text":"out"}}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("inference-providers/broken.json"), "{").unwrap();
        let reg = Registry::new(dir.path(), Arc::new(|_| None));
        let (p, errors) = reg.providers();
        assert!(p.contains_key("my-llm") && p.contains_key("anthropic"));
        assert_eq!(errors.len(), 1);
        assert!(reg.schema()["backends"].as_array().unwrap().iter().any(|v| v["name"] == "my-llm"));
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
        let reg = Registry::new(dir.path(), Arc::new(|_| None)).with_clock(Arc::new(move || n2.load(Ordering::SeqCst)));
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
