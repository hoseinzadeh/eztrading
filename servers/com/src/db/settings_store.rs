//! Studio's Settings, kept in the database as configuration records and encrypted secrets, so
//! every server and every Studio share one configuration.
//!
//! Settings hands over two JSON documents (see `core/studio/src/settings.rs`):
//!
//! - `settings`: `{"values": {section: {key: value}}, "connections": {section: [{"name", "type",
//!   "values"}]}}`, with no secret values;
//! - `secrets`: `{bucket: {key: value}}`, a bucket being a section, `section/connection`, or
//!   `@saved`.
//!
//! They are stored as:
//!
//! - one record per single section: kind `settings`, name = the section, body = its values;
//! - one record per connection: kind = the section (e.g. `data`), name = the connection, body =
//!   `{"type": ..., "values": {...}, "position": n}` (`position` keeps the order Settings shows;
//!   records imported without one come after, by name). So a connection made in Studio and a record imported from a
//!   JSON file are the same thing, and an adapter reads either with [`super::Configs`];
//! - one encrypted secret per secret value, named `settings/<bucket>/<key>`. The record it belongs
//!   to refers to it as `{"$secret": "settings/<bucket>/<key>"}` under the same key, so
//!   [`super::Configs::resolve`] fills it in for the adapter.
//!
//! `save` replaces everything in one transaction. Without a master key, settings with no secrets
//! load and save, and anything involving a stored secret fails with an error that says how to set
//! the key (rather than dropping the secrets).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use serde_json::{json, Map, Value as Json};

use super::{
    configs::{check_kind, secret_ref, SECRET_REF},
    config::DbConfig,
    store::{transaction, DbResult},
    vault::{no_key_help, Vault},
    Store,
};
use crate::{
    failed,
    status::{ErrorCode, Status},
};

/// The kind of the records that hold single sections.
pub const SETTINGS_KIND: &str = "settings";
/// The prefix of the secrets Settings owns.
pub const SECRET_PREFIX: &str = "settings/";

fn err(msg: impl ToString) -> Status {
    failed!(msg.to_string(), ErrorCode::Database)
}

fn text(s: Status) -> String {
    match s {
        Status::Failed(e) => e.what().to_owned(),
        other => other.to_string(),
    }
}

/// Settings stored in the database. Thread-safe; Studio wraps it in its `SettingsStore` trait.
pub struct DbSettingsStore {
    db: Mutex<Box<dyn Store>>,
    vault: Option<Vault>,
    place: String,
    /// What to do when no master key is set, naming this database's own key variable.
    no_key: String,
}

impl DbSettingsStore {
    /// Open the database a config describes, with its master key if one is set.
    pub fn open(cfg: &DbConfig) -> DbResult<Self> {
        let cfg = cfg.clone().normalized()?;
        let db = super::open(&cfg)?;
        let vault = match super::MasterKey::load(&cfg)? {
            Some(k) => Some(Vault::new(k).with_previous(super::MasterKey::load_previous()?)),
            None => None,
        };
        let mut store = Self::new(db, vault, cfg.to_url());
        store.no_key = no_key_help(&cfg);
        Ok(store)
    }

    /// `place` says where the database is, for [`Self::describe`] (no password).
    pub fn new(db: Box<dyn Store>, vault: Option<Vault>, place: String) -> Self {
        Self { db: Mutex::new(db), vault, place, no_key: no_key_help(&DbConfig::default()) }
    }

    fn vault(&self) -> Result<&Vault, String> {
        self.vault.as_ref().ok_or_else(|| self.no_key.clone())
    }

    /// Where settings are kept, in words (no secrets).
    pub fn describe(&self) -> String {
        match &self.vault {
            Some(v) => format!("the database {} (secrets encrypted with master key {})", self.place, v.key_id()),
            None => format!("the database {} (no master key is set, so secrets can't be saved)", self.place),
        }
    }

    /// A problem to show at the top of the Settings page: with no master key, secrets can't be
    /// saved, and this says how to set one.
    pub fn warning(&self) -> Option<String> {
        self.vault.is_none().then(|| {
            let mut help = self.no_key.clone();
            if let Some(c) = help.get_mut(..1) {
                c.make_ascii_uppercase();
            }
            format!("{help}. Until then, Studio keeps your other settings but refuses to save any secret.")
        })
    }

    /// The two documents: `(settings, secrets)`.
    pub fn load(&self) -> Result<(Json, Json), String> {
        let mut db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        let db: &mut dyn Store = db.as_mut();
        let mut values = Map::new();
        let mut conns: BTreeMap<String, Vec<(i64, String, Json)>> = BTreeMap::new();
        for r in db.config_list(None).map_err(text)? {
            if r.kind == SETTINGS_KIND {
                if let Json::Object(v) = r.body {
                    values.insert(r.name, Json::Object(strip_own_refs(v)));
                }
            } else if let Some((ty, v, pos)) = connection_shape(&r.body) {
                let c = json!({ "name": r.name, "type": ty, "values": strip_own_refs(v) });
                conns.entry(r.kind).or_default().push((pos.unwrap_or(i64::MAX), r.name, c));
            }
        }
        let names: Vec<String> =
            db.secret_list().map_err(text)?.into_iter().map(|s| s.name).filter(|n| n.starts_with(SECRET_PREFIX)).collect();
        let mut secrets: BTreeMap<String, Map<String, Json>> = BTreeMap::new();
        if !names.is_empty() {
            let vault = self.vault()?;
            for n in names {
                let Some((bucket, key)) = split_secret(&n) else { continue };
                let Some(value) = vault.get(db, &n).map_err(text)? else { continue };
                let value = decode(value);
                secrets.entry(bucket).or_default().insert(key, value);
            }
        }
        let conns: Map<String, Json> = conns
            .into_iter()
            .map(|(k, mut list)| {
                list.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
                (k, Json::Array(list.into_iter().map(|(_, _, c)| c).collect()))
            })
            .collect();
        let settings = json!({ "values": values, "connections": conns });
        let secrets = Json::Object(secrets.into_iter().map(|(k, v)| (k, Json::Object(v))).collect());
        Ok((settings, secrets))
    }

    /// Replace what is stored with these two documents, in one transaction.
    pub fn save(&self, settings: &Json, secrets: &Json) -> Result<(), String> {
        // Gather the secrets first: their names go into the records as references.
        let mut wanted: BTreeMap<String, String> = BTreeMap::new();
        let mut refs: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(buckets) = secrets.as_object() {
            for (bucket, keys) in buckets {
                for (key, value) in keys.as_object().into_iter().flatten() {
                    if value.is_null() {
                        continue;
                    }
                    let name = format!("{SECRET_PREFIX}{bucket}/{key}");
                    super::configs::check_secret_name(&name).map_err(text)?;
                    wanted.insert(name, encode(value));
                    refs.entry(bucket.clone()).or_default().push(key.clone());
                }
            }
        }
        let sealed = if wanted.is_empty() {
            vec![]
        } else {
            let vault = self.vault()?;
            wanted.iter().map(|(n, v)| vault.seal(n, v)).collect::<DbResult<Vec<_>>>().map_err(text)?
        };
        let with_refs = |bucket: &str, mut v: Map<String, Json>| {
            for key in refs.get(bucket).into_iter().flatten() {
                v.insert(key.clone(), secret_ref(&format!("{SECRET_PREFIX}{bucket}/{key}")));
            }
            v
        };

        // The records to keep.
        let mut records: Vec<(String, String, Json)> = vec![];
        if let Some(sections) = settings.get("values").and_then(Json::as_object) {
            for (section, v) in sections {
                let v = v.as_object().cloned().unwrap_or_default();
                records.push((SETTINGS_KIND.into(), section.clone(), Json::Object(with_refs(section, v))));
            }
        }
        if let Some(sections) = settings.get("connections").and_then(Json::as_object) {
            for (section, list) in sections {
                check_kind(section).map_err(|e| format!("section '{section}' can't be stored as a record kind: {}", text(e)))?;
                if section == SETTINGS_KIND {
                    return Err(format!("a connections section can't be called '{SETTINGS_KIND}'"));
                }
                for (pos, c) in list.as_array().into_iter().flatten().enumerate() {
                    let name = c.get("name").and_then(Json::as_str).ok_or("a connection has no name")?;
                    let ty = c.get("type").and_then(Json::as_str).ok_or("a connection has no type")?;
                    let v = c.get("values").and_then(Json::as_object).cloned().unwrap_or_default();
                    let v = with_refs(&format!("{section}/{name}"), v);
                    records.push((section.clone(), name.to_owned(), json!({ "type": ty, "values": v, "position": pos })));
                }
            }
        }
        for (kind, name, _) in &records {
            super::configs::check_name(name).map_err(text)?;
            check_kind(kind).map_err(text)?;
        }

        let have_vault = self.vault.is_some();
        let mut db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        transaction(db.as_mut(), |db: &mut dyn Store| -> DbResult<()> {
            let keep: BTreeSet<(String, String)> = records.iter().map(|(k, n, _)| (k.clone(), n.clone())).collect();
            for r in db.config_list(None)? {
                let ours = r.kind == SETTINGS_KIND || connection_shape(&r.body).is_some();
                if ours && !keep.contains(&(r.kind.clone(), r.name.clone())) {
                    db.config_delete(&r.kind, &r.name)?;
                }
            }
            for (kind, name, body) in &records {
                if db.config_get(kind, name)?.map(|r| &r.body != body).unwrap_or(true) {
                    db.config_put(kind, name, body, None)?;
                }
            }
            let stored: Vec<String> =
                db.secret_list()?.into_iter().map(|s| s.name).filter(|n| n.starts_with(SECRET_PREFIX)).collect();
            if !stored.is_empty() && !have_vault {
                return Err(err(no_key_help(&DbConfig::default())));
            }
            for n in stored {
                if !wanted.contains_key(&n) {
                    db.secret_delete(&n)?;
                }
            }
            for s in &sealed {
                // Re-seal only what changed, so versions mean something.
                let same = match (db.secret_get(&s.name)?, &self.vault) {
                    (Some(cur), Some(v)) => v.open(&cur).ok().as_deref() == wanted.get(&s.name).map(String::as_str),
                    _ => false,
                };
                if !same {
                    db.secret_put(s)?;
                }
            }
            Ok(())
        })
        .map_err(text)
    }
}

/// `{"type": "...", "values": {...}, "position": n}`, the body of a connection record
/// (`position` optional, nothing else allowed).
fn connection_shape(body: &Json) -> Option<(String, Map<String, Json>, Option<i64>)> {
    let o = body.as_object()?;
    let pos = match o.get("position") {
        Some(p) => Some(p.as_i64()?),
        None => None,
    };
    if o.len() != 2 + pos.is_some() as usize {
        return None;
    }
    Some((o.get("type")?.as_str()?.to_owned(), o.get("values")?.as_object()?.clone(), pos))
}

/// Values without the secret references Settings itself put there.
fn strip_own_refs(v: Map<String, Json>) -> Map<String, Json> {
    v.into_iter()
        .filter(|(_, v)| {
            !matches!(v.as_object(), Some(o) if o.len() == 1
                && o.get(SECRET_REF).and_then(Json::as_str).is_some_and(|n| n.starts_with(SECRET_PREFIX)))
        })
        .collect()
}

/// Marks a secret stored as JSON (anything but text, such as `{"env": NAME}`). Text is stored as
/// it is, so an adapter that resolves the record gets the key itself.
const JSON_MARK: &str = "\u{1}json\u{1}";

fn encode(v: &Json) -> String {
    match v {
        Json::String(s) => s.clone(),
        other => format!("{JSON_MARK}{other}"),
    }
}

fn decode(s: String) -> Json {
    match s.strip_prefix(JSON_MARK).and_then(|j| serde_json::from_str(j).ok()) {
        Some(v) => v,
        None => Json::String(s),
    }
}

/// `settings/<bucket>/<key>` -> (bucket, key); the bucket may itself hold a `/`.
fn split_secret(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix(SECRET_PREFIX)?;
    let (bucket, key) = rest.rsplit_once('/')?;
    Some((bucket.to_owned(), key.to_owned()))
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use crate::db::{Configs, MasterKey};

    fn store(vault: bool) -> DbSettingsStore {
        let db = crate::db::open(&DbConfig::from_url("sqlite::memory:").unwrap()).unwrap();
        DbSettingsStore::new(db, vault.then(|| Vault::new(MasterKey::from_bytes([3; 32]))), "sqlite::memory:".into())
    }

    #[test]
    fn a_missing_master_key_is_a_warning_that_says_how_to_set_one() {
        assert_eq!(store(true).warning(), None);
        let w = store(false).warning().unwrap();
        assert!(w.starts_with("No master key is set"), "{w}");
        assert!(w.contains("EZTRADING_MASTER_KEY") && w.contains("ezt-db master-key new"), "{w}");
    }

    #[test]
    fn round_trip() {
        let s = store(true);
        let settings = json!({
            "values": { "limits": { "max_bots": 10 } },
            "connections": { "data": [
                { "name": "twelvedata", "type": "rest", "values": { "url": "https://api.example.com" } },
                { "name": "local", "type": "ws", "values": { "url": "ws://127.0.0.1:9000" } }
            ] }
        });
        let secrets = json!({
            "data/twelvedata": { "api_key": "k-123" },
            "assistant": { "token": { "env": "ANTHROPIC_API_KEY" } },
            "@saved": { "abc": "saved-value" }
        });
        s.save(&settings, &secrets).unwrap();
        let (st, sec) = s.load().unwrap();
        assert_eq!(st, settings);
        assert_eq!(sec, secrets);
        assert!(s.describe().contains("master key k1-"));

        // An adapter reads the same connection as a record, with its secret filled in.
        let mut db = s.db.lock().unwrap();
        let mut cfgs = Configs::with_vault(db.as_mut(), s.vault.clone().unwrap());
        let r = cfgs.resolved("data", "twelvedata").unwrap().unwrap();
        assert_eq!(r["values"]["api_key"], "k-123");
        assert_eq!(r["type"], "rest");
        let stored = cfgs.secret("settings/data/twelvedata/api_key").unwrap().unwrap();
        assert_eq!(stored, "k-123");
        drop(db);

        // Removing a connection and a secret removes them from the database.
        let fewer = json!({ "values": {}, "connections": { "data": [ settings["connections"]["data"][1].clone() ] } });
        s.save(&fewer, &json!({})).unwrap();
        let (st, sec) = s.load().unwrap();
        assert_eq!(st, json!({ "values": {}, "connections": { "data": [ settings["connections"]["data"][1].clone() ] } }));
        assert_eq!(sec, json!({}));
    }

    #[test]
    fn imported_records_show_up_and_others_are_left_alone() {
        let s = store(true);
        {
            let mut db = s.db.lock().unwrap();
            db.config_put("broker", "tradier", &json!({ "type": "rest", "values": { "base_url": "https://x" } }), None).unwrap();
            db.config_put("server", "jobsrv-1", &json!({ "host": "10.0.0.2", "cap": 10 }), None).unwrap();
        }
        let (st, _) = s.load().unwrap();
        assert_eq!(st["connections"]["broker"][0]["name"], "tradier");
        s.save(&json!({ "values": {}, "connections": {} }), &json!({})).unwrap();
        let mut db = s.db.lock().unwrap();
        assert!(db.config_get("broker", "tradier").unwrap().is_none(), "a connection removed in Settings is removed");
        assert!(db.config_get("server", "jobsrv-1").unwrap().is_some(), "records that aren't connections are left alone");
    }

    #[test]
    fn no_master_key() {
        let s = store(false);
        s.save(&json!({ "values": { "limits": { "a": 1 } }, "connections": {} }), &json!({})).unwrap();
        assert!(s.load().is_ok());
        let e = s.save(&json!({ "values": {} }), &json!({ "limits": { "k": "v" } })).unwrap_err();
        assert!(e.contains("no master key"), "{e}");
        assert!(s.describe().contains("no master key"));
    }
}
