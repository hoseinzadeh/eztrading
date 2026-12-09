//! The backends EZTrading can use, how to open one, and how a settings page describes them.

use std::sync::{Arc, RwLock};

use once_cell::sync::Lazy;
use serde::Serialize;
use serde_json::{json, Value as Json};

use super::{config::DbConfig, store::DbResult, Store};
use crate::{
    failed,
    status::{ErrorCode, Status},
};

/// The kind of a settings field, so a settings page knows how to show it.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    Number,
    /// Never shown back once saved; stored outside the config file where possible.
    Secret,
    Path,
    Bool,
    Select,
    /// Key/value pairs.
    Map,
}

/// One setting of a backend.
#[derive(Clone, Debug, Serialize)]
pub struct Field {
    /// The [`DbConfig`] field it sets (`host`, `tables`, ...).
    pub key: &'static str,
    pub label: &'static str,
    pub kind: FieldKind,
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Json>,
    pub help: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<&'static str>,
}

impl Field {
    pub const fn new(key: &'static str, label: &'static str, kind: FieldKind, help: &'static str) -> Self {
        Self { key, label, kind, required: false, default: None, help, options: Vec::new() }
    }

    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    pub fn default(mut self, v: Json) -> Self {
        self.default = Some(v);
        self
    }

    pub fn options(mut self, o: &[&'static str]) -> Self {
        self.options = o.to_vec();
        self
    }
}

/// What a settings page needs to know about a backend.
#[derive(Clone, Debug, Serialize)]
pub struct BackendInfo {
    /// The value of `backend` in the config.
    pub name: String,
    pub label: String,
    pub help: String,
    pub fields: Vec<Field>,
}

pub type OpenFn = Arc<dyn Fn(&DbConfig) -> DbResult<Box<dyn Store>> + Send + Sync>;

/// A backend: its description and how to open it.
#[derive(Clone)]
pub struct Backend {
    pub info: BackendInfo,
    pub open: OpenFn,
}

fn server_fields(port: u16) -> Vec<Field> {
    use FieldKind::*;
    vec![
        Field::new("host", "Host", Text, "The database server's name or address").required().default(json!("127.0.0.1")),
        Field::new("port", "Port", Number, "").default(json!(port)),
        Field::new("database", "Database", Text, "The database (schema) EZTrading uses").required().default(json!("eztrading")),
        Field::new("user", "User", Text, "").required(),
        Field::new("password", "Password", Secret, "Kept in the EZTRADING_DB_PASSWORD environment variable or a password file, not in system.toml"),
        Field::new("password_file", "Password file", Path, "A file on each server machine holding the password"),
        Field::new("tls", "Encryption (TLS)", Select, "").options(&["prefer", "require", "disable"]).default(json!("prefer")),
        Field::new("connect_timeout", "Connect timeout (seconds)", Number, ""),
    ]
}

/// Settings every SQL backend has.
pub fn common_fields() -> Vec<Field> {
    use FieldKind::*;
    vec![
        Field::new("tables", "Table names", Map, "Rename EZTrading's tables (users, permissions, plugins, subscriptions, bots), e.g. to share a database"),
        Field::new("statements", "Statement file", Path, "A file that replaces some or all of EZTrading's SQL for this database"),
        Field::new("init_schema", "Create tables on connect", Bool, "Create EZTrading's tables if they don't exist"),
        Field::new("migrate", "Apply schema changes on connect", Bool, "Off where the database user can't change tables; then run `ezt-db migrate` as one who can").default(json!(true)),
        Field::new("master_key_env", "Master key variable", Text, "The environment variable that holds the key that encrypts stored secrets").default(json!("EZTRADING_MASTER_KEY")),
        Field::new("master_key_file", "Master key file", Path, "Or a file holding the key, readable only by you"),
        Field::new("master_key_command", "Master key command", Text, "Or a command that prints the key, e.g. from the system keychain"),
        Field::new("driver", "Driver", Text, "For a database that speaks another's protocol, e.g. CockroachDB with the postgres driver"),
        Field::new("options", "Driver options", Map, "Passed to the driver as they are"),
    ]
}

fn builtins() -> Vec<Backend> {
    #[allow(unused_mut)]
    let mut v: Vec<Backend> = vec![];
    #[cfg(feature = "mysql")]
    v.push(Backend {
        info: BackendInfo {
            name: "mysql".into(),
            label: "MySQL / MariaDB".into(),
            help: "The default for a cluster: one server that every EZTrading server connects to".into(),
            fields: server_fields(3306),
        },
        open: Arc::new(super::drivers::mysql::open),
    });
    #[cfg(feature = "postgres")]
    v.push(Backend {
        info: BackendInfo {
            name: "postgres".into(),
            label: "PostgreSQL".into(),
            help: "PostgreSQL, or a database that speaks its protocol (Neon, Supabase, CockroachDB, ...)".into(),
            fields: server_fields(5432),
        },
        open: Arc::new(super::drivers::postgres::open),
    });
    #[cfg(feature = "sqlite")]
    v.push(Backend {
        info: BackendInfo {
            name: "sqlite".into(),
            label: "SQLite (a file, no server)".into(),
            help: "For one machine: trying EZTrading, development and tests".into(),
            fields: vec![Field::new("path", "Database file", FieldKind::Path, "Created if it doesn't exist; :memory: for a throwaway database")
                .required()
                .default(json!("~/.eztrading/eztrading.db"))],
        },
        open: Arc::new(super::drivers::sqlite::open),
    });
    v
}

static REGISTRY: Lazy<RwLock<Vec<Backend>>> = Lazy::new(|| RwLock::new(builtins()));

/// Add a backend, or replace the one with the same name. This is how a database that EZTrading
/// doesn't ship (SQL or not) plugs in: implement [`Store`] (or a [`super::sql::SqlDriver`] plus a
/// statement file) and register it before the servers open the database.
pub fn register_backend(b: Backend) {
    let mut r = REGISTRY.write().unwrap();
    r.retain(|x| x.info.name != b.info.name);
    r.push(b);
}

/// The backends that can be opened, as a settings page lists them.
pub fn backends() -> Vec<BackendInfo> {
    REGISTRY.read().unwrap().iter().map(|b| b.info.clone()).collect()
}

/// Open the database a config describes (creating its tables first if `init_schema` says so).
pub fn open(cfg: &DbConfig) -> DbResult<Box<dyn Store>> {
    let cfg = cfg.clone().normalized()?;
    let driver = cfg.driver_name();
    let found = {
        let r = REGISTRY.read().unwrap();
        r.iter()
            .find(|b| b.info.name == cfg.backend)
            .or_else(|| r.iter().find(|b| b.info.name == driver))
            .map(|b| b.open.clone())
    };
    let Some(open) = found else {
        return Err(failed!(
            format!(
                "no database backend '{}' (available: {}); it may need a Cargo feature or a registered driver",
                cfg.backend,
                backends().iter().map(|b| b.name.clone()).collect::<Vec<_>>().join(", ")
            ),
            ErrorCode::Database
        ));
    };
    let mut store = open(&cfg)?;
    if cfg.init_schema() {
        store.init_schema()?;
    }
    if cfg.migrate() {
        for m in store.migrate()? {
            eprintln!("Database: applied migration {m}");
        }
    }
    Ok(store)
}

/// Connect, check the connection and close it again; the answer says where it connected.
pub fn test_connection(cfg: &DbConfig) -> Result<String, Status> {
    let mut store = open(cfg)?;
    store.ping()?;
    Ok(format!("Connected to {}", cfg.clone().normalized()?.to_url()))
}

/// The database section of a settings page: the backends with their fields, and the actions.
///
/// ```json
/// { "section": "database", "title": "Database", "key": "backend",
///   "backends": [ { "name": "mysql", "label": "MySQL / MariaDB", "help": "...",
///                   "fields": [ { "key": "host", "label": "Host", "kind": "text", "required": true, ... } ] } ],
///   "common": [ ...fields every backend has... ],
///   "actions": [ { "id": "test_connection", "label": "Test connection" } ] }
/// ```
///
/// The values a page saves are a [`DbConfig`] (as TOML or JSON), except `secret` fields, which
/// belong in the environment or a password file.
pub fn settings_schema() -> Json {
    json!({
        "section": "database",
        "title": "Database",
        "key": "backend",
        "backends": backends(),
        "common": common_fields(),
        "actions": [ { "id": "test_connection", "label": "Test connection" } ],
    })
}
