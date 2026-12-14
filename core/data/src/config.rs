//! Where provider mappings and key settings are kept.
//!
//! Nothing is built in: every provider is a record the user added, by importing a JSON file or
//! from the dashboard. Records are JSON documents grouped by kind ([`PROVIDERS`], [`KEYS`]) and
//! named within it; secret values (API keys the user saved) are kept apart from the records, by
//! name, and a record only refers to them as `{"$secret": "name"}`.
//!
//! [`ConfigSource`] is the one interface the rest of this crate uses. The platform database
//! implements it (`com::db::DataConfig`: records in the database, secrets encrypted with the
//! master key); [`MemoryConfig`] is for tests.

use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Provider mappings, one record per provider, named after it.
pub const PROVIDERS: &str = "data_provider";
/// Where each provider's keys come from, one record per provider (see [`crate::keys::SecretStore`]).
pub const KEYS: &str = "data_provider_keys";
/// Which provider and symbols the cluster's data server uses (one record, [`DATA_SERVER_NAME`]:
/// `{"provider": name, "symbols": [..]}`). Without it the data server does what it was started with.
pub const DATA_SERVER: &str = "data_server";
pub const DATA_SERVER_NAME: &str = "default";
/// The key that marks a secret reference in a record: `{"$secret": "name"}`.
pub const SECRET_REF: &str = "$secret";
/// The `format` of an import file holding records of any kind (see [`ConfigSource::import`]).
pub const IMPORT_FORMAT: &str = "eztrading-config";

/// The name a provider's saved key value is kept under.
pub fn secret_name(provider: &str, key: &str) -> String {
    format!("{PROVIDERS}/{provider}/{key}")
}

/// A store of named JSON records, grouped by kind, and of secret values kept apart from them.
pub trait ConfigSource: Send + Sync {
    /// Names of the records of a kind, sorted.
    fn list(&self, kind: &str) -> Result<Vec<String>, String>;
    fn get(&self, kind: &str, name: &str) -> Result<Option<Value>, String>;
    /// Creates or replaces a record. A record must not hold secret values, only references.
    fn put(&self, kind: &str, name: &str, value: &Value) -> Result<(), String>;
    /// Removes a record; false if there was none.
    fn delete(&self, kind: &str, name: &str) -> Result<bool, String>;

    /// A saved secret's value.
    fn secret(&self, name: &str) -> Result<Option<String>, String>;
    /// Saves a secret value (the database encrypts it).
    fn set_secret(&self, name: &str, value: &str) -> Result<(), String>;
    /// Removes a secret; false if there was none.
    fn delete_secret(&self, name: &str) -> Result<bool, String>;

    /// Loads an import file (`{"format": "eztrading-config", "version": 1, "configs": [{"kind",
    /// "name", "body"}], "secrets": {name: value | {"env": VAR} | {"file": path}}}`): all of it
    /// or none of it. The caller has checked the records.
    fn import(&self, doc: &Value) -> Result<(), String>;

    /// Where the records are kept, in words (no secrets).
    fn describe(&self) -> String;
}

pub type Config = Arc<dyn ConfigSource>;

fn check(kind: &str, name: &str) -> Result<(), String> {
    let kind_ok = !kind.is_empty() && kind.len() <= 64 && kind.starts_with(|c: char| c.is_ascii_lowercase()) && kind.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.'));
    if !kind_ok {
        return Err(format!("`{kind}` is not a record kind"));
    }
    if name.is_empty() || name.len() > 120 || name.trim() != name || name.chars().any(|c| c.is_control()) {
        return Err(format!("`{name}` is not a record name"));
    }
    Ok(())
}

/// The records and secrets of an import file, after reading `{"env"}` and `{"file"}` secrets.
pub type ImportParts = (Vec<(String, String, Value)>, Vec<(String, String)>);

/// Reads an import file (see [`ConfigSource::import`]).
pub fn parse_import(doc: &Value) -> Result<ImportParts, String> {
    let o = doc.as_object().ok_or("an import file is a JSON object")?;
    if o.get("format").and_then(Value::as_str) != Some(IMPORT_FORMAT) {
        return Err(format!("an import file needs \"format\": \"{IMPORT_FORMAT}\""));
    }
    let mut records = vec![];
    for c in o.get("configs").and_then(Value::as_array).into_iter().flatten() {
        let field = |k: &str| c.get(k).and_then(Value::as_str).map(str::to_owned).ok_or_else(|| format!("each entry of `configs` needs a `{k}`"));
        let (kind, name) = (field("kind")?, field("name")?);
        check(&kind, &name)?;
        records.push((kind, name, c.get("body").cloned().ok_or("each entry of `configs` needs a `body`")?));
    }
    let mut secrets = vec![];
    if let Some(m) = o.get("secrets").and_then(Value::as_object) {
        for (name, src) in m {
            let value = match src {
                Value::String(v) => v.clone(),
                Value::Object(s) if s.len() == 1 && s.contains_key("env") => {
                    let var = s["env"].as_str().unwrap_or_default();
                    std::env::var(var).ok().filter(|v| !v.trim().is_empty()).ok_or_else(|| format!("secret `{name}`: the environment variable {var} is not set"))?
                }
                Value::Object(s) if s.len() == 1 && s.contains_key("file") => {
                    let p = s["file"].as_str().unwrap_or_default();
                    crate::keys::read_secret_file(p).ok_or_else(|| format!("secret `{name}`: cannot read the file {p} (an absolute path, at most 16 KiB)"))?
                }
                _ => return Err(format!("secret `{name}`: give a value, {{\"env\": VAR}} or {{\"file\": path}}")),
            };
            secrets.push((name.clone(), value.trim().to_owned()));
        }
    }
    Ok((records, secrets))
}

/// Records and secrets kept in memory, for tests.
#[derive(Default)]
pub struct MemoryConfig {
    records: Mutex<BTreeMap<(String, String), Value>>,
    secrets: Mutex<BTreeMap<String, String>>,
}

impl MemoryConfig {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
}

impl ConfigSource for MemoryConfig {
    fn list(&self, kind: &str) -> Result<Vec<String>, String> {
        Ok(self.records.lock().unwrap().keys().filter(|(k, _)| k == kind).map(|(_, n)| n.clone()).collect())
    }

    fn get(&self, kind: &str, name: &str) -> Result<Option<Value>, String> {
        check(kind, name)?;
        Ok(self.records.lock().unwrap().get(&(kind.to_owned(), name.to_owned())).cloned())
    }

    fn put(&self, kind: &str, name: &str, value: &Value) -> Result<(), String> {
        check(kind, name)?;
        self.records.lock().unwrap().insert((kind.to_owned(), name.to_owned()), value.clone());
        Ok(())
    }

    fn delete(&self, kind: &str, name: &str) -> Result<bool, String> {
        check(kind, name)?;
        Ok(self.records.lock().unwrap().remove(&(kind.to_owned(), name.to_owned())).is_some())
    }

    fn secret(&self, name: &str) -> Result<Option<String>, String> {
        Ok(self.secrets.lock().unwrap().get(name).cloned())
    }

    fn set_secret(&self, name: &str, value: &str) -> Result<(), String> {
        self.secrets.lock().unwrap().insert(name.to_owned(), value.to_owned());
        Ok(())
    }

    fn delete_secret(&self, name: &str) -> Result<bool, String> {
        Ok(self.secrets.lock().unwrap().remove(name).is_some())
    }

    fn import(&self, doc: &Value) -> Result<(), String> {
        let (records, secrets) = parse_import(doc)?;
        let mut r = self.records.lock().unwrap();
        for (kind, name, body) in records {
            r.insert((kind, name), body);
        }
        self.secrets.lock().unwrap().extend(secrets);
        Ok(())
    }

    fn describe(&self) -> String {
        "memory".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn memory_store_keeps_records_and_secrets_apart() {
        let c = MemoryConfig::new();
        assert_eq!(c.list(PROVIDERS).unwrap(), Vec::<String>::new());
        c.put(PROVIDERS, "p", &json!({"a": 1})).unwrap();
        assert_eq!(c.list(PROVIDERS).unwrap(), vec!["p"]);
        assert_eq!(c.get(PROVIDERS, "p").unwrap(), Some(json!({"a": 1})));
        assert!(c.put(PROVIDERS, " p", &json!({})).is_err());
        assert!(c.put("Bad Kind", "p", &json!({})).is_err());
        c.set_secret("s", "v").unwrap();
        assert_eq!(c.secret("s").unwrap().as_deref(), Some("v"));
        assert!(c.delete_secret("s").unwrap());
        assert!(c.delete(PROVIDERS, "p").unwrap());
        assert!(!c.delete(PROVIDERS, "p").unwrap());
    }

    #[test]
    fn import_files_need_the_format_and_read_secrets_from_values_or_files() {
        assert!(parse_import(&json!({"configs": []})).unwrap_err().contains("format"));
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("k");
        std::fs::write(&f, "from-file\n").unwrap();
        let doc = json!({"format": IMPORT_FORMAT, "version": 1,
            "configs": [{"kind": PROVIDERS, "name": "p", "body": {}}],
            "secrets": {"a": "plain", "b": {"file": f.display().to_string()}}});
        let (records, secrets) = parse_import(&doc).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(secrets, vec![("a".into(), "plain".into()), ("b".into(), "from-file".into())]);
        let e = parse_import(&json!({"format": IMPORT_FORMAT, "secrets": {"x": {"env": "EZT_TEST_SURELY_UNSET_VARIABLE"}}})).unwrap_err();
        assert!(e.contains("not set"), "{e}");
    }
}
