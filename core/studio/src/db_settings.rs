//! The platform database in Studio's Settings: the Database section and its Test connection
//! button, and keeping Settings themselves in the database (see `docs/database.md`).
//!
//! Studio keeps Settings in the database when one is given to it (`--db-url` or
//! `EZTRADING_DB_URL`), so Studio and every server share one configuration. Without one it uses
//! files in the workspace ([`crate::settings::FileStore`]). Reaching the database is the one thing
//! that can't itself live in the database.

use std::sync::Arc;

use com::db::{DbConfig, DbSettingsStore};
use serde_json::Value;

use crate::settings::{Resolved, Settings, SettingsStore, Stored, TestStep};

/// The id of the Database section (from `com::db::settings_schema`).
pub const DATABASE: &str = "database";

impl SettingsStore for DbSettingsStore {
    fn load(&self) -> Result<Stored, String> {
        let (settings, secrets) = DbSettingsStore::load(self)?;
        Ok(Stored { settings, secrets })
    }

    fn save(&self, stored: &Stored) -> Result<(), String> {
        DbSettingsStore::save(self, &stored.settings, &stored.secrets)
    }

    fn describe(&self) -> String {
        DbSettingsStore::describe(self)
    }

    fn warning(&self) -> Option<String> {
        DbSettingsStore::warning(self)
    }
}

/// Registers the Database section and its Test connection button.
pub fn register(s: &Settings) -> Result<(), String> {
    s.register_json(&com::db::settings_schema())?;
    s.register_tester(DATABASE, "", Arc::new(test_database));
    Ok(())
}

/// The database a Database connection in Settings describes.
pub fn config_of(c: &Resolved) -> Result<DbConfig, String> {
    let mut j = c.to_json("backend");
    // Settings adds the connection's own name under "name", which DbConfig reads as the
    // database's name; the database is the "database" field.
    if let Value::Object(m) = &mut j {
        if !c.values.contains_key("name") {
            m.remove("name");
        }
        // Fields left empty (an empty map, no timeout) take DbConfig's defaults.
        m.retain(|_, v| !v.is_null());
        // Settings keeps numbers as decimals; the port and timeout are whole numbers.
        for v in m.values_mut() {
            if let Some(f) = v.as_f64().filter(|f| f.fract() == 0.0 && *f >= 0.0 && *f <= u64::MAX as f64) {
                if !v.is_u64() {
                    *v = Value::from(f as u64);
                }
            }
        }
    }
    let cfg: DbConfig = serde_json::from_value(j).map_err(|e| format!("the database settings are not valid: {e}"))?;
    cfg.normalized().map_err(|e| e.to_string())
}

fn test_database(c: &Resolved) -> Vec<TestStep> {
    let step = |name: &str, r: Result<String, String>| match r {
        Ok(detail) => TestStep { name: name.into(), ok: true, detail },
        Err(detail) => TestStep { name: name.into(), ok: false, detail },
    };
    let cfg = match config_of(c) {
        Ok(cfg) => cfg,
        Err(e) => return vec![step("settings", Err(e))],
    };
    let mut steps = vec![step("connect", com::db::test_connection(&cfg).map_err(|e| e.to_string()))];
    if steps[0].ok {
        let key = com::db::MasterKey::load(&cfg)
            .map_err(|e| e.to_string())
            .and_then(|k| k.map(|k| format!("master key {} is set", k.id())).ok_or_else(|| com::db::vault::no_key_help(&cfg)));
        steps.push(step("master key", key));
    }
    steps
}

/// Settings kept in the database `cfg` describes.
pub fn open_in_database(cfg: &DbConfig, env: crate::settings::EnvFn) -> Result<Arc<Settings>, String> {
    let store = DbSettingsStore::open(cfg).map_err(|e| format!("cannot keep settings in the database {}: {e}", cfg.to_url()))?;
    Settings::with_store(Box::new(store), env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map};

    #[test]
    fn database_section_and_config() {
        let s = Settings::in_memory(Arc::new(|_: &str| None));
        register(&s).unwrap();
        let view = s.view();
        assert!(view["schema"].as_array().unwrap().iter().any(|x| x["id"] == DATABASE));

        let mut values = Map::new();
        values.insert("host".into(), json!("db.local"));
        values.insert("port".into(), json!(3307.0));
        values.insert("database".into(), json!("ez"));
        values.insert("user".into(), json!("ezt"));
        values.insert("tables".into(), json!({ "bots": "ezt_bots" }));
        values.insert("options".into(), Value::Null);
        values.insert("connect_timeout".into(), Value::Null);
        let c = Resolved { name: "main".into(), kind: "mysql".into(), values };
        let cfg = config_of(&c).unwrap();
        assert_eq!(cfg.backend, "mysql");
        assert_eq!(cfg.database.as_deref(), Some("ez"));
        assert_eq!(cfg.port, Some(3307));
        assert_eq!(cfg.tables.get("bots").map(String::as_str), Some("ezt_bots"));

        let mut values = Map::new();
        values.insert("path".into(), json!(":memory:"));
        let steps = test_database(&Resolved { name: "local".into(), kind: "sqlite".into(), values });
        assert!(steps[0].ok, "{steps:?}");
    }

    #[test]
    fn settings_in_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}/ez.db", dir.path().display());
        let cfg = DbConfig::from_url(&url).unwrap().normalized().unwrap();
        let s = open_in_database(&cfg, Arc::new(|_: &str| None)).unwrap();
        crate::config::register(&s, "test-model");
        assert!(s.storage().contains("the database"), "{}", s.storage());
        let mut change = Map::new();
        change.insert("max_body_kib".into(), json!(4096));
        s.update(crate::config::SERVER, &change).unwrap();

        // Another Studio (or a restart) on the same database sees the change.
        let again = open_in_database(&cfg, Arc::new(|_: &str| None)).unwrap();
        crate::config::register(&again, "test-model");
        assert_eq!(again.int(crate::config::SERVER, "max_body_kib"), 4096);
        let mut db = com::db::open(&cfg).unwrap();
        let rec = db.config_get("settings", crate::config::SERVER).unwrap().unwrap();
        assert_eq!(rec.body["max_body_kib"], 4096);
    }
}
