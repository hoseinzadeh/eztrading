//! AI provider mappings, connections, their keys and saved answers in the platform database.
//!
//! The code lives in the inference crate ([`ezt_inference::db`]) so the job server and
//! `ezt-agent` use the same connections; Studio uses it from here.

pub use ezt_inference::db::{open_registry, open_registry_for, register_kinds, registry, DbAnswers, DbInference};

use com::db::{DbConfig, User};

/// The database user that stands for a Studio account that is not the owner: the same one the
/// cluster uses for that account's bots (found by [`crate::cluster_access::email_of`]), created if
/// there is none yet. Its id says whose AI records and keys are whose.
pub fn owner_id(cfg: &DbConfig, account: &str) -> Result<u32, String> {
    let email = crate::cluster_access::email_of(account);
    let mut db = com::db::open(cfg).map_err(|e| e.to_string())?;
    let find = |db: &mut dyn com::db::Store| -> Result<Option<u32>, String> {
        Ok(User::download_all(db).map_err(|e| e.to_string())?.values().find(|u| u.email() == email).map(User::id))
    };
    if let Some(id) = find(db.as_mut())? {
        return Ok(id);
    }
    match User::new(account.to_owned(), None, email.clone(), String::new(), None).upload(db.as_mut()) {
        Ok(u) => Ok(u.id()),
        // Another process (the cluster) may have just added it: the email is unique.
        Err(e) => find(db.as_mut())?.ok_or_else(|| format!("cannot add the database user for {account}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use com::db::{Configs, DbConfig, MasterKey, Vault};
    use ezt_inference::store::{CONNECTION, PROVIDER};
    use ezt_inference::Registry;
    use serde_json::{json, Value};
    use std::path::Path;
    use std::sync::Arc;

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
