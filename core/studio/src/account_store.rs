//! Where accounts, sign-in sessions, password-reset links and connected AI apps are kept.
//!
//! [`DbAccounts`] keeps them as records in the platform database (`--db-url` or
//! `EZTRADING_DB_URL`): one record per account (kind `studio_account`, named after the account),
//! per session (`studio_session`) and per reset link (`studio_reset`), each named by the SHA-256
//! of its token, never the token itself, per connected AI app (`studio_app`) and per app that
//! registered itself (`studio_app_client`). Without a database, [`FileAccounts`] keeps them in
//! owner-only files in `<workspace>/.auth/`.
//!
//! When Studio first opens a database that holds no accounts, the accounts in `.auth/` move into
//! it ([`DbAccounts::import_files`]), so a server that switches to the database keeps its owner,
//! passwords, passkeys and sessions. The old files are kept, renamed to `*.json.moved`.

use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// One kind of thing kept: records by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Part {
    /// Accounts by name.
    Users,
    /// Sessions by the SHA-256 of their token.
    Sessions,
    /// Unused reset links by the SHA-256 of their token.
    Resets,
    /// AI apps connected to an account, by connection id.
    Apps,
    /// AI apps that registered themselves, by the id they were given.
    AppClients,
}

impl Part {
    pub const ALL: [Part; 5] = [Part::Users, Part::Sessions, Part::Resets, Part::Apps, Part::AppClients];

    fn file(self) -> &'static str {
        match self {
            Part::Users => "users.json",
            Part::Sessions => "sessions.json",
            Part::Resets => "resets.json",
            Part::Apps => "apps.json",
            Part::AppClients => "app-clients.json",
        }
    }

    /// The record kind in the database.
    pub fn kind(self) -> &'static str {
        match self {
            Part::Users => "studio_account",
            Part::Sessions => "studio_session",
            Part::Resets => "studio_reset",
            Part::Apps => "studio_app",
            Part::AppClients => "studio_app_client",
        }
    }
}

pub type Records = BTreeMap<String, Value>;

/// Keeps the records of each part. `save` is given the whole part as it should be now.
pub trait AccountStore: Send + Sync {
    fn load(&self, part: Part) -> Result<Records, String>;
    fn save(&self, part: Part, records: &Records) -> Result<(), String>;
    /// Where they are kept, in words (for the logs).
    fn describe(&self) -> String;
}

/// Owner-only JSON files in `<workspace>/.auth/`, one per part, rewritten whole through a
/// temporary file.
pub struct FileAccounts {
    dir: PathBuf,
}

impl FileAccounts {
    pub fn in_workspace(workspace: &Path) -> Result<Self, String> {
        let dir = workspace.join(".auth");
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let _ = std::fs::write(dir.join(".gitignore"), "# Accounts and sessions: never commit these.\n*\n");
        Ok(Self { dir })
    }

    /// Whether the folder holds any account.
    fn has_accounts(&self) -> bool {
        self.load(Part::Users).is_ok_and(|u| !u.is_empty())
    }
}

impl AccountStore for FileAccounts {
    fn load(&self, part: Part) -> Result<Records, String> {
        let path = self.dir.join(part.file());
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Records::new()),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    fn save(&self, part: Part, records: &Records) -> Result<(), String> {
        use std::io::Write;
        let path = self.dir.join(part.file());
        let tmp = path.with_extension("tmp");
        let fail = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(fail)?;
        file.write_all(&serde_json::to_vec_pretty(records).map_err(|e| e.to_string())?).map_err(fail)?;
        file.sync_all().map_err(fail)?;
        std::fs::rename(&tmp, &path).map_err(fail)
    }

    fn describe(&self) -> String {
        format!("the folder {}", self.dir.display())
    }
}

/// Records in the platform database. Only the records that changed since the last save are
/// written, so signing in writes one session, not every account.
pub struct DbAccounts {
    db: Mutex<Box<dyn com::db::Store>>,
    place: String,
    /// What the database holds, as last read or written.
    seen: Mutex<HashMap<Part, Records>>,
}

impl DbAccounts {
    /// Opens the database a config describes (creating its tables if needed).
    pub fn open(cfg: &com::db::DbConfig) -> Result<Self, String> {
        let db = com::db::open(cfg).map_err(|e| format!("cannot open the database {}: {e}", cfg.to_url()))?;
        Ok(Self::new(db, cfg.to_url()))
    }

    /// `place` says where the database is, for [`AccountStore::describe`] (no password).
    pub fn new(db: Box<dyn com::db::Store>, place: String) -> Self {
        Self { db: Mutex::new(db), place, seen: Mutex::new(HashMap::new()) }
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Box<dyn com::db::Store>> {
        self.db.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Moves the accounts in `<workspace>/.auth/` into the database if it holds none yet, and
    /// renames the files to `*.json.moved`. Returns how many accounts moved.
    pub fn import_files(&self, workspace: &Path) -> Result<usize, String> {
        let files = FileAccounts::in_workspace(workspace)?;
        if !files.has_accounts() || !self.load(Part::Users)?.is_empty() {
            return Ok(0);
        }
        let mut moved = 0;
        // Accounts last, so an interrupted move is tried again on the next start.
        for part in [Part::Sessions, Part::Resets, Part::Apps, Part::AppClients, Part::Users] {
            let records = files.load(part)?;
            self.load(part)?;
            self.save(part, &records)?;
            if part == Part::Users {
                moved = records.len();
            }
        }
        for part in Part::ALL {
            let path = files.dir.join(part.file());
            if path.exists() {
                let to = path.with_extension("json.moved");
                std::fs::rename(&path, &to).map_err(|e| format!("moved the accounts into the database, but cannot rename {}: {e}", path.display()))?;
            }
        }
        Ok(moved)
    }
}

impl AccountStore for DbAccounts {
    fn load(&self, part: Part) -> Result<Records, String> {
        let records: Records = self.db().config_list(Some(part.kind())).map_err(|e| e.to_string())?.into_iter().map(|r| (r.name, r.body)).collect();
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).insert(part, records.clone());
        Ok(records)
    }

    fn save(&self, part: Part, records: &Records) -> Result<(), String> {
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        let before = seen.entry(part).or_default();
        let mut db = self.db();
        let kind = part.kind();
        for (name, body) in records {
            if before.get(name) != Some(body) {
                com::db::Configs::new(db.as_mut()).put(kind, name, body, None).map_err(|e| e.to_string())?;
                before.insert(name.clone(), body.clone());
            }
        }
        let gone: Vec<String> = before.keys().filter(|k| !records.contains_key(*k)).cloned().collect();
        for name in gone {
            db.config_delete(kind, &name).map_err(|e| e.to_string())?;
            before.remove(&name);
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("the database {}", self.place)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn database(dir: &Path) -> com::db::DbConfig {
        com::db::DbConfig::from_url(&format!("sqlite://{}/ez.db", dir.display())).unwrap().normalized().unwrap()
    }

    #[test]
    fn files_and_database_keep_records_alike() {
        let dir = tempfile::tempdir().unwrap();
        let stores: Vec<Box<dyn AccountStore>> = vec![Box::new(FileAccounts::in_workspace(dir.path()).unwrap()), Box::new(DbAccounts::open(&database(dir.path())).unwrap())];
        for s in &stores {
            assert!(s.load(Part::Users).unwrap().is_empty());
            let mut users = Records::new();
            users.insert("ann".into(), json!({"owner": true}));
            users.insert("bob".into(), json!({"owner": false}));
            s.save(Part::Users, &users).unwrap();
            users.remove("bob");
            users.insert("ann".into(), json!({"owner": true, "email": "ann@example.com"}));
            s.save(Part::Users, &users).unwrap();
            assert_eq!(s.load(Part::Users).unwrap(), users);
            assert!(s.load(Part::Sessions).unwrap().is_empty());
        }
        // what was saved is there for the next start
        let again = DbAccounts::open(&database(dir.path())).unwrap();
        assert_eq!(again.load(Part::Users).unwrap()["ann"]["email"], "ann@example.com");
        let mut db = com::db::open(&database(dir.path())).unwrap();
        assert!(db.config_get("studio_account", "ann").unwrap().is_some());
        assert!(db.config_get("studio_account", "bob").unwrap().is_none());
    }

    #[test]
    fn accounts_in_files_move_into_an_empty_database_once() {
        let dir = tempfile::tempdir().unwrap();
        let files = FileAccounts::in_workspace(dir.path()).unwrap();
        let mut users = Records::new();
        users.insert("ann".into(), json!({"owner": true}));
        files.save(Part::Users, &users).unwrap();
        let mut sessions = Records::new();
        sessions.insert("ab".repeat(32), json!({"user": "ann"}));
        files.save(Part::Sessions, &sessions).unwrap();

        let db = DbAccounts::open(&database(dir.path())).unwrap();
        assert_eq!(db.import_files(dir.path()).unwrap(), 1);
        assert_eq!(db.load(Part::Users).unwrap(), users);
        assert_eq!(db.load(Part::Sessions).unwrap(), sessions);
        assert!(!dir.path().join(".auth/users.json").exists());
        assert!(dir.path().join(".auth/users.json.moved").is_file());
        assert!(dir.path().join(".auth/sessions.json.moved").is_file());

        // nothing moves again, even if old files come back
        files.save(Part::Users, &Records::from([("eve".to_string(), json!({"owner": true}))])).unwrap();
        assert_eq!(db.import_files(dir.path()).unwrap(), 0);
        assert!(!db.load(Part::Users).unwrap().contains_key("eve"));
    }
}
