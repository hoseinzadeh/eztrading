//! Where provider mappings, connections and keys are kept.
//!
//! Nothing is built in: every provider mapping and every connection is a
//! record in a [`ConfigStore`], added by importing JSON or from the settings
//! page. The registry only talks to these traits, so the database layer can
//! back them (the generic config store of the database work plugs in here).
//!
//! Two stores ship:
//! - [`MemoryStore`], for tests and for embedding;
//! - [`DocumentStore`], one JSON document per record under a folder the
//!   server owns. It stands in until the database layer's config store is
//!   available, and has the same shape (kind, name, JSON value), so moving
//!   the records over is a copy.
//!
//! Keys are not config: they go in a [`SecretStore`], which can only be
//! written, read back by the server itself, and removed.

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Record kinds the inference registry uses.
pub const PROVIDER: &str = "inference_provider";
pub const CONNECTION: &str = "inference_connection";

const MAX_RECORD_BYTES: u64 = 256 * 1024;

/// Named JSON records, grouped by kind.
pub trait ConfigStore: Send + Sync {
    /// Every record of a kind, sorted by name.
    fn list(&self, kind: &str) -> Result<Vec<(String, Value)>, String>;
    fn get(&self, kind: &str, name: &str) -> Result<Option<Value>, String>;
    /// Adds or replaces a record.
    fn put(&self, kind: &str, name: &str, value: &Value) -> Result<(), String>;
    /// Removes a record; `false` if there was none.
    fn delete(&self, kind: &str, name: &str) -> Result<bool, String>;
    /// Where the records are kept, in words for the settings page.
    fn describe(&self) -> String {
        "memory (not kept after a restart)".into()
    }
}

/// API keys, by name (such as `inference/<connection>/api_key`). Never
/// listed, never sent to a browser.
pub trait SecretStore: Send + Sync {
    fn get(&self, id: &str) -> Option<String>;
    fn put(&self, id: &str, secret: &str) -> Result<(), String>;
    fn delete(&self, id: &str);
}

fn safe(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn check(kind: &str, name: &str) -> Result<(), String> {
    if !safe(kind) {
        return Err(format!("`{kind}` is not a valid record kind"));
    }
    if !safe(name) {
        return Err(format!("`{name}` is not a valid name (letters, digits, - and _)"));
    }
    Ok(())
}

// ---- in memory ----

#[derive(Default)]
pub struct MemoryStore {
    records: Mutex<BTreeMap<(String, String), Value>>,
}

impl ConfigStore for MemoryStore {
    fn list(&self, kind: &str) -> Result<Vec<(String, Value)>, String> {
        Ok(self.records.lock().unwrap().iter().filter(|((k, _), _)| k == kind).map(|((_, n), v)| (n.clone(), v.clone())).collect())
    }
    fn get(&self, kind: &str, name: &str) -> Result<Option<Value>, String> {
        Ok(self.records.lock().unwrap().get(&(kind.to_owned(), name.to_owned())).cloned())
    }
    fn put(&self, kind: &str, name: &str, value: &Value) -> Result<(), String> {
        check(kind, name)?;
        self.records.lock().unwrap().insert((kind.to_owned(), name.to_owned()), value.clone());
        Ok(())
    }
    fn delete(&self, kind: &str, name: &str) -> Result<bool, String> {
        Ok(self.records.lock().unwrap().remove(&(kind.to_owned(), name.to_owned())).is_some())
    }
}

#[derive(Default)]
pub struct MemorySecrets {
    secrets: Mutex<BTreeMap<String, String>>,
}

impl SecretStore for MemorySecrets {
    fn get(&self, id: &str) -> Option<String> {
        self.secrets.lock().unwrap().get(id).cloned()
    }
    fn put(&self, id: &str, secret: &str) -> Result<(), String> {
        self.secrets.lock().unwrap().insert(id.to_owned(), secret.to_owned());
        Ok(())
    }
    fn delete(&self, id: &str) {
        self.secrets.lock().unwrap().remove(id);
    }
}

// ---- documents on disk ----

/// One JSON document per record: `<root>/<kind>/<name>.json`, written
/// atomically. The folder belongs to the server; nothing outside it is read,
/// and no file is loaded unless a record was saved there.
pub struct DocumentStore {
    root: PathBuf,
    lock: Mutex<()>,
}

impl DocumentStore {
    pub fn new(root: &Path) -> Self {
        DocumentStore { root: root.to_owned(), lock: Mutex::new(()) }
    }
    fn path(&self, kind: &str, name: &str) -> PathBuf {
        self.root.join(kind).join(format!("{name}.json"))
    }
}

impl ConfigStore for DocumentStore {
    fn list(&self, kind: &str) -> Result<Vec<(String, Value)>, String> {
        check(kind, "x")?;
        let _g = self.lock.lock().unwrap();
        let mut out = vec![];
        let Ok(rd) = std::fs::read_dir(self.root.join(kind)) else { return Ok(out) };
        for e in rd.flatten() {
            let p = e.path();
            let Some(name) = p.file_stem().map(|s| s.to_string_lossy().into_owned()) else { continue };
            if p.extension().map_or(true, |x| x != "json") || !safe(&name) {
                continue;
            }
            if !e.metadata().map_or(false, |m| m.is_file() && m.len() <= MAX_RECORD_BYTES) {
                continue;
            }
            if let Some(v) = std::fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str(&t).ok()) {
                out.push((name, v));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }
    fn get(&self, kind: &str, name: &str) -> Result<Option<Value>, String> {
        check(kind, name)?;
        let _g = self.lock.lock().unwrap();
        match std::fs::read_to_string(self.path(kind, name)) {
            Ok(t) => serde_json::from_str(&t).map(Some).map_err(|e| format!("{kind}/{name}: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
    fn put(&self, kind: &str, name: &str, value: &Value) -> Result<(), String> {
        check(kind, name)?;
        let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())? + "\n";
        if text.len() as u64 > MAX_RECORD_BYTES {
            return Err(format!("the record is larger than {MAX_RECORD_BYTES} bytes"));
        }
        let _g = self.lock.lock().unwrap();
        let path = self.path(kind, name);
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
    }
    fn describe(&self) -> String {
        format!("files in {} (no database is set up)", self.root.display())
    }
    fn delete(&self, kind: &str, name: &str) -> Result<bool, String> {
        check(kind, name)?;
        let _g = self.lock.lock().unwrap();
        match std::fs::remove_file(self.path(kind, name)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Keys in a folder of their own, one file each, readable only by the
/// server's user (mode 0600) and ignored by git.
pub struct FileSecrets {
    dir: PathBuf,
}

impl FileSecrets {
    pub fn new(dir: &Path) -> Self {
        FileSecrets { dir: dir.to_owned() }
    }
    /// `inference/brain/api_key` is kept as `inference--brain--api_key.json`.
    fn path(&self, id: &str) -> Option<PathBuf> {
        let parts: Vec<&str> = id.split('/').collect();
        (parts.len() <= 4 && parts.iter().all(|p| safe(p) && !p.contains("--"))).then(|| self.dir.join(format!("{}.json", parts.join("--"))))
    }
}

impl SecretStore for FileSecrets {
    fn get(&self, id: &str) -> Option<String> {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(self.path(id)?).ok()?).ok()?;
        v.get("secret").and_then(Value::as_str).map(str::to_owned)
    }
    fn put(&self, id: &str, secret: &str) -> Result<(), String> {
        let path = self.path(id).ok_or("not a valid secret id")?;
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let ignore = self.dir.join(".gitignore");
        if !ignore.exists() {
            let _ = std::fs::write(ignore, "*\n");
        }
        let text = serde_json::json!({ "secret": secret }).to_string();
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
    fn delete(&self, id: &str) {
        if let Some(p) = self.path(id) {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn exercise(s: &dyn ConfigStore) {
        assert!(s.list("k").unwrap().is_empty());
        s.put("k", "b", &json!({"x": 2})).unwrap();
        s.put("k", "a", &json!({"x": 1})).unwrap();
        s.put("other", "a", &json!(0)).unwrap();
        assert_eq!(s.list("k").unwrap(), vec![("a".into(), json!({"x": 1})), ("b".into(), json!({"x": 2}))]);
        assert_eq!(s.get("k", "a").unwrap(), Some(json!({"x": 1})));
        assert!(s.put("k", "../x", &json!(1)).is_err());
        assert!(s.delete("k", "a").unwrap());
        assert!(!s.delete("k", "a").unwrap());
        assert_eq!(s.get("k", "a").unwrap(), None);
    }

    #[test]
    fn stores_keep_records_by_kind_and_name() {
        exercise(&MemoryStore::default());
        let dir = tempfile::tempdir().unwrap();
        exercise(&DocumentStore::new(dir.path()));
    }

    #[test]
    fn file_secrets_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let s = FileSecrets::new(&dir.path().join("s"));
        s.put("a", "k1").unwrap();
        assert_eq!(s.get("a").as_deref(), Some("k1"));
        s.put("inference/b/api_key", "k2").unwrap();
        assert!(dir.path().join("s/inference--b--api_key.json").exists());
        assert_eq!(s.get("inference/b/api_key").as_deref(), Some("k2"));
        assert_eq!(std::fs::read_to_string(dir.path().join("s/.gitignore")).unwrap(), "*\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.path().join("s/a.json")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        s.delete("a");
        assert_eq!(s.get("a"), None);
        assert!(s.put("../a", "x").is_err());
    }
}
