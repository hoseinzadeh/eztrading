//! Market-data providers (crate `data`) kept in the platform database.
//!
//! [`DataConfig`] is the database side of `ezt_data::ConfigSource`: provider mappings are records
//! of kind `data_provider`, where each provider's keys come from are records of kind
//! `data_provider_keys`, and key values the user saved are secrets, encrypted with the master key
//! (see [`super::vault`]). Both kinds are registered with checks, so a bad mapping is refused when
//! it is saved or imported (by Studio, the data server or `ezt-db import`), not when prices are
//! due.

use std::sync::{Arc, Mutex};

use ezt_data::config::{KEYS, PROVIDERS};
use serde_json::Value as Json;

use super::{
    config::DbConfig,
    configs::{register_kind, Configs, ImportMode, KindSpec},
    store::DbResult,
    vault::{no_key_help, MasterKey, Vault},
    Store,
};
use crate::status::Status;

fn text(s: Status) -> String {
    match s {
        Status::Failed(e) => e.what().to_owned(),
        other => other.to_string(),
    }
}

/// Registers the record kinds (mappings, key settings, saved history) and their checks. Safe to
/// call more than once.
pub fn register_kinds() {
    let _ = register_kind(KindSpec {
        kind: PROVIDERS.into(),
        label: "Market-data providers".into(),
        help: "The JSON mapping of a market-data API (docs/data-providers.md). The record's name is the provider's.".into(),
        validate: Some(Arc::new(|body: &Json| ezt_data::check_mapping(body))),
    });
    let _ = register_kind(KindSpec {
        kind: KEYS.into(),
        label: "Market-data provider keys".into(),
        help: "Where each key of the provider of the same name comes from: a saved secret ({\"$secret\": name}), an environment variable or a file, and the hosts it may be sent to.".into(),
        validate: Some(Arc::new(|body: &Json| ezt_data::check_keys(body))),
    });
    let _ = register_kind(KindSpec {
        kind: ezt_data::HISTORY_CACHE.into(),
        label: "Saved market-data history".into(),
        help: "Bars a provider sent for backtests, kept so repeated backtests reuse them. Named <provider>/<symbol>/<bar size>; safe to delete (they are fetched again).".into(),
        validate: Some(Arc::new(|body: &Json| if body.is_object() { Ok(()) } else { Err("saved history must be a JSON object".into()) })),
    });
}

/// Data providers' records and secrets in one database.
pub struct DataConfig {
    db: Mutex<Box<dyn Store>>,
    vault: Option<Vault>,
    place: String,
    key_help: String,
}

impl DataConfig {
    /// Opens the database a config describes, with its master key if one is set (without one,
    /// records work and saved key values can't be read or written).
    pub fn open(cfg: &DbConfig) -> DbResult<Arc<Self>> {
        let cfg = cfg.clone().normalized()?;
        let db = super::open(&cfg)?;
        let vault = match MasterKey::load(&cfg)? {
            Some(k) => Some(Vault::new(k).with_previous(MasterKey::load_previous()?)),
            None => None,
        };
        let mut this = Self::new(db, vault, cfg.to_url());
        this.key_help = no_key_help(&cfg);
        Ok(Arc::new(this))
    }

    /// One owner's providers: 0 is the admin, any other number a user's id.
    pub fn open_for(cfg: &DbConfig, owner: u32) -> DbResult<Arc<Self>> {
        let this = Self::open(cfg)?;
        this.db.lock().unwrap_or_else(|p| p.into_inner()).set_owner(owner)?;
        Ok(this)
    }

    /// The providers the admin lets every user use.
    pub fn shared(&self) -> Result<Vec<String>, String> {
        self.db.lock().unwrap_or_else(|p| p.into_inner()).config_shared(PROVIDERS).map_err(text)
    }

    /// For the admin: share one of their providers, or stop.
    pub fn set_shared(&self, name: &str, shared: bool) -> Result<(), String> {
        match self.db.lock().unwrap_or_else(|p| p.into_inner()).config_set_shared(PROVIDERS, name, shared).map_err(text)? {
            true => Ok(()),
            false => Err(format!("no data provider called `{name}`")),
        }
    }

    /// `place` says where the database is, for `describe` (no password).
    pub fn new(db: Box<dyn Store>, vault: Option<Vault>, place: String) -> Self {
        register_kinds();
        Self { db: Mutex::new(db), vault, place, key_help: no_key_help(&DbConfig::default()) }
    }

    fn with<T>(&self, f: impl FnOnce(&mut Configs) -> DbResult<T>) -> Result<T, String> {
        let mut db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut configs = match &self.vault {
            Some(v) => Configs::with_vault(db.as_mut(), v.clone()),
            None => Configs::new(db.as_mut()),
        };
        f(&mut configs).map_err(text)
    }

    fn need_key(&self) -> Result<(), String> {
        self.vault.as_ref().map(|_| ()).ok_or_else(|| self.key_help.clone())
    }
}

impl ezt_data::ConfigSource for DataConfig {
    fn list(&self, kind: &str) -> Result<Vec<String>, String> {
        let mut v: Vec<String> = self.with(|c| c.list(Some(kind)))?.into_iter().map(|r| r.name).collect();
        v.sort();
        Ok(v)
    }

    fn get(&self, kind: &str, name: &str) -> Result<Option<Json>, String> {
        Ok(self.with(|c| c.get(kind, name))?.map(|r| r.body))
    }

    fn put(&self, kind: &str, name: &str, value: &Json) -> Result<(), String> {
        self.with(|c| c.put(kind, name, value, None)).map(|_| ())
    }

    fn delete(&self, kind: &str, name: &str) -> Result<bool, String> {
        self.with(|c| c.delete(kind, name))
    }

    fn secret(&self, name: &str) -> Result<Option<String>, String> {
        self.need_key()?;
        self.with(|c| c.secret(name))
    }

    fn set_secret(&self, name: &str, value: &str) -> Result<(), String> {
        self.need_key()?;
        self.with(|c| c.set_secret(name, value)).map(|_| ())
    }

    fn delete_secret(&self, name: &str) -> Result<bool, String> {
        self.with(|c| c.delete_secret(name))
    }

    fn import(&self, doc: &Json) -> Result<(), String> {
        let has_secrets = doc.get("secrets").and_then(Json::as_object).is_some_and(|m| !m.is_empty());
        if has_secrets {
            self.need_key()?;
        }
        self.with(|c| c.import(doc, ImportMode::Replace, false)).map(|_| ())
    }

    fn describe(&self) -> String {
        match &self.vault {
            Some(v) => format!("the database {} (keys encrypted with master key {})", self.place, v.key_id()),
            None => format!("the database {} (no master key is set, so key values can't be saved)", self.place),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ezt_data::{ConfigSource, Keys, Registry, SecretStore};
    use serde_json::json;

    fn open(vault: bool) -> Arc<DataConfig> {
        let db = crate::db::open(&DbConfig::from_url("sqlite::memory:").unwrap()).unwrap();
        Arc::new(DataConfig::new(db, vault.then(|| Vault::new(MasterKey::from_bytes([5; 32]))), "sqlite::memory:".into()))
    }

    fn mapping(name: &str) -> Json {
        json!({ "name": name, "base_url": "https://api.example.com", "keys": [{ "name": "DEMO_KEY" }],
                "query": { "k": "${DEMO_KEY}" }, "quote": { "path": "/q", "map": { "last": "p" } } })
    }

    #[test]
    fn providers_and_encrypted_keys_live_in_the_database() {
        let config = open(true);
        let reg = Registry::new(config.clone(), Keys::new(Arc::new(|_| None)).with_store(SecretStore::new(config.clone())));
        assert!(reg.list().is_empty(), "nothing is built in");
        reg.save(&mapping("demo")).unwrap();
        reg.set_key("demo", "DEMO_KEY", "sk-test-secret").unwrap();
        assert!(reg.info("demo").ready);

        // The record refers to the key; the key itself is stored sealed, apart from it.
        let record = config.get(KEYS, "demo").unwrap().unwrap();
        assert_eq!(record["DEMO_KEY"]["value"], json!({ "$secret": "data_provider/demo/DEMO_KEY" }));
        let mut db = config.db.lock().unwrap();
        let sealed = db.secret_get("data_provider/demo/DEMO_KEY").unwrap().unwrap();
        assert!(!format!("{sealed:?}").contains("sk-test-secret"), "stored encrypted");
        let all = format!("{:?}", db.config_list(None).unwrap());
        assert!(!all.contains("sk-test-secret"), "no record holds the value");
        drop(db);

        reg.remove("demo").unwrap();
        assert!(config.get(KEYS, "demo").unwrap().is_none());
        assert_eq!(config.secret("data_provider/demo/DEMO_KEY").unwrap(), None, "its key goes with it");
    }

    #[test]
    fn bad_records_are_refused_when_saved_and_keys_need_the_master_key() {
        let config = open(false);
        assert!(config.put(PROVIDERS, "x", &json!({ "name": "x" })).is_err(), "not a usable mapping");
        assert!(config.put(KEYS, "x", &json!({ "K": { "value": "plain", "host": "a.example" } })).is_err(), "a record never holds a value");
        config.put(PROVIDERS, "demo", &mapping("demo")).unwrap();
        let reg = Registry::with_config(config.clone());
        assert_eq!(reg.names(), vec!["demo"]);
        let e = reg.set_key("demo", "DEMO_KEY", "v").unwrap_err();
        assert!(e.contains("EZTRADING_MASTER_KEY"), "{e}");
        // Choosing a variable or a file needs no master key.
        reg.set_key_source("demo", "DEMO_KEY", &ezt_data::KeySource::Env("MY_DEMO_KEY".into())).unwrap();
        assert!(config.describe().contains("no master key"));
    }

    #[test]
    fn import_files_go_in_whole_or_not_at_all() {
        let config = open(true);
        let reg = Registry::with_config(config.clone());
        let good = json!({ "format": "eztrading-config", "version": 1,
            "configs": [{ "kind": PROVIDERS, "name": "demo", "body": mapping("demo") },
                        { "kind": KEYS, "name": "demo", "body": { "DEMO_KEY": { "value": { "$secret": "data_provider/demo/DEMO_KEY" }, "host": "api.example.com" } } }],
            "secrets": { "data_provider/demo/DEMO_KEY": "v" } });
        assert_eq!(reg.import(&good.to_string()).unwrap(), vec!["demo"]);
        assert!(reg.info("demo").ready);
        // A list of mappings with one bad entry saves none of them.
        let bad = json!([mapping("one"), { "name": "two" }]);
        assert!(reg.import(&bad.to_string()).is_err());
        assert_eq!(reg.names(), vec!["demo"]);
    }
}
