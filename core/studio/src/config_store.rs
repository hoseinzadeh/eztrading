//! Where configuration documents live, such as brokerage mappings: named JSON documents of a
//! kind.
//!
//! Nothing is built in. Studio starts with an empty store, and documents get there by
//! importing JSON files (`ezt-studio --import <file or folder>`, or `POST
//! /api/brokers/import`) or from the dashboard. Code only talks to [`ConfigStore`]:
//! [`DbConfigStore`] keeps the documents as records in the platform database (`--db-url`), shared
//! with the servers and with `ezt-db import`; without a database, [`FileConfig`] keeps them in
//! one JSON file in the workspace's `.studio/` folder.

use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Named JSON documents, grouped by kind (`broker_mapping`, ...).
pub trait ConfigStore: Send + Sync {
    /// The names of every document of `kind`, sorted.
    fn list(&self, kind: &str) -> Result<Vec<String>, String>;
    fn get(&self, kind: &str, name: &str) -> Result<Option<Value>, String>;
    /// Adds or replaces a document.
    fn put(&self, kind: &str, name: &str, doc: &Value) -> Result<(), String>;
    /// Removes a document; false if there was none.
    fn delete(&self, kind: &str, name: &str) -> Result<bool, String>;
    /// Where the documents are kept, in words (for the page and the logs).
    fn describe(&self) -> String;
}

type Docs = BTreeMap<String, BTreeMap<String, Value>>;

/// Kept in memory only (tests, or a throwaway server).
#[derive(Default)]
pub struct MemoryConfig(Mutex<Docs>);

impl MemoryConfig {
    pub fn new() -> Self {
        Self::default()
    }
}

impl ConfigStore for MemoryConfig {
    fn list(&self, kind: &str) -> Result<Vec<String>, String> {
        Ok(self.0.lock().unwrap().get(kind).map(|m| m.keys().cloned().collect()).unwrap_or_default())
    }
    fn get(&self, kind: &str, name: &str) -> Result<Option<Value>, String> {
        Ok(self.0.lock().unwrap().get(kind).and_then(|m| m.get(name)).cloned())
    }
    fn put(&self, kind: &str, name: &str, doc: &Value) -> Result<(), String> {
        self.0.lock().unwrap().entry(kind.into()).or_default().insert(name.into(), doc.clone());
        Ok(())
    }
    fn delete(&self, kind: &str, name: &str) -> Result<bool, String> {
        Ok(self.0.lock().unwrap().get_mut(kind).is_some_and(|m| m.remove(name).is_some()))
    }
    fn describe(&self) -> String {
        "memory (not saved)".into()
    }
}

/// One JSON file (`{"kind": {"name": document}}`), rewritten whole on each change through a
/// temporary file, so a crash never leaves half a file. A stand-in until the database layer
/// provides a configuration store.
pub struct FileConfig {
    path: PathBuf,
    lock: Mutex<()>,
}

impl FileConfig {
    /// The workspace's store: `.studio/config.json` (the folder gets a `.gitignore`).
    pub fn in_workspace(workspace: &Path) -> Self {
        Self::at(&workspace.join(".studio").join("config.json"))
    }

    pub fn at(path: &Path) -> Self {
        Self { path: path.to_owned(), lock: Mutex::new(()) }
    }

    fn load(&self) -> Result<Docs, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{} is not a valid configuration file: {e}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Docs::new()),
            Err(e) => Err(format!("cannot read {}: {e}", self.path.display())),
        }
    }

    fn save(&self, docs: &Docs) -> Result<(), String> {
        let dir = self.path.parent().ok_or("the configuration file has no folder")?;
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let ignore = dir.join(".gitignore");
        if !ignore.exists() {
            let _ = std::fs::write(&ignore, "*\n");
        }
        let tmp = self.path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(docs).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        // no secret values are kept here, but account numbers may be: owner-only, like the settings
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| format!("cannot write {}: {e}", self.path.display()))
    }
}

impl ConfigStore for FileConfig {
    fn list(&self, kind: &str) -> Result<Vec<String>, String> {
        let _g = self.lock.lock().unwrap();
        Ok(self.load()?.get(kind).map(|m| m.keys().cloned().collect()).unwrap_or_default())
    }
    fn get(&self, kind: &str, name: &str) -> Result<Option<Value>, String> {
        let _g = self.lock.lock().unwrap();
        Ok(self.load()?.get(kind).and_then(|m| m.get(name)).cloned())
    }
    fn put(&self, kind: &str, name: &str, doc: &Value) -> Result<(), String> {
        let _g = self.lock.lock().unwrap();
        let mut docs = self.load()?;
        docs.entry(kind.into()).or_default().insert(name.into(), doc.clone());
        self.save(&docs)
    }
    fn delete(&self, kind: &str, name: &str) -> Result<bool, String> {
        let _g = self.lock.lock().unwrap();
        let mut docs = self.load()?;
        let removed = docs.get_mut(kind).is_some_and(|m| m.remove(name).is_some());
        if removed {
            self.save(&docs)?;
        }
        Ok(removed)
    }
    fn describe(&self) -> String {
        format!("the file {}", self.path.display())
    }
}

/// Records in the platform database (`com::db`): a document is the body of the record with that
/// kind and name, checked by the kind's registered validator when saved.
pub struct DbConfigStore {
    db: Mutex<Box<dyn com::db::Store>>,
    place: String,
}

impl DbConfigStore {
    /// Opens the database a config describes (creating its tables if needed).
    pub fn open(cfg: &com::db::DbConfig) -> Result<Self, String> {
        let db = com::db::open(cfg).map_err(|e| format!("cannot open the database {}: {e}", cfg.to_url()))?;
        Ok(Self::new(db, cfg.to_url()))
    }

    /// `place` says where the database is, for [`ConfigStore::describe`] (no password).
    pub fn new(db: Box<dyn com::db::Store>, place: String) -> Self {
        Self { db: Mutex::new(db), place }
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Box<dyn com::db::Store>> {
        self.db.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl ConfigStore for DbConfigStore {
    fn list(&self, kind: &str) -> Result<Vec<String>, String> {
        let mut names: Vec<String> = self.db().config_list(Some(kind)).map_err(|e| e.to_string())?.into_iter().map(|r| r.name).collect();
        names.sort();
        Ok(names)
    }

    fn get(&self, kind: &str, name: &str) -> Result<Option<Value>, String> {
        Ok(self.db().config_get(kind, name).map_err(|e| e.to_string())?.map(|r| r.body))
    }

    fn put(&self, kind: &str, name: &str, doc: &Value) -> Result<(), String> {
        let mut db = self.db();
        com::db::Configs::new(db.as_mut()).put(kind, name, doc, None).map(|_| ()).map_err(|e| e.to_string())
    }

    fn delete(&self, kind: &str, name: &str) -> Result<bool, String> {
        self.db().config_delete(kind, name).map_err(|e| e.to_string())
    }

    fn describe(&self) -> String {
        format!("the database {}", self.place)
    }
}

/// Reads the JSON documents to import from a file or every `*.json` file in a folder (not
/// its subfolders). A file may hold one document or a list of them.
pub fn read_import(path: &Path, max_bytes: u64) -> Result<Vec<Value>, String> {
    let files: Vec<PathBuf> = if path.is_dir() {
        let mut v: Vec<PathBuf> = std::fs::read_dir(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "json"))
            .collect();
        v.sort();
        v
    } else {
        vec![path.to_owned()]
    };
    let mut out = vec![];
    for f in files {
        let len = std::fs::metadata(&f).map_err(|e| format!("cannot read {}: {e}", f.display()))?.len();
        if len > max_bytes {
            return Err(format!("{} is larger than the {max_bytes} bytes allowed", f.display()));
        }
        let text = std::fs::read_to_string(&f).map_err(|e| format!("cannot read {}: {e}", f.display()))?;
        match serde_json::from_str::<Value>(&text).map_err(|e| format!("{} is not valid JSON: {e}", f.display()))? {
            Value::Array(a) => out.extend(a),
            v => out.push(v),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn exercise(s: &dyn ConfigStore) {
        assert!(s.list("a").unwrap().is_empty());
        s.put("a", "y", &json!({"n": 2})).unwrap();
        s.put("a", "x", &json!({"n": 1})).unwrap();
        s.put("b", "x", &json!({"n": 3})).unwrap();
        assert_eq!(s.list("a").unwrap(), ["x", "y"]);
        assert_eq!(s.get("a", "x").unwrap(), Some(json!({"n": 1})));
        s.put("a", "x", &json!({"n": 4})).unwrap();
        assert_eq!(s.get("a", "x").unwrap(), Some(json!({"n": 4})));
        assert!(s.delete("a", "x").unwrap());
        assert!(!s.delete("a", "x").unwrap());
        assert_eq!(s.list("a").unwrap(), ["y"]);
        assert_eq!(s.get("b", "x").unwrap(), Some(json!({"n": 3})));
    }

    #[test]
    fn memory_file_and_database_stores_behave_alike() {
        exercise(&MemoryConfig::new());
        let dir = tempfile::tempdir().unwrap();
        exercise(&FileConfig::in_workspace(dir.path()));
        let cfg = com::db::DbConfig::from_url(&format!("sqlite://{}/ez.db", dir.path().display())).unwrap().normalized().unwrap();
        exercise(&DbConfigStore::open(&cfg).unwrap());
        assert_eq!(DbConfigStore::open(&cfg).unwrap().list("a").unwrap(), ["y"]);
        // what was saved is there for the next server
        let again = FileConfig::in_workspace(dir.path());
        assert_eq!(again.list("a").unwrap(), ["y"]);
        assert!(dir.path().join(".studio/.gitignore").is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.path().join(".studio/config.json")).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn imports_read_a_file_a_list_or_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.json"), r#"{"name": "a"}"#).unwrap();
        std::fs::write(dir.path().join("b.json"), r#"[{"name": "b"}, {"name": "c"}]"#).unwrap();
        std::fs::write(dir.path().join("notes.txt"), "x").unwrap();
        assert_eq!(read_import(dir.path(), 1024).unwrap().len(), 3);
        assert_eq!(read_import(&dir.path().join("a.json"), 1024).unwrap(), [json!({"name": "a"})]);
        assert!(read_import(&dir.path().join("b.json"), 10).unwrap_err().contains("larger"));
    }
}
