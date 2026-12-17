//! AI provider mappings, connections, their keys and saved answers in the platform database
//! (the `db` feature).
//!
//! Records are the database's configuration records (kinds `inference_provider` and
//! `inference_connection`), so they show up in `ezt-db list`, export and import like every other
//! configuration. Keys are the database's secrets, encrypted with the master key, named
//! `inference/<connection>/api_key`, and a connection's record refers to its key as
//! `{"$secret": ...}`. Answers strategies got are rows of the `ai_answers` table, so a backtest or a
//! rerun can replay them ([`DbAnswers`]).
//!
//! Studio, the job server and `ezt-agent` all use this, so they share one set of connections.
//! With no database set up, they keep the same records as files in the workspace instead
//! ([`crate::store::DocumentStore`]).

use crate::runtime::{AiCall, AnswerStore};
use crate::store::{CONNECTION, PROVIDER};
use crate::{ConfigStore, Registry, SecretStore};
use com::db::configs::{register_kind, KindSpec};
use com::db::{Configs, DbConfig, MasterKey, Store, StoredAnswer, Vault};
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};

type Shared = Arc<Mutex<Box<dyn Store>>>;

fn lock(db: &Shared) -> std::sync::MutexGuard<'_, Box<dyn Store>> {
    db.lock().unwrap_or_else(|p| p.into_inner())
}

/// The AI records and keys in one database.
pub struct DbInference {
    db: Shared,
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

    /// One owner's records and keys: 0 is the admin (Studio's owner account, whose connections
    /// the job servers use), any other number a user's id. Each owner sees only their own.
    pub fn open_for(cfg: &DbConfig, owner: u32) -> Result<Self, String> {
        let this = Self::open(cfg)?;
        lock(&this.db).set_owner(owner).map_err(|e| e.to_string())?;
        Ok(this)
    }

    /// Moves the AI records and keys a workspace kept as files (before a database was set up)
    /// into this database, if it holds none yet for this owner. The files are kept, renamed to
    /// `*.moved`, so nothing is lost. Without a master key nothing moves (the keys could not be
    /// saved), and the files are left as they are. Returns how many records moved.
    pub fn move_files(&self, workspace: &Path) -> Result<usize, String> {
        use crate::store::{DocumentStore, FileSecrets};
        let root = workspace.join(".config-store");
        let files = DocumentStore::new(&root);
        let mut records = vec![];
        for kind in [PROVIDER, CONNECTION] {
            records.extend(files.list(kind)?.into_iter().map(|(name, body)| (kind, name, body)));
        }
        if records.is_empty() || self.vault.is_none() {
            return Ok(0);
        }
        if !ConfigStore::list(self, PROVIDER)?.is_empty() || !ConfigStore::list(self, CONNECTION)?.is_empty() {
            return Ok(0);
        }
        let keys = FileSecrets::new(&workspace.join(".secrets"));
        // Providers first: a connection is checked against its provider when it is saved.
        for (kind, name, body) in &records {
            if let Some(id) = body.get("api_key").and_then(|v| v.get("$secret")).and_then(Value::as_str) {
                if let Some(key) = keys.get(id) {
                    SecretStore::put(self, id, &key)?;
                }
            }
            ConfigStore::put(self, kind, name, body).map_err(|e| format!("{kind} `{name}`: {e}"))?;
        }
        for kind in [PROVIDER, CONNECTION] {
            let dir = root.join(kind);
            if dir.is_dir() {
                std::fs::rename(&dir, root.join(format!("{kind}.moved"))).map_err(|e| format!("moved, but cannot rename {}: {e}", dir.display()))?;
            }
        }
        for (_, _, body) in &records {
            if let Some(id) = body.get("api_key").and_then(|v| v.get("$secret")).and_then(Value::as_str) {
                SecretStore::delete(&FileSecrets::new(&workspace.join(".secrets")), id);
            }
        }
        Ok(records.len())
    }

    pub fn new(db: Box<dyn Store>, vault: Option<Vault>, place: String, no_key: String) -> Self {
        DbInference { db: Arc::new(Mutex::new(db)), vault, place, no_key }
    }

    /// Saved answers in the same database, recorded under `source` (such as `bot 12`).
    pub fn answers(&self, source: &str) -> DbAnswers {
        DbAnswers { db: self.db.clone(), source: source.to_owned(), place: self.place.clone() }
    }

    fn with<T>(&self, f: impl FnOnce(&mut Configs) -> com::db::DbResult<T>) -> Result<T, String> {
        let mut db = lock(&self.db);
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

/// Answers strategies got, in the database's `ai_answers` table. A lookup finds the newest answer
/// to the same question for the same connection, whoever asked it (a live bot or an earlier
/// backtest); a save is recorded under this store's source.
pub struct DbAnswers {
    db: Shared,
    source: String,
    place: String,
}

impl DbAnswers {
    /// Every call this store's source saved, oldest first (to replay a run in order).
    pub fn calls(&self) -> Result<Vec<AiCall>, String> {
        let rows = lock(&self.db).ai_answers_for(&self.source).map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(|r| AiCall { conn: r.conn, key: r.question_key, answer: r.answer, error: r.error }).collect())
    }

    /// Saves one call; a database error is returned, not just logged.
    pub fn try_save(&self, call: &AiCall) -> Result<(), String> {
        let row = StoredAnswer {
            id: 0,
            source: self.source.clone(),
            conn: call.conn.clone(),
            question_key: call.key.clone(),
            answer: call.answer.clone(),
            error: call.error.clone(),
            created_at: None,
        };
        lock(&self.db).ai_answer_add(&row).map(|_| ()).map_err(|e| e.to_string())
    }

    /// A sink for [`crate::runtime::Recording`]: every call is saved, and a failed save is
    /// reported on stderr (the strategy still gets its answer).
    pub fn sink(self) -> Box<dyn FnMut(AiCall) + Send> {
        Box::new(move |call| {
            if let Err(e) = self.try_save(&call) {
                eprintln!("could not save an AI answer for {} in {}: {e}", self.source, self.place);
            }
        })
    }
}

impl AnswerStore for DbAnswers {
    fn find(&mut self, conn: &str, key: &str) -> Option<String> {
        match lock(&self.db).ai_answer_find(conn, key) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("could not look up a saved AI answer in {}: {e}", self.place);
                None
            }
        }
    }
    fn save(&mut self, call: &AiCall) {
        if let Err(e) = self.try_save(call) {
            eprintln!("could not save an AI answer in {}: {e}", self.place);
        }
    }
    fn describe(&self) -> String {
        format!("the database {}", self.place)
    }
}

/// Registers the two kinds with the database layer, so a bad record is refused when it is saved
/// or imported, by anything in this process that writes configuration.
pub fn register_kinds() {
    let _ = register_kind(KindSpec {
        kind: PROVIDER.into(),
        label: "AI provider mappings".into(),
        help: "How to call one kind of inference API: address, headers, request body and where the answer is.".into(),
        validate: Some(Arc::new(crate::registry::check_provider_body)),
    });
    let _ = register_kind(KindSpec {
        kind: CONNECTION.into(),
        label: "AI connections".into(),
        help: "A provider mapping with a model, instructions and limits, for strategies' AI calls.".into(),
        validate: Some(Arc::new(crate::registry::check_connection_body)),
    });
}

/// The registry over `db` when one is set up, otherwise over files in `workspace`. With a
/// database, the [`DbInference`] is returned too, for saved answers.
pub fn open_registry(
    workspace: &Path,
    db: Option<&DbConfig>,
    env: crate::registry::EnvFn,
) -> Result<(Registry, Option<Arc<DbInference>>), String> {
    open_registry_for(workspace, db, 0, env)
}

/// [`open_registry`] for one owner of the database (0: the admin). With a database, AI records
/// the workspace kept as files are moved into it first (see [`DbInference::move_files`]).
pub fn open_registry_for(
    workspace: &Path,
    db: Option<&DbConfig>,
    owner: u32,
    env: crate::registry::EnvFn,
) -> Result<(Registry, Option<Arc<DbInference>>), String> {
    register_kinds();
    match db {
        Some(cfg) => {
            let store = Arc::new(
                DbInference::open_for(cfg, owner).map_err(|e| format!("cannot keep AI connections in the database {}: {e}", cfg.to_url()))?,
            );
            match store.move_files(workspace) {
                Ok(0) => {}
                Ok(n) => eprintln!("moved {n} AI record(s) from {} into the database", workspace.join(".config-store").display()),
                Err(e) => eprintln!("warning: could not move the AI records in {} into the database: {e}", workspace.join(".config-store").display()),
            }
            Ok((Registry::new(store.clone(), store.clone(), env), Some(store)))
        }
        None => Ok((Registry::in_workspace(workspace, env), None)),
    }
}

/// [`open_registry`] without the database handle.
pub fn registry(workspace: &Path, db: Option<&DbConfig>, env: crate::registry::EnvFn) -> Result<Registry, String> {
    open_registry(workspace, db, env).map(|(r, _)| r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{Cache, Inference, Recording, Scripted};
    use crate::Prompt;

    fn db(dir: &Path) -> DbInference {
        let url = format!("sqlite://{}/ez.db", dir.display());
        let cfg = DbConfig::from_url(&url).unwrap().normalized().unwrap();
        DbInference::new(com::db::open(&cfg).unwrap(), None, url, "set a master key".into())
    }

    /// A SQLite database with a master key in a file, as `cfg`.
    fn keyed(dir: &Path) -> DbConfig {
        let key = dir.join("master.key");
        std::fs::write(&key, "07".repeat(32)).unwrap();
        let mut cfg = DbConfig::from_url(&format!("sqlite://{}/ez.db", dir.display())).unwrap().normalized().unwrap();
        cfg.master_key_file = Some(key.display().to_string());
        cfg
    }

    #[test]
    fn each_owner_has_their_own_connections_and_keys() {
        register_kinds();
        let dir = tempfile::tempdir().unwrap();
        let cfg = keyed(dir.path());
        let doc: Value = serde_json::from_str(crate::DEEPSEEK_EXAMPLE).unwrap();
        let env: crate::registry::EnvFn = Arc::new(|_: &str| None);
        let reg = |owner: u32| open_registry_for(&dir.path().join(format!("ws{owner}")), Some(&cfg), owner, env.clone()).unwrap().0;
        let (admin, ann, bob) = (reg(0), reg(5), reg(6));
        ann.import(&doc).unwrap();
        let c = ann.connections().pop().unwrap();
        ann.save(&c, Some("ann-key"), false).unwrap();
        assert!(ann.in_database());
        assert_eq!(ann.view(&c)["key_source"], "saved");
        // Nobody else sees Ann's connection, and Bob's own of the same name has no key.
        assert!(admin.connections().is_empty() && bob.connections().is_empty());
        bob.import(&doc).unwrap();
        assert_eq!(bob.view(&c)["key_source"], "none");
        // Reopened, Ann's is still there with its key; cleared, it is gone with its key.
        assert_eq!(reg(5).view(&c)["key_source"], "saved");
        assert_eq!(ann.clear().unwrap(), 2);
        assert!(reg(5).connections().is_empty());
        ann.import(&doc).unwrap();
        assert_eq!(ann.view(&c)["key_source"], "none", "the old key went with the connection");
        assert_eq!(bob.connections().len(), 1);
    }

    #[test]
    fn a_workspaces_files_move_into_the_database_once() {
        register_kinds();
        let dir = tempfile::tempdir().unwrap();
        let cfg = keyed(dir.path());
        let ws = dir.path().join("ws");
        let doc: Value = serde_json::from_str(crate::DEEPSEEK_EXAMPLE).unwrap();
        let env: crate::registry::EnvFn = Arc::new(|_: &str| None);
        let files = Registry::in_workspace(&ws, env.clone());
        files.import(&doc).unwrap();
        let c = files.connections().pop().unwrap();
        files.save(&c, Some("file-key"), false).unwrap();
        assert!(!files.in_database());

        let db = open_registry_for(&ws, Some(&cfg), 9, env.clone()).unwrap().0;
        assert_eq!(db.view(&c)["key_source"], "saved");
        assert_eq!(db.providers().0.len(), 1);
        // The files are set aside, and the key file is gone.
        assert!(ws.join(".config-store/inference_connection.moved").is_dir());
        assert!(!ws.join(".config-store/inference_connection").exists());
        assert!(Registry::in_workspace(&ws, env.clone()).connections().is_empty());
        assert!(!ws.join(".secrets/inference--DeepSeek--api_key.json").exists());

        // Nothing moves into a database that already has records for that owner.
        let other = dir.path().join("ws2");
        let f2 = Registry::in_workspace(&other, env.clone());
        f2.import(&doc).unwrap();
        let again = open_registry_for(&other, Some(&cfg), 9, env.clone()).unwrap().0;
        assert_eq!(again.connections().len(), 1);
        assert!(other.join(".config-store/inference_connection").is_dir(), "left as it was");

        // Without a master key nothing moves.
        let plain = DbConfig::from_url(&format!("sqlite://{}/ez.db", dir.path().display())).unwrap().normalized().unwrap();
        if std::env::var("EZTRADING_MASTER_KEY").is_err() {
            let third = dir.path().join("ws3");
            Registry::in_workspace(&third, env.clone()).import(&doc).unwrap();
            let r = open_registry_for(&third, Some(&plain), 11, env).unwrap().0;
            assert!(r.connections().is_empty());
            assert!(third.join(".config-store/inference_connection").is_dir());
        }
    }

    #[test]
    fn a_bots_answers_are_saved_and_a_backtest_replays_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = db(dir.path());
        let mut bot = Recording {
            inner: Scripted { rules: vec![("mood".into(), "buy".into())], asked: vec![] },
            sink: store.answers("bot 7").sink(),
        };
        let mood = Prompt { system: String::new(), prompt: "mood?".into() };
        let weather = Prompt { system: String::new(), prompt: "weather?".into() };
        assert_eq!(bot.ask("brain", &mood).unwrap(), "buy");
        assert!(bot.ask("brain", &weather).is_err());
        let calls = store.answers("bot 7").calls().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].answer.as_deref(), Some("buy"));
        assert!(calls[1].error.is_some());

        // A backtest on another connection to the database answers from what the bot saved
        // and asks only what nobody has asked before.
        let again = db(dir.path());
        let mut bt = Cache::new(
            Box::new(again.answers("backtest")),
            Scripted { rules: vec![("weather".into(), "sunny".into())], asked: vec![] },
        );
        assert_eq!(bt.ask("brain", &mood).unwrap(), "buy");
        assert_eq!(bt.hits, 1);
        assert!(bt.inner.asked.is_empty());
        assert_eq!(bt.ask("brain", &weather).unwrap(), "sunny");
        assert_eq!(bt.inner.asked, vec!["weather?"]);
        assert!(bt.describe().contains("the database"));
        assert_eq!(store.answers("backtest").calls().unwrap().len(), 1);
    }
}
