//! Where Studio keeps market-data providers: always in a database, never in files.
//!
//! With `--db-url` (or `EZTRADING_DB_URL`) that is the platform database, shared with the data
//! server. Without one, Studio uses a SQLite database of its own in the workspace
//! (`.studio/data.db`), so a single machine needs no database server. Either way key values the
//! user saves are encrypted with the master key (`EZTRADING_MASTER_KEY`, or `master_key_file` /
//! `master_key_command` in the URL; see docs/database.md). For its own database Studio makes a
//! key itself when none is set and keeps it in `.studio/master.key`, readable only by its user,
//! so keys can be saved from the page without setting anything up. With a shared database and no
//! master key, providers can still be added and their keys read from a variable or a file.

use std::path::Path;
use std::sync::Arc;

use com::db::{DataConfig, DbConfig, MasterKey, Vault};
use ezt_data::Registry;

fn status_text(s: com::status::Status) -> String {
    match s {
        com::status::Status::Failed(e) => e.what().to_owned(),
        other => other.to_string(),
    }
}

/// The providers kept in the database `cfg` describes.
pub fn database(cfg: &DbConfig) -> Result<Registry, String> {
    let config = DataConfig::open(cfg).map_err(|e| format!("cannot keep market-data providers in the database {}: {}", cfg.to_url(), status_text(e)))?;
    Ok(Registry::with_config(config))
}

/// The SQLite database Studio keeps in a workspace when it has no `--db-url`.
pub fn workspace_db(root: &Path) -> Result<DbConfig, String> {
    let dir = root.join(".studio");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = std::fs::canonicalize(&dir).map_err(|e| format!("cannot open {}: {e}", dir.display()))?.join("data.db");
    DbConfig::from_url(&format!("sqlite://{}", path.display())).map_err(status_text)
}

/// The workspace's own database. Secrets are sealed with the master key if one is set (the
/// workspace's own key then still opens what it sealed), otherwise with the workspace's own.
pub fn workspace_config(root: &Path) -> Result<Arc<DataConfig>, String> {
    let cfg = workspace_db(root)?;
    let failed = |e| format!("cannot keep market-data providers in the database {}: {}", cfg.to_url(), status_text(e));
    let own = root.join(".studio").join("master.key");
    let mut previous = MasterKey::load_previous().map_err(failed)?;
    let current = match MasterKey::load(&cfg).map_err(failed)? {
        Some(set) => {
            if own.is_file() {
                previous.push(own_key(&own)?);
            }
            set
        }
        None => own_key(&own)?,
    };
    let db = com::db::open(&cfg).map_err(failed)?;
    Ok(Arc::new(DataConfig::new(db, Some(Vault::new(current).with_previous(previous)), cfg.to_url())))
}

/// The key in `path`, made first if there is none.
fn own_key(path: &Path) -> Result<MasterKey, String> {
    use std::io::Write;
    let fail = |e: String| format!("cannot use the key file {}: {e}", path.display());
    let mut new = std::fs::OpenOptions::new();
    new.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut new, 0o600);
    match new.open(path) {
        Ok(mut f) => writeln!(f, "{}", MasterKey::generate()).and_then(|()| f.sync_all()).map_err(|e| fail(e.to_string()))?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(fail(e.to_string())),
    }
    let text = std::fs::read_to_string(path).map_err(|e| fail(e.to_string()))?;
    MasterKey::parse(&text).map_err(|e| fail(status_text(e)))
}

/// The providers kept in the workspace's own database.
pub fn workspace(root: &Path) -> Result<Registry, String> {
    Ok(Registry::with_config(workspace_config(root)?))
}

/// Providers in an in-memory database with a fixed master key, for tests.
pub fn for_tests() -> (Registry, Arc<DataConfig>) {
    let db = com::db::open(&DbConfig::from_url("sqlite::memory:").expect("url")).expect("sqlite");
    let config = Arc::new(DataConfig::new(db, Some(com::db::Vault::new(com::db::MasterKey::from_bytes([9; 32]))), "sqlite::memory:".into()));
    (Registry::with_config(config.clone()), config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ezt_data::ConfigSource;

    #[test]
    fn a_workspace_saves_keys_without_any_setup_and_opens_them_again() {
        let dir = tempfile::tempdir().unwrap();
        workspace_config(dir.path()).unwrap().set_secret("data_provider/p/KEY", "value").unwrap();
        assert_eq!(workspace_config(dir.path()).unwrap().secret("data_provider/p/KEY").unwrap().as_deref(), Some("value"));
        let key = dir.path().join(".studio").join("master.key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // With another key (here: a lost key file) the saved value can't be read, and saving it again works.
        std::fs::remove_file(&key).unwrap();
        let again = workspace_config(dir.path()).unwrap();
        assert!(again.secret("data_provider/p/KEY").is_err());
        again.set_secret("data_provider/p/KEY", "new").unwrap();
        assert_eq!(again.secret("data_provider/p/KEY").unwrap().as_deref(), Some("new"));
    }
}
