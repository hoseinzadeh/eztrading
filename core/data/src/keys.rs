//! Where API key values come from, and the rules that keep a mapping from
//! reading or sending secrets it should not.
//!
//! A mapping only names its keys. A value is found, in this order:
//! 1. given to the program explicitly (`--key NAME=VALUE`);
//! 2. set for this provider in the settings ([`SecretStore`]), only while the provider
//!    still points at the host it was set for: either the value itself, or where to read it
//!    (an environment variable or a file on the server, named by the user);
//! 3. the environment variable of the same name, if the user allowed that name
//!    (`EZT_DATA_KEYS=NAME,NAME`), or every host the provider calls came from the user's
//!    own `*_URL` variables.
//!
//! So a mapping someone else wrote cannot pick up an unrelated secret from the
//! environment, and editing a provider to point at another host does not carry
//! its saved key along.

use crate::spec::{valid_key_name, Spec};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use crate::config::{secret_name, Config, KEYS};
use std::path::Path;
use std::sync::Arc;

/// How a provider's set of hosts is written when a key is saved for it.
pub fn hosts_key(hosts: &[String]) -> String {
    let mut h: Vec<&str> = hosts.iter().map(|s| s.as_str()).collect();
    h.sort();
    h.dedup();
    h.join(",")
}

pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Where a key's value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyOrigin {
    Explicit,
    /// The value saved in the settings.
    Settings,
    /// An environment variable.
    Environment,
    /// A file on the server named in the settings.
    File,
}

/// Where the settings say a key's value comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeySource {
    /// The value itself, kept in the store.
    Store(String),
    /// An environment variable of the server (naming it here allows this provider to read it).
    Env(String),
    /// A file on the server holding the value (absolute path; surrounding whitespace ignored).
    File(String),
}

impl KeySource {
    /// Checks the reference (not the value).
    pub fn check(&self) -> Result<(), String> {
        match self {
            KeySource::Store(v) => {
                let v = v.trim();
                if v.is_empty() || v.len() > 4096 || v.chars().any(|c| c.is_control()) {
                    return Err("the key must be 1-4096 printable characters".into());
                }
            }
            KeySource::Env(n) => {
                if !valid_key_name(n) {
                    return Err(format!("`{n}` is not an environment variable name (A-Z, 0-9, _)"));
                }
            }
            KeySource::File(p) => {
                if !file_ok(p) {
                    return Err("the key file must be an absolute path without `..`".into());
                }
            }
        }
        Ok(())
    }
}

fn file_ok(p: &str) -> bool {
    let path = Path::new(p);
    path.is_absolute() && p.len() <= 1024 && !path.components().any(|c| matches!(c, std::path::Component::ParentDir)) && !p.chars().any(|c| c.is_control())
}

/// Reads a key file: at most 16 KiB, surrounding whitespace removed.
pub fn read_secret_file(p: &str) -> Option<String> {
    use std::io::Read;
    if !file_ok(p) {
        return None;
    }
    let f = std::fs::File::open(p).ok()?;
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

#[derive(Debug, Clone, Serialize)]
pub struct KeyStatus {
    pub name: String,
    pub label: String,
    pub help: String,
    /// Where the value would come from; `None` if it is missing.
    pub origin: Option<KeyOrigin>,
    /// The environment variable or file the settings name for it (never the value).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Why a value that exists is not used, if so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone)]
pub struct Keys {
    env: EnvFn,
    explicit: BTreeMap<String, String>,
    allowed_env: BTreeSet<String>,
    store: Option<SecretStore>,
}

impl Keys {
    /// `env` reads environment variables; `EZT_DATA_KEYS` (comma-separated) lists the names the
    /// user allows any provider to read.
    pub fn new(env: EnvFn) -> Self {
        let allowed_env = env("EZT_DATA_KEYS").unwrap_or_default().split(',').map(|s| s.trim().to_owned()).filter(|s| valid_key_name(s)).collect();
        Self { env, explicit: BTreeMap::new(), allowed_env, store: None }
    }

    pub fn from_process_env() -> Self {
        Self::new(Arc::new(|n| std::env::var(n).ok()))
    }

    pub fn with_store(mut self, store: SecretStore) -> Self {
        self.store = Some(store);
        self
    }

    pub fn store(&self) -> Option<&SecretStore> {
        self.store.as_ref()
    }

    /// A value given explicitly (e.g. on the command line).
    pub fn with_explicit(mut self, name: &str, value: &str) -> Self {
        self.explicit.insert(name.to_owned(), value.to_owned());
        self
    }

    pub fn env(&self, name: &str) -> Option<String> {
        (self.env)(name).filter(|v| !v.trim().is_empty())
    }

    /// `hosts`: where this provider's requests will go (REST and stream). `user_hosts`: those of
    /// them that came from the user's own `*_URL` environment variables.
    fn lookup(&self, spec: &Spec, name: &str, hosts: &[String], user_hosts: &[String]) -> (Option<(String, KeyOrigin)>, Option<String>) {
        self.lookup_with_source(spec, name, hosts, user_hosts).0
    }

    fn lookup_with_source(&self, spec: &Spec, name: &str, hosts: &[String], user_hosts: &[String]) -> ((Option<(String, KeyOrigin)>, Option<String>), Option<String>) {
        if let Some(v) = self.explicit.get(name).filter(|v| !v.is_empty()) {
            return ((Some((v.clone(), KeyOrigin::Explicit)), None), None);
        }
        let mut note = None;
        if let Some(store) = &self.store {
            match store.get(&spec.name, name) {
                Some(saved) if hosts.iter().all(|h| saved.host.split(',').any(|s| s == h) || user_hosts.contains(h)) => match store.source(&saved) {
                    Err(e) => return ((None, Some(format!("{e}. Or enter the key again to replace it"))), None),
                    Ok(KeySource::Store(v)) => return ((Some((v, KeyOrigin::Settings)), None), None),
                    Ok(KeySource::Env(var)) => {
                        let src = Some(format!("environment variable {var}"));
                        return match self.env(&var) {
                            Some(v) => ((Some((v, KeyOrigin::Environment)), None), src),
                            None => ((None, Some(format!("the environment variable {var} is not set on the server"))), src),
                        };
                    }
                    Ok(KeySource::File(p)) => {
                        let src = Some(format!("file {p}"));
                        return match read_secret_file(&p) {
                            Some(v) => ((Some((v, KeyOrigin::File)), None), src),
                            None => ((None, Some(format!("cannot read the key file {p} on the server"))), src),
                        };
                    }
                },
                Some(saved) => note = Some(format!("the key was set for {}; set it again for {}", saved.host, hosts.join(", "))),
                None => (),
            }
        }
        if let Some(v) = self.env(name) {
            let allowed = self.allowed_env.contains(name) || hosts.iter().all(|h| user_hosts.contains(h));
            if allowed {
                return ((Some((v, KeyOrigin::Environment)), None), None);
            }
            note.get_or_insert_with(|| format!("the environment has {name}, but this provider may only read it if you choose it in Settings or add {name} to EZT_DATA_KEYS"));
        }
        ((None, note), None)
    }

    pub fn status(&self, spec: &Spec, hosts: &[String], user_hosts: &[String]) -> Vec<KeyStatus> {
        spec.keys
            .iter()
            .map(|k| {
                let ((found, note), source) = self.lookup_with_source(spec, &k.name, hosts, user_hosts);
                KeyStatus { name: k.name.clone(), label: k.label.clone(), help: k.help.clone(), origin: found.map(|f| f.1), source, note }
            })
            .collect()
    }

    /// Values of every declared key, or the list of missing ones (with reasons).
    pub fn resolve(&self, spec: &Spec, hosts: &[String], user_hosts: &[String]) -> Result<BTreeMap<String, String>, String> {
        let mut out = BTreeMap::new();
        let mut missing = vec![];
        for k in &spec.keys {
            match self.lookup(spec, &k.name, hosts, user_hosts) {
                (Some((v, _)), _) => {
                    out.insert(k.name.clone(), v);
                }
                (None, Some(note)) => missing.push(format!("{} ({note})", k.name)),
                (None, None) => missing.push(k.name.clone()),
            }
        }
        if missing.is_empty() {
            Ok(out)
        } else {
            Err(format!("{}: missing API key{} {}", spec.name, if missing.len() > 1 { "s" } else { "" }, missing.join(", ")))
        }
    }
}

/// Where each provider's keys come from, as set in the settings: one record per provider (kind
/// [`KEYS`]) saying, for each key, where its value comes from and which hosts it was set for. A
/// value the user saved is kept as a secret (encrypted by the database), and the record only
/// refers to it. Values are never sent back to the browser.
#[derive(Clone)]
pub struct SecretStore {
    config: Config,
}

/// Where one saved key comes from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Saved {
    /// The value, kept as a secret: `{"$secret": "name"}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<SecretRef>,
    /// Or the environment variable to read it from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// Or the file to read it from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The hosts the key was set for (see [`hosts_key`]).
    pub host: String,
}

/// A reference to a saved secret.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SecretRef {
    #[serde(rename = "$secret")]
    pub secret: String,
}

type Record = BTreeMap<String, Saved>;

/// Checks a key-settings record (kind [`KEYS`]) before it is saved or imported: key names, one
/// source per key, a reference instead of any value, and the hosts it is bound to.
pub fn check_record(body: &serde_json::Value) -> Result<(), String> {
    let r: Record = serde_json::from_value(body.clone()).map_err(|e| format!("key settings: {e} (each key needs `host` and one of `value` as {{\"$secret\": name}}, `env` or `file`)"))?;
    for (name, saved) in &r {
        if !valid_key_name(name) {
            return Err(format!("`{name}` is not a key name (A-Z, 0-9, _)"));
        }
        let sources = saved.value.is_some() as u8 + saved.env.is_some() as u8 + saved.file.is_some() as u8;
        if sources != 1 {
            return Err(format!("{name}: give exactly one of `value` (a secret reference), `env` or `file`"));
        }
        if saved.host.trim().is_empty() || saved.host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(format!("{name}: `host` lists the hosts the key may be sent to, comma-separated"));
        }
        match (&saved.value, &saved.env, &saved.file) {
            (Some(r), _, _) if r.secret.trim().is_empty() => return Err(format!("{name}: the secret reference has no name")),
            (_, Some(e), _) => KeySource::Env(e.clone()).check().map_err(|e| format!("{name}: {e}"))?,
            (_, _, Some(f)) => KeySource::File(f.clone()).check().map_err(|e| format!("{name}: {e}"))?,
            _ => (),
        }
    }
    Ok(())
}

impl SecretStore {
    pub fn new(config: Config) -> Self {
        Self { config }
    }

    fn read(&self, provider: &str) -> Record {
        self.config.get(KEYS, provider).ok().flatten().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
    }

    fn write(&self, provider: &str, r: &Record) -> Result<(), String> {
        if r.is_empty() {
            return self.config.delete(KEYS, provider).map(|_| ());
        }
        let v = serde_json::to_value(r).map_err(|e| e.to_string())?;
        self.config.put(KEYS, provider, &v).map_err(|e| format!("cannot save the key settings: {e}"))
    }

    pub fn get(&self, provider: &str, name: &str) -> Option<Saved> {
        self.read(provider).get(name).cloned()
    }

    /// Where a saved key's value comes from, with the value of a saved secret read in.
    pub fn source(&self, saved: &Saved) -> Result<KeySource, String> {
        match (&saved.value, &saved.env, &saved.file) {
            (Some(r), _, _) => match self.config.secret(&r.secret)? {
                Some(v) => Ok(KeySource::Store(v)),
                None => Err(format!("the saved key `{}` is missing; set it again", r.secret)),
            },
            (None, Some(e), _) => Ok(KeySource::Env(e.clone())),
            (None, None, Some(f)) => Ok(KeySource::File(f.clone())),
            (None, None, None) => Err("no source is set for this key".into()),
        }
    }

    pub fn set(&self, provider: &str, name: &str, value: &str, host: &str) -> Result<(), String> {
        self.set_source(provider, name, &KeySource::Store(value.to_owned()), host)
    }

    /// Records where a key comes from (its value, an environment variable or a file). A value is
    /// saved as a secret, apart from the record.
    pub fn set_source(&self, provider: &str, name: &str, source: &KeySource, host: &str) -> Result<(), String> {
        if !valid_key_name(name) {
            return Err(format!("`{name}` is not a key name"));
        }
        source.check()?;
        let secret = secret_name(provider, name);
        let saved = match source {
            KeySource::Store(v) => {
                self.config.set_secret(&secret, v.trim()).map_err(|e| format!("cannot save the key: {e}"))?;
                Saved { value: Some(SecretRef { secret: secret.clone() }), env: None, file: None, host: host.to_owned() }
            }
            KeySource::Env(e) => Saved { value: None, env: Some(e.clone()), file: None, host: host.to_owned() },
            KeySource::File(p) => Saved { value: None, env: None, file: Some(p.clone()), host: host.to_owned() },
        };
        let mut r = self.read(provider);
        r.insert(name.to_owned(), saved.clone());
        self.write(provider, &r)?;
        if saved.value.is_none() {
            self.config.delete_secret(&secret)?;
        }
        Ok(())
    }

    /// Clears one key, or all of a provider's, with the secrets saved for them.
    pub fn remove(&self, provider: &str, name: Option<&str>) -> Result<(), String> {
        let mut r = self.read(provider);
        let gone: Vec<Saved> = match name {
            Some(n) => r.remove(n).into_iter().collect(),
            None => std::mem::take(&mut r).into_values().collect(),
        };
        self.write(provider, &r)?;
        for s in gone.into_iter().filter_map(|s| s.value) {
            self.config.delete_secret(&s.secret)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigSource;
    use serde_json::json;

    fn spec(host: &str, key: &str) -> Spec {
        Spec::parse(&json!({
            "name": "p", "base_url": format!("https://{host}"), "keys": [{"name": key}],
            "query": {"k": format!("${{{key}}}")}, "quote": {"path": "/q", "map": {"last": "x"}}
        }))
        .unwrap()
    }

    fn env(pairs: &[(&str, &str)]) -> EnvFn {
        let m: BTreeMap<String, String> = pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        Arc::new(move |n| m.get(n).cloned())
    }

    #[test]
    fn environment_keys_need_permission() {
        let s = spec("api.example.com", "AWS_SECRET_ACCESS_KEY");
        let hosts = vec!["api.example.com".to_owned()];
        let k = Keys::new(env(&[("AWS_SECRET_ACCESS_KEY", "shh")]));
        let e = k.resolve(&s, &hosts, &[]).unwrap_err();
        assert!(e.contains("EZT_DATA_KEYS") && !e.contains("shh"), "{e}");
        let k = Keys::new(env(&[("AWS_SECRET_ACCESS_KEY", "shh"), ("EZT_DATA_KEYS", "AWS_SECRET_ACCESS_KEY")]));
        assert_eq!(k.resolve(&s, &hosts, &[]).unwrap()["AWS_SECRET_ACCESS_KEY"], "shh");
        let k = Keys::new(env(&[])).with_explicit("AWS_SECRET_ACCESS_KEY", "given");
        assert_eq!(k.resolve(&s, &hosts, &[]).unwrap()["AWS_SECRET_ACCESS_KEY"], "given");
    }

    #[test]
    fn no_provider_reads_an_environment_key_unasked_unless_the_user_set_its_address() {
        let s = spec("api.example.com", "DEMO_KEY");
        let k = Keys::new(env(&[("DEMO_KEY", "v")]));
        assert!(k.resolve(&s, &["api.example.com".to_owned()], &[]).is_err());
        assert!(k.resolve(&s, &["127.0.0.1:9".to_owned()], &["127.0.0.1:9".to_owned()]).is_ok(), "a URL the user set in their environment counts");
    }

    #[test]
    fn saved_keys_stay_with_the_host_they_were_entered_for() {
        let config = crate::config::MemoryConfig::new();
        let store = SecretStore::new(config.clone());
        store.set("p", "DEMO_KEY", "abc", "api.example.com").unwrap();
        let k = Keys::new(env(&[])).with_store(store.clone());
        let s = spec("api.example.com", "DEMO_KEY");
        assert_eq!(k.resolve(&s, &["api.example.com".into()], &[]).unwrap()["DEMO_KEY"], "abc");
        let e = k.resolve(&s, &["evil.example.net".into()], &[]).unwrap_err();
        assert!(e.contains("set it again") && !e.contains("abc"), "{e}");
        store.remove("p", None).unwrap();
        assert_eq!(config.get(crate::config::KEYS, "p").unwrap(), None, "an empty record is removed");
        assert!(k.resolve(&s, &["api.example.com".into()], &[]).is_err());
        assert_eq!(k.status(&s, &["api.example.com".into()], &[])[0].origin, None);
    }

    #[test]
    fn settings_can_name_an_environment_variable_or_a_file_instead_of_the_value() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::config::MemoryConfig::new();
        let store = SecretStore::new(config.clone());
        let s = spec("api.example.com", "DEMO_KEY");
        let here = ["api.example.com".to_owned()];
        // Naming the variable in the settings is the user's permission for this provider.
        store.set_source("p", "DEMO_KEY", &KeySource::Env("MY_TOKEN".into()), "api.example.com").unwrap();
        let k = Keys::new(env(&[("MY_TOKEN", "from-env")])).with_store(store.clone());
        assert_eq!(k.resolve(&s, &here, &[]).unwrap()["DEMO_KEY"], "from-env");
        let st = &k.status(&s, &here, &[])[0];
        assert_eq!((st.origin, st.source.as_deref()), (Some(KeyOrigin::Environment), Some("environment variable MY_TOKEN")));
        let unset = Keys::new(env(&[])).with_store(store.clone());
        assert!(unset.resolve(&s, &here, &[]).unwrap_err().contains("MY_TOKEN is not set"));
        // Elsewhere it is not read.
        assert!(k.resolve(&s, &["evil.example.net".into()], &[]).is_err());

        let file = dir.path().join("token.txt");
        std::fs::write(&file, "  from-file\n").unwrap();
        store.set_source("p", "DEMO_KEY", &KeySource::File(file.to_str().unwrap().into()), "api.example.com").unwrap();
        assert_eq!(k.resolve(&s, &here, &[]).unwrap()["DEMO_KEY"], "from-file");
        assert_eq!(k.status(&s, &here, &[])[0].origin, Some(KeyOrigin::File));
        let stored = config.get(crate::config::KEYS, "p").unwrap().unwrap().to_string();
        assert!(!stored.contains("from-file"), "only the path is kept");

        for bad in [KeySource::File("relative/token".into()), KeySource::File("/a/../etc/passwd".into()), KeySource::Env("lower".into()), KeySource::Store(" ".into())] {
            assert!(store.set_source("p", "DEMO_KEY", &bad, "api.example.com").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_saved_value_is_kept_as_a_secret_and_the_record_only_refers_to_it() {
        let config = crate::config::MemoryConfig::new();
        let store = SecretStore::new(config.clone());
        store.set("p", "DEMO_KEY", "abc", "api.example.com").unwrap();
        let record = config.get(crate::config::KEYS, "p").unwrap().unwrap();
        assert_eq!(record, json!({"DEMO_KEY": {"value": {"$secret": "data_provider/p/DEMO_KEY"}, "host": "api.example.com"}}));
        assert!(check_record(&record).is_ok());
        assert_eq!(config.secret("data_provider/p/DEMO_KEY").unwrap().as_deref(), Some("abc"));
        // Switching to a variable drops the saved value.
        store.set_source("p", "DEMO_KEY", &KeySource::Env("MY_TOKEN".into()), "api.example.com").unwrap();
        assert_eq!(config.secret("data_provider/p/DEMO_KEY").unwrap(), None);
        store.set("p", "DEMO_KEY", "abc", "api.example.com").unwrap();
        store.remove("p", Some("DEMO_KEY")).unwrap();
        assert_eq!(config.secret("data_provider/p/DEMO_KEY").unwrap(), None, "removing a key removes its secret");
        // A missing secret is reported, not treated as an empty key.
        store.set("p", "DEMO_KEY", "abc", "api.example.com").unwrap();
        config.delete_secret("data_provider/p/DEMO_KEY").unwrap();
        let k = Keys::new(env(&[])).with_store(store);
        let e = k.resolve(&spec("api.example.com", "DEMO_KEY"), &["api.example.com".into()], &[]).unwrap_err();
        assert!(e.contains("set it again"), "{e}");
    }

    #[test]
    fn key_records_never_hold_values() {
        for bad in [
            json!({"K": {"value": "plain-secret", "host": "a.example"}}),
            json!({"K": {"host": "a.example"}}),
            json!({"K": {"env": "A", "file": "/k", "host": "a.example"}}),
            json!({"K": {"env": "A"}}),
            json!({"k": {"env": "A", "host": "a.example"}}),
            json!({"K": {"file": "relative", "host": "a.example"}}),
            json!({"K": {"env": "A", "host": "a.example", "extra": 1}}),
        ] {
            assert!(check_record(&bad).is_err(), "{bad}");
        }
        assert!(check_record(&json!({"K": {"file": "/etc/k", "host": "a.example,b.example"}})).is_ok());
    }
}
