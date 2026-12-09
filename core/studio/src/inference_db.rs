//! AI provider mappings, connections and their keys in the platform database.
//!
//! Records are the database's configuration records (kinds `inference_provider`
//! and `inference_connection`), so they show up in `ezt-db list`, export and
//! import like every other configuration. Keys are the database's secrets,
//! encrypted with the master key, named `inference/<connection>/api_key`, and
//! a connection's record refers to its key as `{"$secret": ...}`.
//!
//! With no database set up, Studio keeps the same records as files in the
//! workspace instead ([`ezt_inference::store::DocumentStore`]) and says so.

use com::db::configs::{register_kind, KindSpec};
use com::db::{Configs, DbConfig, MasterKey, Store, Vault};
use ezt_inference::store::{CONNECTION, PROVIDER};
use ezt_inference::{ConfigStore, Registry, SecretStore};
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// The AI records and keys in one database.
pub struct DbInference {
    db: Mutex<Box<dyn Store>>,
    vault: Option<Vault>,
    place: String,
    no_key: String,
}

impl DbInference {
    /// Opens the database `cfg` describes, with its master key if one is set.
    pub fn open(cfg: &DbConfig) -> Result<Self, String> {
        let cfg = cfg.clone().normalized().map_err(|e| e.to_string())?;
        let db = com::db::open(&cfg).map_err(|e| e.to_string())?;
        let vault = match MasterKey::load(&cfg).map_err(|e| e.to_string())? {
            Some(k) => Some(Vault::new(k).with_previous(MasterKey::load_previous().map_err(|e| e.to_string())?)),
            None => None,
        };
        Ok(Self::new(db, vault, cfg.to_url(), com::db::vault::no_key_help(&cfg)))
    }

    pub fn new(db: Box<dyn Store>, vault: Option<Vault>, place: String, no_key: String) -> Self {
        DbInference { db: Mutex::new(db), vault, place, no_key }
    }

    fn with<T>(&self, f: impl FnOnce(&mut Configs) -> com::db::DbResult<T>) -> Result<T, String> {
        let mut db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut configs = match &self.vault {
            Some(v) => Configs::with_vault(db.as_mut(), v.clone()),
            None => Configs::new(db.as_mut()),
        };
        f(&mut configs).map_err(|e| e.to_string())
    }
}

impl ConfigStore for DbInference {
    fn list(&self, kind: &str) -> Result<Vec<(String, Value)>, String> {
        let mut out: Vec<(String, Value)> = self.with(|c| c.list(Some(kind)))?.into_iter().map(|r| (r.name, r.body)).collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }
    fn get(&self, kind: &str, name: &str) -> Result<Option<Value>, String> {
        Ok(self.with(|c| c.get(kind, name))?.map(|r| r.body))
    }
    fn put(&self, kind: &str, name: &str, value: &Value) -> Result<(), String> {
        self.with(|c| c.put(kind, name, value, None)).map(|_| ())
    }
    fn delete(&self, kind: &str, name: &str) -> Result<bool, String> {
        self.with(|c| c.delete(kind, name))
    }
    fn describe(&self) -> String {
        match &self.vault {
            Some(v) => format!("the database {} (keys encrypted with master key {})", self.place, v.key_id()),
            None => format!("the database {} (no master key is set, so keys can't be saved)", self.place),
        }
    }
}

impl SecretStore for DbInference {
    fn get(&self, name: &str) -> Option<String> {
        self.vault.as_ref()?;
        self.with(|c| c.secret(name)).ok().flatten()
    }
    fn put(&self, name: &str, secret: &str) -> Result<(), String> {
        if self.vault.is_none() {
            return Err(self.no_key.clone());
        }
        self.with(|c| c.set_secret(name, secret)).map(|_| ())
    }
    fn delete(&self, name: &str) {
        let _ = self.with(|c| c.delete_secret(name));
    }
}

/// Registers the two kinds with the database layer, so a bad record is
/// refused when it is saved or imported, by Studio or anything else in this
/// process that writes configuration.
pub fn register_kinds() {
    let _ = register_kind(KindSpec {
        kind: PROVIDER.into(),
        label: "AI provider mappings".into(),
        help: "How to call one kind of inference API: address, headers, request body and where the answer is.".into(),
        validate: Some(Arc::new(ezt_inference::registry::check_provider_body)),
    });
    let _ = register_kind(KindSpec {
        kind: CONNECTION.into(),
        label: "AI connections".into(),
        help: "A provider mapping with a model, instructions and limits, for strategies' AI calls.".into(),
        validate: Some(Arc::new(ezt_inference::registry::check_connection_body)),
    });
}

/// The registry Studio uses: in the database when one is set up, otherwise
/// files in the workspace.
pub fn registry(workspace: &Path, db: Option<&DbConfig>, env: ezt_inference::registry::EnvFn) -> Result<Registry, String> {
    register_kinds();
    match db {
        Some(cfg) => {
            let store = Arc::new(DbInference::open(cfg).map_err(|e| format!("cannot keep AI connections in the database {}: {e}", cfg.to_url()))?);
            Ok(Registry::new(store.clone(), store, env))
        }
        None => Ok(Registry::in_workspace(workspace, env)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn db(dir: &Path, key: bool) -> DbInference {
        let url = format!("sqlite://{}/ez.db", dir.display());
        let cfg = DbConfig::from_url(&url).unwrap().normalized().unwrap();
        let vault = key.then(|| Vault::new(MasterKey::from_bytes([7; 32])));
        DbInference::new(com::db::open(&cfg).unwrap(), vault, url, "set a master key".into())
    }

    #[test]
    fn ai_records_and_keys_live_in_the_database() {
        register_kinds();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(db(dir.path(), true));
        let reg = Registry::new(store.clone(), store.clone(), Arc::new(|_: &str| None));
        reg.import(&serde_json::from_str(include_str!("../../../examples/inference-providers/openai-chat.json")).unwrap()).unwrap();
        let conn: ezt_inference::ConnectionConfig = serde_json::from_value(json!({"name": "gpt", "provider": "openai-chat", "model": "m"})).unwrap();
        reg.save(&conn, Some("sk-in-db"), false).unwrap();
        assert_eq!(reg.view(&conn)["key_source"], "saved");
        assert!(reg.storage().contains("the database"));

        // The record refers to the key; the key is sealed, not stored in the record.
        let mut raw = com::db::open(&DbConfig::from_url(&format!("sqlite://{}/ez.db", dir.path().display())).unwrap().normalized().unwrap()).unwrap();
        let rec = raw.config_get(CONNECTION, "gpt").unwrap().unwrap();
        assert_eq!(rec.body["api_key"], json!({"$secret": "inference/gpt/api_key"}));
        assert!(!rec.body.to_string().contains("sk-in-db"));
        assert_eq!(raw.secret_list().unwrap().iter().map(|s| s.name.clone()).collect::<Vec<_>>(), vec!["inference/gpt/api_key"]);

        // The database itself refuses a bad record of these kinds.
        let mut configs = Configs::new(raw.as_mut());
        assert!(configs.put(CONNECTION, "bad", &json!({"name": "bad", "provider": "x", "model": "m", "api_key": "plain"}), None).is_err());
        assert!(configs.put(PROVIDER, "bad", &json!({"name": "bad"}), None).is_err());

        // The example connection file imports as is through the database's own import
        // (its key comes from the environment there, which Studio's import endpoint never reads).
        let file: Value = serde_json::from_str(include_str!("../../../examples/inference-connection.json")).unwrap();
        let mut no_secrets = file.clone();
        no_secrets.as_object_mut().unwrap().remove("secrets");
        reg.import(&serde_json::from_str(include_str!("../../../examples/inference-providers/anthropic.json")).unwrap()).unwrap();
        let rep = Configs::new(raw.as_mut()).import(&no_secrets, com::db::ImportMode::Replace, false).unwrap();
        assert_eq!(rep.missing_secrets, vec!["inference/brain/api_key"]);
        assert!(reg.get("brain").is_some_and(|c| c.default));
        assert!(reg.import(&file).unwrap_err().contains("ezt-db import"));

        // A second Studio on the same database sees the same connection and key.
        let again = Arc::new(db(dir.path(), true));
        let reg2 = Registry::new(again.clone(), again, Arc::new(|_: &str| None));
        assert_eq!(reg2.view(&reg2.get("gpt").unwrap())["key_source"], "saved");
        reg2.delete("gpt").unwrap();
        assert!(reg.get("gpt").is_none());
    }

    #[test]
    fn without_a_master_key_records_work_and_keys_are_refused() {
        register_kinds();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(db(dir.path(), false));
        let reg = Registry::new(store.clone(), store, Arc::new(|_: &str| None));
        reg.import(&serde_json::from_str(include_str!("../../../examples/inference-providers/ollama.json")).unwrap()).unwrap();
        reg.import(&json!({"name": "local", "provider": "ollama", "model": "m"})).unwrap();
        assert!(reg.get("local").is_some());
        let conn = reg.get("local").unwrap();
        assert!(reg.save(&conn, Some("k"), false).unwrap_err().contains("master key"));
        assert!(reg.storage().contains("no master key"));
    }
}
