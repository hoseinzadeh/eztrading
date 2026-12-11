//! Which database to use and how to reach it.
//!
//! A database is described by a [`DbConfig`], which can be written as one URL (handy on a command
//! line) or as a `[database]` table in `system.toml`:
//!
//! ```text
//! mysql://root@127.0.0.1:3306/eztrading
//! postgres://eztrading@db.example.com/eztrading?tls=require&table.users=ez_users
//! sqlite:///var/lib/eztrading/eztrading.db
//! sqlite::memory:
//! ```
//!
//! The password is never part of the URL that EZTrading prints or passes around. It comes from,
//! in order: the `password` set in the config (discouraged), the environment variable named by
//! `password_env` (default `EZTRADING_DB_PASSWORD`), or the file named by `password_file`.

use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    failed,
    status::{ErrorCode, Status},
};

/// The environment variable a password is read from unless `password_env` names another.
/// The database name used when the config names none.
pub const DEFAULT_DATABASE: &str = "eztrading";

pub const DEFAULT_PASSWORD_ENV: &str = "EZTRADING_DB_PASSWORD";

/// The tables EZTrading uses, by their key in statement files (`{users}`). Each can be renamed with
/// `tables.<key>` in the config, e.g. to share a database with other software.
pub const DEFAULT_TABLES: &[&str] =
    &["users", "permissions", "plugins", "subscriptions", "bots", "configs", "secrets", "ai_answers", "schema_migrations"];

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DbConfig {
    /// The backend: `mysql` (also MariaDB), `postgres`, `sqlite`, or one registered by other code.
    pub backend: String,
    /// The driver used to talk to the database when it is not the backend's own, e.g. backend
    /// `cockroach` with driver `postgres` and its own `statements` file.
    pub driver: Option<String>,
    /// The whole connection as a URL. Fields set next to it take precedence.
    pub url: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    /// The database (schema) name.
    #[serde(alias = "name")]
    pub database: Option<String>,
    pub user: Option<String>,
    /// The password, if it has to be written into the config. Prefer `password_env` or
    /// `password_file`. Never serialized.
    #[serde(alias = "pswd", skip_serializing)]
    pub password: Option<String>,
    /// The environment variable that holds the password (default `EZTRADING_DB_PASSWORD`).
    pub password_env: Option<String>,
    /// A file that holds the password (its first line), readable only by you.
    pub password_file: Option<String>,
    /// The database file for file-based backends such as SQLite (`:memory:` for a throwaway one).
    pub path: Option<String>,
    /// `disable`, `prefer` or `require` (drivers that support TLS).
    pub tls: Option<String>,
    /// A statement file that replaces some or all of the backend's SQL (see `servers/com/sql`).
    pub statements: Option<String>,
    /// Table names, by key (`users`, `plugins`, ...), when they differ from the keys.
    pub tables: BTreeMap<String, String>,
    /// Create the tables on connect if they don't exist (default: on for SQLite, off otherwise).
    pub init_schema: Option<bool>,
    /// Seconds to wait when connecting.
    pub connect_timeout: Option<u64>,
    /// Apply pending schema changes on connect (default: on). Turn off where the database user
    /// can't change tables, and run `ezt-db migrate` as a user who can.
    pub migrate: Option<bool>,
    /// The environment variable that holds the master key for secrets (default
    /// `EZTRADING_MASTER_KEY`). See [`super::vault`].
    pub master_key_env: Option<String>,
    /// A file that holds the master key (its first line), readable only by you.
    pub master_key_file: Option<String>,
    /// A command that prints the master key, e.g. to read it from the system keychain.
    pub master_key_command: Option<String>,
    /// Anything else, passed to the driver as it is.
    pub options: BTreeMap<String, String>,
}

impl fmt::Debug for DbConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DbConfig({})", self.to_url())
    }
}

impl fmt::Display for DbConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_url())
    }
}

fn err(msg: impl ToString) -> Status {
    failed!(msg.to_string(), ErrorCode::Database)
}

/// The driver a backend name means.
pub fn canonical_driver(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "mariadb" | "mysql" => "mysql".into(),
        "postgres" | "postgresql" | "pg" => "postgres".into(),
        "sqlite" | "sqlite3" => "sqlite".into(),
        other => other.into(),
    }
}

/// A table name must be a plain identifier (optionally `schema.table`): it is put into SQL.
pub fn valid_identifier(name: &str) -> bool {
    let part = |p: &str| {
        let mut c = p.chars();
        matches!(c.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
            && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    };
    let parts: Vec<&str> = name.split('.').collect();
    parts.len() <= 2 && parts.iter().all(|p| part(p))
}

impl DbConfig {
    /// Read a config from a URL (see the module docs).
    pub fn from_url(s: &str) -> Result<Self, Status> {
        let mut cfg = Self::default();
        cfg.merge_url(s)?;
        Ok(cfg)
    }

    /// Fill the fields that are not set yet from a URL.
    fn merge_url(&mut self, s: &str) -> Result<(), Status> {
        let url = Url::parse(s.trim()).map_err(|e| err(format!("invalid database URL: {e}")))?;
        let scheme = url.scheme().to_owned();
        if self.backend.is_empty() {
            self.backend = scheme.clone();
        }
        let decode = |s: &str| {
            url::form_urlencoded::parse(format!("x={s}").as_bytes())
                .next()
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        };
        if canonical_driver(&scheme) == "sqlite" {
            if self.path.is_none() {
                let path = match url.host_str() {
                    Some(h) if !h.is_empty() => format!("{h}{}", url.path()),
                    _ => url.path().to_owned(),
                };
                let path = decode(&path);
                if !path.is_empty() {
                    self.path = Some(path);
                }
            }
        } else {
            if self.host.is_none() {
                self.host = url.host_str().filter(|h| !h.is_empty()).map(str::to_owned);
            }
            if self.port.is_none() {
                self.port = url.port();
            }
            if self.database.is_none() {
                let db = url.path().trim_start_matches('/');
                if !db.is_empty() {
                    self.database = Some(decode(db));
                }
            }
            if self.user.is_none() && !url.username().is_empty() {
                self.user = Some(decode(url.username()));
            }
            if self.password.is_none() {
                self.password = url.password().map(decode);
            }
        }
        for (k, v) in url.query_pairs() {
            let (k, v) = (k.into_owned(), v.into_owned());
            match k.as_str() {
                "driver" => set(&mut self.driver, v),
                "user" => set(&mut self.user, v),
                "password_env" => set(&mut self.password_env, v),
                "password_file" => set(&mut self.password_file, v),
                "tls" | "sslmode" => set(&mut self.tls, v),
                "statements" => set(&mut self.statements, v),
                "master_key_env" => set(&mut self.master_key_env, v),
                "master_key_file" => set(&mut self.master_key_file, v),
                "master_key_command" => set(&mut self.master_key_command, v),
                "migrate" => {
                    if self.migrate.is_none() {
                        self.migrate = Some(parse_bool(&v).ok_or_else(|| err("migrate must be true or false"))?);
                    }
                }
                "init_schema" => {
                    if self.init_schema.is_none() {
                        self.init_schema = Some(parse_bool(&v).ok_or_else(|| err("init_schema must be true or false"))?);
                    }
                }
                "connect_timeout" => {
                    if self.connect_timeout.is_none() {
                        self.connect_timeout = Some(v.parse().map_err(|_| err("connect_timeout must be a number of seconds"))?);
                    }
                }
                "password" => {
                    return Err(err(
                        "don't put the password in the database URL; use EZTRADING_DB_PASSWORD or password_file",
                    ))
                }
                _ => {
                    if let Some(t) = k.strip_prefix("table.").or_else(|| k.strip_prefix("tables.")) {
                        self.tables.entry(t.to_owned()).or_insert(v);
                    } else {
                        self.options.entry(k).or_insert(v);
                    }
                }
            }
        }
        Ok(())
    }

    /// Fill in what the `url` field says and check the config.
    pub fn normalized(mut self) -> Result<Self, Status> {
        if let Some(url) = self.url.take() {
            self.merge_url(&url)?;
        }
        if self.backend.is_empty() {
            // A [database] section from before backends existed: host, port, user and pswd for MySQL.
            if self.host.is_some() || self.path.is_none() && self.driver.is_none() {
                self.backend = "mysql".into();
            } else {
                return Err(err("no database backend is set (e.g. backend = \"mysql\" or a URL)"));
            }
        }
        if self.database.is_none() && self.driver_name() != "sqlite" {
            self.database = Some(DEFAULT_DATABASE.into());
        }
        for (key, table) in &self.tables {
            if !valid_identifier(key) || !valid_identifier(table) {
                return Err(err(format!("invalid table name '{key}' = '{table}'")));
            }
        }
        if let Some(t) = &self.tls {
            if !matches!(t.as_str(), "disable" | "prefer" | "require") {
                return Err(err("tls must be disable, prefer or require"));
            }
        }
        Ok(self)
    }

    /// The driver that talks to this database.
    pub fn driver_name(&self) -> String {
        canonical_driver(self.driver.as_deref().unwrap_or(&self.backend))
    }

    /// A table's name in the database.
    pub fn table<'a>(&'a self, key: &'a str) -> &'a str {
        self.tables.get(key).map(String::as_str).unwrap_or(key)
    }

    pub fn init_schema(&self) -> bool {
        self.init_schema.unwrap_or(self.driver_name() == "sqlite")
    }

    pub fn migrate(&self) -> bool {
        self.migrate.unwrap_or(true)
    }

    /// The password, from the config, the environment, or the password file.
    pub fn password(&self) -> Result<Option<String>, Status> {
        if let Some(p) = &self.password {
            return Ok(Some(p.clone()));
        }
        let var = self.password_env.as_deref().unwrap_or(DEFAULT_PASSWORD_ENV);
        if let Ok(p) = std::env::var(var) {
            if !p.is_empty() {
                return Ok(Some(p));
            }
        }
        if let Some(file) = &self.password_file {
            let file = expand_home(file);
            let text = std::fs::read_to_string(&file)
                .map_err(|e| err(format!("could not read the database password file {file}: {e}")))?;
            return Ok(text.lines().next().map(str::to_owned));
        }
        Ok(None)
    }

    /// The config as a URL, without the password: safe to print, log or pass to another process.
    pub fn to_url(&self) -> String {
        let mut s = format!("{}:", if self.backend.is_empty() { "unknown" } else { &self.backend });
        if self.driver_name() == "sqlite" {
            let path = self.path.clone().unwrap_or_default();
            if path.starts_with('/') {
                s += "//";
            }
            s += &path;
        } else {
            s += "//";
            if let Some(u) = &self.user {
                s += &url::form_urlencoded::byte_serialize(u.as_bytes()).collect::<String>();
                s += "@";
            }
            s += self.host.as_deref().unwrap_or("");
            if let Some(p) = self.port {
                s += &format!(":{p}");
            }
            if let Some(d) = &self.database {
                s += "/";
                s += &url::form_urlencoded::byte_serialize(d.as_bytes()).collect::<String>();
            }
        }
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        let mut any = false;
        let mut add = |k: &str, v: &str| {
            any = true;
            q.append_pair(k, v);
        };
        if let Some(v) = &self.driver {
            add("driver", v);
        }
        if let Some(v) = &self.tls {
            add("tls", v);
        }
        if let Some(v) = &self.password_env {
            add("password_env", v);
        }
        if let Some(v) = &self.password_file {
            add("password_file", v);
        }
        if let Some(v) = &self.statements {
            add("statements", v);
        }
        if let Some(v) = self.init_schema {
            add("init_schema", if v { "true" } else { "false" });
        }
        if let Some(v) = self.connect_timeout {
            add("connect_timeout", &v.to_string());
        }
        if let Some(v) = self.migrate {
            add("migrate", if v { "true" } else { "false" });
        }
        if let Some(v) = &self.master_key_env {
            add("master_key_env", v);
        }
        if let Some(v) = &self.master_key_file {
            add("master_key_file", v);
        }
        if let Some(v) = &self.master_key_command {
            add("master_key_command", v);
        }
        for (k, v) in &self.tables {
            add(&format!("table.{k}"), v);
        }
        for (k, v) in &self.options {
            add(k, v);
        }
        if any {
            s += "?";
            s += &q.finish();
        }
        s
    }
}

fn set(field: &mut Option<String>, v: String) {
    if field.is_none() {
        *field = Some(v);
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub(crate) fn expand_home(path: &str) -> String {
    match (path.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{home}/{rest}"),
        _ => path.to_owned(),
    }
}

/// The database options every server takes on its command line.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct DbArgs {
    /// The database as a URL without the password, e.g. mysql://root@127.0.0.1:3306/eztrading,
    /// postgres://user@host/eztrading or sqlite:///path/to/eztrading.db (see docs/database.md)
    #[arg(long, env = "EZTRADING_DB_URL")]
    pub db_url: Option<String>,

    /// Old form: the MySQL server's address (host:port). Use --db-url instead
    #[arg(long)]
    pub db: Option<String>,

    /// Old form: the MySQL user. Use --db-url instead
    #[arg(long)]
    pub db_user: Option<String>,

    /// The database password. Prefer the environment variable or --db-password-file: a password
    /// on the command line can be seen by other users of the machine
    #[arg(long, env = "EZTRADING_DB_PASSWORD", hide_env_values = true)]
    pub db_password: Option<String>,

    /// A file holding the database password
    #[arg(long)]
    pub db_password_file: Option<String>,
}

impl DbArgs {
    /// The database these options describe. Without `--db-url`, the old MySQL options apply, with
    /// their old defaults (`127.0.0.1:3306`, user `root`, database `eztrading`).
    pub fn config(&self) -> Result<DbConfig, Status> {
        let mut cfg = if let Some(url) = &self.db_url {
            DbConfig::from_url(url)?
        } else {
            let addr = self.db.clone().unwrap_or_else(|| "127.0.0.1:3306".into());
            let (host, port) = match addr.rsplit_once(':') {
                Some((h, p)) => (h.to_owned(), Some(p.parse().map_err(|_| err(format!("invalid --db address {addr}")))?)),
                None => (addr.clone(), None),
            };
            DbConfig {
                backend: "mysql".into(),
                host: Some(host),
                port,
                database: Some("eztrading".into()),
                user: Some(self.db_user.clone().unwrap_or_else(|| "root".into())),
                ..Default::default()
            }
        };
        if let Some(u) = &self.db_user {
            cfg.user = Some(u.clone());
        }
        if let Some(p) = &self.db_password {
            if !p.is_empty() {
                cfg.password = Some(p.clone());
            }
        }
        if let Some(f) = &self.db_password_file {
            cfg.password_file = Some(f.clone());
        }
        cfg.normalized()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_url_round_trip() {
        let c = DbConfig::from_url("mysql://root@db.local:3307/ez?tls=require&table.users=ez_users&charset=utf8mb4")
            .unwrap()
            .normalized()
            .unwrap();
        assert_eq!(c.backend, "mysql");
        assert_eq!(c.host.as_deref(), Some("db.local"));
        assert_eq!(c.port, Some(3307));
        assert_eq!(c.database.as_deref(), Some("ez"));
        assert_eq!(c.user.as_deref(), Some("root"));
        assert_eq!(c.tls.as_deref(), Some("require"));
        assert_eq!(c.table("users"), "ez_users");
        assert_eq!(c.table("bots"), "bots");
        assert_eq!(c.options.get("charset").map(String::as_str), Some("utf8mb4"));
        let again = DbConfig::from_url(&c.to_url()).unwrap().normalized().unwrap();
        assert_eq!(again, c);
    }

    #[test]
    fn sqlite_urls() {
        let c = DbConfig::from_url("sqlite:///var/lib/ez.db").unwrap();
        assert_eq!(c.path.as_deref(), Some("/var/lib/ez.db"));
        assert_eq!(c.to_url(), "sqlite:///var/lib/ez.db");
        let m = DbConfig::from_url("sqlite::memory:").unwrap();
        assert_eq!(m.path.as_deref(), Some(":memory:"));
        assert!(m.init_schema());
        let r = DbConfig::from_url("sqlite:data/ez.db").unwrap();
        assert_eq!(r.path.as_deref(), Some("data/ez.db"));
    }

    #[test]
    fn password_never_printed() {
        let c = DbConfig::from_url("postgres://me:secret@h/db").unwrap();
        assert_eq!(c.password.as_deref(), Some("secret"));
        assert!(!c.to_url().contains("secret"));
        assert!(!format!("{c:?}").contains("secret"));
        assert!(DbConfig::from_url("mysql://h/db?password=x").is_err());
    }

    #[test]
    fn password_file() {
        let dir = std::env::temp_dir().join(format!("ez-db-pw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("pw");
        std::fs::write(&f, "hunter2\n").unwrap();
        let c = DbConfig {
            backend: "mysql".into(),
            password_env: Some("EZ_TEST_UNSET_VAR_1234".into()),
            password_file: Some(f.display().to_string()),
            ..Default::default()
        };
        assert_eq!(c.password().unwrap().as_deref(), Some("hunter2"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_bad_table_names() {
        let c = DbConfig::from_url("sqlite::memory:?table.users=users;drop").unwrap();
        assert!(c.normalized().is_err());
        assert!(valid_identifier("ez.users"));
        assert!(!valid_identifier("1users"));
    }

    #[test]
    fn toml_table() {
        let c: DbConfig = toml::from_str(
            "backend = \"mariadb\"\nhost = \"10.0.0.2\"\nport = 3306\nname = \"ez\"\nuser = \"ez\"\npswd = \"pw\"\n[tables]\nbots = \"ez_bots\"\n",
        )
        .unwrap();
        let c = c.normalized().unwrap();
        assert_eq!(c.driver_name(), "mysql");
        assert_eq!(c.database.as_deref(), Some("ez"));
        assert_eq!(c.password.as_deref(), Some("pw"));
        assert_eq!(c.table("bots"), "ez_bots");
        let url_form: DbConfig = toml::from_str("url = \"postgres://ez@h:5433/ez\"\n").unwrap();
        let url_form = url_form.normalized().unwrap();
        assert_eq!((url_form.backend.as_str(), url_form.port), ("postgres", Some(5433)));
    }

    #[test]
    fn legacy_system_toml() {
        let cfg: DbConfig = toml::from_str("host = \"10.0.0.2\"\nport = 3306\nuser = \"root\"\npswd = \"x\"").unwrap();
        let cfg = cfg.normalized().unwrap();
        assert_eq!(cfg.driver_name(), "mysql");
        assert_eq!(cfg.database.as_deref(), Some("eztrading"));
        assert_eq!(cfg.password().unwrap().as_deref(), Some("x"));
    }

    #[test]
    fn legacy_args() {
        let a = DbArgs { db: Some("10.1.1.5:3306".into()), db_user: Some("ez".into()), ..Default::default() };
        let c = a.config().unwrap();
        assert_eq!(c.to_url(), "mysql://ez@10.1.1.5:3306/eztrading");
    }
}
