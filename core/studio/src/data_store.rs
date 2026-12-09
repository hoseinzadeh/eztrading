//! Where Studio keeps market-data providers: always in a database, never in files.
//!
//! With `--db-url` (or `EZTRADING_DB_URL`) that is the platform database, shared with the data
//! server. Without one, Studio uses a SQLite database of its own in the workspace
//! (`.studio/data.db`), so a single machine needs no database server. Either way key values the
//! user saves are encrypted with the master key (`EZTRADING_MASTER_KEY`, or `master_key_file` /
//! `master_key_command` in the URL; see docs/database.md). Without a master key, providers can
//! still be added and their keys read from a variable or a file on the server.

use std::path::Path;
use std::sync::Arc;

use com::db::{DataConfig, DbConfig};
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

/// The providers kept in the workspace's own database.
pub fn workspace(root: &Path) -> Result<Registry, String> {
    database(&workspace_db(root)?)
}

/// Providers in an in-memory database with a fixed master key, for tests.
pub fn for_tests() -> (Registry, Arc<DataConfig>) {
    let db = com::db::open(&DbConfig::from_url("sqlite::memory:").expect("url")).expect("sqlite");
    let config = Arc::new(DataConfig::new(db, Some(com::db::Vault::new(com::db::MasterKey::from_bytes([9; 32]))), "sqlite::memory:".into()));
    (Registry::with_config(config.clone()), config)
}
