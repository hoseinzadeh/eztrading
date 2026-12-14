//! A [`Store`] for SQL databases, driven by a statement file.
//!
//! Each SQL backend is two things:
//! - a [`SqlDriver`]: a few lines that run a statement with named parameters and turn rows into
//!   [`Row`]s, and
//! - a statement file (`servers/com/sql/<backend>.toml`): every query EZTrading makes, written in
//!   that database's SQL, with `:name` parameters and `{table}` placeholders.
//!
//! So a new SQL database needs a driver (or reuses one: CockroachDB speaks PostgreSQL) and a
//! statement file, and a user can replace any statement with `statements = "my.toml"` in the config.

use std::collections::{BTreeMap, HashMap};

use chrono::{NaiveDate, NaiveDateTime, Timelike};

use super::{
    config::{DbConfig, DEFAULT_TABLES},
    store::{ConfigRecord, DbResult, PluginListing, SealedSecret, SecretInfo, StoredAnswer, StoredBot, Subscription},
    value::{Params, Row, Value},
    Plan, Plugin, Store, User,
};
use crate::{
    data::Contents,
    db_params, failed,
    net::{PluginId, PluginName, RunId, UserId},
    status::{ErrorCode, Status},
};

/// The statements a statement file must define, with the columns each query must return.
pub const REQUIRED_STATEMENTS: &[(&str, &str)] = &[
    ("ping", "any"),
    ("begin", "-"),
    ("commit", "-"),
    ("rollback", "-"),
    ("users.list", "id, name, lastname, email, phonenumber, joined, follow, simulate, develop, earn"),
    ("users.insert", "params :name :lastname :email :phonenumber; returns the new id"),
    ("users.insert_permissions", "params :user_id :follow :simulate :develop :earn"),
    ("plugins.insert", "params :user_id :name :source :machines :lib :version :price :published; returns the new id"),
    ("plugins.by_id", "id, user_id, name, source, machines, lib, version, price, date, published"),
    ("plugins.by_name", "same columns as plugins.by_id; params :user_id :name"),
    ("plugins.all", "same columns as plugins.by_id"),
    ("plugins.save", "params :id :user_id :name :source :machines :lib :version :price :date :published"),
    ("plugins.name", "name"),
    ("plugins.lib", "name, lib"),
    ("plugins.listings", "id, owner_id, owner_name, owner_lastname, owner_email, name, machines, version, price, date, published"),
    ("subscriptions.insert", "params :user_id :plugin_id :renew :expire"),
    ("subscriptions.delete", "params :user_id :plugin_id"),
    ("subscriptions.by_plugin", "user_id, expire"),
    ("bots.insert", "params :user_id :plugin_id :machine :server_id; returns the new id"),
    ("bots.delete", "params :id"),
    ("bots.update", "params :id :machine"),
    ("bots.by_id", "id, user_id, plugin_id, machine, server_id"),
    ("bots.plugins_for_server", "plugin_id; params :server_id (may be NULL, compare null-safely)"),
    ("bots.for_plugin_server", "id, user_id, plugin_id, machine, server_id"),
    ("bots.all", "id, user_id, plugin_id, plugin_name, machine, server_id"),
    ("schema_migrations.create", "create the table of applied migrations if it doesn't exist"),
    ("schema_migrations.applied", "id"),
    ("schema_migrations.record", "params :id :name :applied_at"),
    ("configs.get", "kind, name, version, body, created_at, updated_at; params :owner :kind :name"),
    ("configs.list", "same columns as configs.get, ordered by kind and name; params :owner"),
    ("configs.by_kind", "same columns as configs.get; params :owner :kind"),
    ("configs.insert", "params :owner :kind :name :body :now; version 1"),
    ("configs.update", "params :owner :kind :name :body :now :version; only where the version matches, then version + 1"),
    ("configs.delete", "params :owner :kind :name"),
    ("configs.set_shared", "params :owner :kind :name :shared"),
    ("configs.shared", "name; params :kind; owner 0 and shared only"),
    ("secrets.get", "name, key_id, nonce, ciphertext, version, created_at, updated_at; params :name"),
    ("secrets.list", "name, key_id, version, created_at, updated_at"),
    ("secrets.insert", "params :name :key_id :nonce :ciphertext :now; version 1"),
    ("secrets.update", "params :name :key_id :nonce :ciphertext :now; version + 1"),
    ("secrets.version", "version; params :name"),
    ("secrets.delete", "params :name"),
    ("ai_answers.insert", "params :source :conn :question_key :answer :error :now; returns the new id"),
    ("ai_answers.find", "answer; params :conn :question_key; the newest row with an answer, at most one"),
    ("ai_answers.by_source", "id, source, conn, question_key, answer, error, created_at; params :source; oldest first"),
];

/// A schema change: statements run once, in order of `id`.
#[derive(Clone, Debug, PartialEq)]
pub struct Migration {
    pub id: i64,
    pub name: String,
    pub up: Vec<String>,
}

/// The statement files that ship with EZTrading, by driver.
pub fn builtin_statements(driver: &str) -> Option<&'static str> {
    match driver {
        "mysql" => Some(include_str!("../../sql/mysql.toml")),
        "postgres" => Some(include_str!("../../sql/postgres.toml")),
        "sqlite" => Some(include_str!("../../sql/sqlite.toml")),
        _ => None,
    }
}

fn err(msg: impl ToString) -> Status {
    failed!(msg.to_string(), ErrorCode::Database)
}

/// A backend's statements, by key (`plugins.by_id`), with table names filled in.
#[derive(Clone, Debug, Default)]
pub struct Statements {
    stmts: HashMap<String, String>,
    schema: Vec<String>,
    migrations: Vec<Migration>,
}

impl Statements {
    /// Read a statement file. Top-level strings and strings in tables become keys (`[plugins]
    /// by_id = "..."` is `plugins.by_id`); the `schema` list holds the statements that create the
    /// tables.
    pub fn parse(text: &str) -> DbResult<Self> {
        let value: toml::Table = text.parse().map_err(|e| err(format!("invalid statement file: {e}")))?;
        let mut res = Self::default();
        fn walk(prefix: &str, t: &toml::Table, res: &mut Statements) -> DbResult<()> {
            for (k, v) in t {
                let key = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                match v {
                    toml::Value::String(s) => {
                        res.stmts.insert(key, s.clone());
                    }
                    toml::Value::Table(t) => walk(&key, t, res)?,
                    toml::Value::Array(a) if key == "migrations" => {
                        for m in a {
                            let t = m.as_table().ok_or_else(|| err("each migration must be a table"))?;
                            let id = t.get("id").and_then(toml::Value::as_integer).ok_or_else(|| err("a migration needs an integer id"))?;
                            let name = t.get("name").and_then(toml::Value::as_str).unwrap_or("").to_owned();
                            let up = t
                                .get("up")
                                .and_then(toml::Value::as_array)
                                .ok_or_else(|| err(format!("migration {id} needs `up`, a list of statements")))?
                                .iter()
                                .map(|v| v.as_str().map(str::to_owned).ok_or_else(|| err(format!("migration {id}: `up` must be a list of statements"))))
                                .collect::<DbResult<Vec<_>>>()?;
                            res.migrations.retain(|m| m.id != id);
                            res.migrations.push(Migration { id, name, up });
                        }
                        res.migrations.sort_by_key(|m| m.id);
                    }
                    toml::Value::Array(a) if key == "schema" => {
                        res.schema = a
                            .iter()
                            .map(|v| v.as_str().map(str::to_owned).ok_or_else(|| err("schema must be a list of statements")))
                            .collect::<DbResult<_>>()?;
                    }
                    _ => return Err(err(format!("statement '{key}' must be a string"))),
                }
            }
            Ok(())
        }
        walk("", &value, &mut res)?;
        Ok(res)
    }

    /// Replace statements with the ones `other` defines.
    pub fn merge(&mut self, other: Statements) {
        self.stmts.extend(other.stmts);
        if !other.schema.is_empty() {
            self.schema = other.schema;
        }
        for m in other.migrations {
            self.migrations.retain(|x| x.id != m.id);
            self.migrations.push(m);
        }
        self.migrations.sort_by_key(|m| m.id);
    }

    /// The statements for a config: the built-in file for its driver (if any), then its own
    /// `statements` file, with table names filled in. Fails if a required statement is missing.
    pub fn for_config(cfg: &DbConfig) -> DbResult<Self> {
        let mut res = match builtin_statements(&cfg.driver_name()) {
            Some(text) => Self::parse(text)?,
            None => Self::default(),
        };
        if let Some(path) = &cfg.statements {
            let text = std::fs::read_to_string(path)
                .map_err(|e| err(format!("could not read the statement file {path}: {e}")))?;
            res.merge(Self::parse(&text)?);
        }
        let mut tables: BTreeMap<&str, &str> = DEFAULT_TABLES.iter().map(|t| (*t, *t)).collect();
        for (k, v) in &cfg.tables {
            tables.insert(k, v);
        }
        let fill = |s: &str| {
            let mut s = s.to_owned();
            for (k, v) in &tables {
                s = s.replace(&format!("{{{k}}}"), v);
            }
            s
        };
        res.stmts = res.stmts.iter().map(|(k, v)| (k.clone(), fill(v))).collect();
        res.schema = res.schema.iter().map(|s| fill(s)).collect();
        for m in &mut res.migrations {
            m.up = m.up.iter().map(|s| fill(s)).collect();
        }
        let missing: Vec<&str> = REQUIRED_STATEMENTS
            .iter()
            .map(|(k, _)| *k)
            .filter(|k| !res.stmts.contains_key(*k))
            .collect();
        if !missing.is_empty() {
            return Err(err(format!(
                "the statements for database backend '{}' are missing: {}",
                cfg.backend,
                missing.join(", ")
            )));
        }
        Ok(res)
    }

    pub fn get(&self, key: &str) -> DbResult<&str> {
        self.stmts.get(key).map(String::as_str).ok_or_else(|| err(format!("no statement '{key}'")))
    }

    pub fn schema(&self) -> &[String] {
        &self.schema
    }

    pub fn migrations(&self) -> &[Migration] {
        &self.migrations
    }
}

/// Runs SQL on one connection. Statements use `:name` parameters; a driver whose database
/// numbers its parameters converts them (see [`named_to_numbered`]).
pub trait SqlDriver: Send {
    /// Run a statement and return the number of rows it changed.
    fn execute(&mut self, sql: &str, params: &Params) -> DbResult<u64>;
    /// Run a query and return its rows.
    fn query(&mut self, sql: &str, params: &Params) -> DbResult<Vec<Row>>;
    /// Run an INSERT and return the new row's id: the first column of the first row the statement
    /// returns (`RETURNING id`), or the connection's last insert id.
    fn insert(&mut self, sql: &str, params: &Params) -> DbResult<i64>;
    /// Run statements without parameters (transaction control, schema).
    fn batch(&mut self, sql: &str) -> DbResult<()>;
}

/// Opens a connection for a [`SqlStore`]; called again to reconnect.
pub type Connector = Box<dyn FnMut() -> DbResult<Box<dyn SqlDriver>> + Send>;

/// A [`Store`] for any SQL database with a driver and a statement file.
pub struct SqlStore {
    name: String,
    stmts: Statements,
    conn: Option<Box<dyn SqlDriver>>,
    connect: Connector,
    in_tx: bool,
    /// Whose records and secrets are read and written (0: the admin).
    owner: u32,
}

impl SqlStore {
    /// Connect with the statements for this config.
    pub fn open(cfg: &DbConfig, connect: Connector) -> DbResult<Self> {
        let stmts = Statements::for_config(cfg)?;
        Self::with_statements(cfg.backend.clone(), stmts, connect)
    }

    pub fn with_statements(name: String, stmts: Statements, mut connect: Connector) -> DbResult<Self> {
        let conn = Some(connect()?);
        Ok(Self { name, stmts, conn, connect, in_tx: false, owner: 0 })
    }

    /// The name a secret is stored under: the admin's as given, a user's behind `@<id>/`.
    fn stored_secret(&self, name: &str) -> DbResult<String> {
        match self.owner {
            0 if name.starts_with('@') => Err(err(format!("a secret's name can't start with `@`: {name}"))),
            0 => Ok(name.to_owned()),
            o => Ok(format!("@{o}/{name}")),
        }
    }

    fn driver(&mut self) -> DbResult<&mut Box<dyn SqlDriver>> {
        if self.conn.is_none() {
            self.conn = Some((self.connect)()?);
        }
        Ok(self.conn.as_mut().unwrap())
    }

    /// Run `f` on the connection. After an error outside a transaction, check the connection and
    /// drop it if it is gone, so the next call reconnects.
    fn run<T>(&mut self, f: impl FnOnce(&mut dyn SqlDriver, &Statements) -> DbResult<T>) -> DbResult<T> {
        let in_tx = self.in_tx;
        self.driver()?;
        let Self { conn, stmts, name, .. } = self;
        let drv = conn.as_mut().unwrap();
        let res = f(drv.as_mut(), stmts);
        if res.is_err() && !in_tx {
            let ping = stmts.get("ping").map(str::to_owned);
            if let Ok(ping) = ping {
                if drv.query(&ping, &vec![]).is_err() {
                    eprintln!("Lost the {name} connection; reconnecting on the next call");
                    *conn = None;
                }
            }
        }
        res
    }

    fn rows(&mut self, key: &str, params: Params) -> DbResult<Vec<Row>> {
        self.run(|d, s| d.query(s.get(key)?, &params))
    }

    fn exec(&mut self, key: &str, params: Params) -> DbResult<u64> {
        self.run(|d, s| d.execute(s.get(key)?, &params))
    }

    fn insert(&mut self, key: &str, params: Params) -> DbResult<u32> {
        let id = self.run(|d, s| d.insert(s.get(key)?, &params))?;
        u32::try_from(id).map_err(|_| err(format!("{key} returned the id {id}, which is not a valid id")))
    }

    fn tx(&mut self, key: &str) -> DbResult<()> {
        self.run(|d, s| d.batch(s.get(key)?))
    }
}

fn machines_json(m: &Option<Contents>) -> DbResult<Option<String>> {
    m.as_ref()
        .map(|c| c.clone().into_json().map_err(|e| err(format!("could not encode the plugin's machines: {e}"))))
        .transpose()
}

fn plugin_from(r: &Row) -> DbResult<Plugin> {
    let id = r.u32("id")?;
    let machines = r
        .opt_string("machines")?
        .map(|m| Contents::from_json(&m).map_err(|e| err(format!("plugin {id} has invalid machines: {e}"))))
        .transpose()?;
    Ok(Plugin {
        id,
        user_id: r.u32("user_id")?,
        name: r.string("name")?,
        source: r.opt_string("source")?.unwrap_or_default(),
        lib: r.opt_bytes("lib")?,
        version: r.string("version")?,
        price: r.opt_f32("price")?,
        machines,
        date: r.opt_date("date")?,
        published: r.bool("published")?,
    })
}

/// Now, in UTC, to the second (what every backend's timestamp columns keep).
pub fn now() -> NaiveDateTime {
    let n = chrono::Utc::now().naive_utc();
    n.with_nanosecond(0).unwrap_or(n)
}

fn conflict(msg: impl ToString) -> Status {
    failed!(msg.to_string(), ErrorCode::Conflict)
}

fn config_from(r: &Row) -> DbResult<ConfigRecord> {
    let kind = r.string("kind")?;
    let name = r.string("name")?;
    let body = r.string("body")?;
    let body = serde_json::from_str(&body).map_err(|e| err(format!("config {kind}/{name} is not valid JSON: {e}")))?;
    Ok(ConfigRecord {
        version: r.i64("version")?,
        body,
        created_at: r.opt_datetime("created_at")?,
        updated_at: r.opt_datetime("updated_at")?,
        kind,
        name,
    })
}

fn bot_from(r: &Row, with_name: bool) -> DbResult<StoredBot> {
    Ok(StoredBot {
        id: r.u32("id")?,
        user_id: r.u32("user_id")?,
        plugin_id: r.u32("plugin_id")?,
        plugin_name: if with_name { r.opt_string("plugin_name")? } else { None },
        machine: r.string("machine")?,
        server_id: r.opt_i64("server_id")?,
    })
}

impl Store for SqlStore {
    fn backend(&self) -> &str {
        &self.name
    }

    fn ping(&mut self) -> DbResult<()> {
        if self.rows("ping", db_params!()).is_ok() {
            return Ok(());
        }
        if self.in_tx {
            return Err(err("the database connection failed during a transaction"));
        }
        self.conn = None;
        self.rows("ping", db_params!()).map(|_| ())
    }

    fn init_schema(&mut self) -> DbResult<()> {
        let schema = self.stmts.schema().to_vec();
        if schema.is_empty() {
            return Err(err(format!("the statements for '{}' don't say how to create the tables", self.name)));
        }
        for s in schema {
            self.run(|d, _| d.batch(&s))?;
        }
        Ok(())
    }

    fn migrate(&mut self) -> DbResult<Vec<String>> {
        let create = self.stmts.get("schema_migrations.create")?.to_owned();
        self.run(|d, _| d.batch(&create))?;
        let applied = |me: &mut Self| -> DbResult<Vec<i64>> {
            me.rows("schema_migrations.applied", db_params!())?.iter().map(|r| r.i64("id")).collect()
        };
        let done = applied(self)?;
        let mut names = vec![];
        for m in self.stmts.migrations().to_vec() {
            if done.contains(&m.id) {
                continue;
            }
            let label = format!("{} ({})", m.id, m.name);
            self.begin()?;
            let mut res = Ok(());
            for stmt in &m.up {
                res = self.run(|d, _| d.batch(stmt));
                if res.is_err() {
                    break;
                }
            }
            if res.is_ok() {
                res = self
                    .exec("schema_migrations.record", db_params! { "id" => m.id, "name" => &m.name, "applied_at" => now() })
                    .map(|_| ());
            }
            match res {
                Ok(()) => self.commit()?,
                Err(e) => {
                    let _ = self.rollback();
                    // Another server may have applied it at the same time.
                    if applied(self).map(|a| a.contains(&m.id)).unwrap_or(false) {
                        continue;
                    }
                    return Err(err(format!("database migration {label} failed: {e}")));
                }
            }
            names.push(label);
        }
        Ok(names)
    }

    fn begin(&mut self) -> DbResult<()> {
        if self.in_tx {
            return Err(err("a transaction is already open"));
        }
        if let Err(e) = self.tx("begin") {
            // A connection that died while idle shows up here; one fresh try.
            if self.conn.is_some() {
                return Err(e);
            }
            self.tx("begin")?;
        }
        self.in_tx = true;
        Ok(())
    }

    fn commit(&mut self) -> DbResult<()> {
        self.in_tx = false;
        let r = self.tx("commit");
        if r.is_err() {
            self.conn = None;
        }
        r
    }

    fn rollback(&mut self) -> DbResult<()> {
        self.in_tx = false;
        let r = self.tx("rollback");
        if r.is_err() {
            self.conn = None;
        }
        r
    }

    fn users(&mut self) -> DbResult<Vec<User>> {
        self.rows("users.list", db_params!())?
            .iter()
            .map(|r| {
                Ok(User::stored(
                    r.u32("id")?,
                    r.string("name")?,
                    r.opt_string("lastname")?,
                    r.string("email")?,
                    r.opt_string("phonenumber")?.unwrap_or_default(),
                    r.opt_string("joined")?.unwrap_or_default(),
                    Plan {
                        follow: r.u8("follow")?,
                        simulate: r.u8("simulate")?,
                        develop: r.u8("develop")?,
                        earn: r.u8("earn")?,
                    },
                ))
            })
            .collect()
    }

    fn add_user(&mut self, user: &User) -> DbResult<UserId> {
        let id = self.insert(
            "users.insert",
            db_params! {
                "name" => user.name(),
                "lastname" => user.lastname(),
                "email" => user.email(),
                "phonenumber" => user.phonenumber(),
            },
        )?;
        let plan = user.plan();
        self.exec(
            "users.insert_permissions",
            db_params! {
                "user_id" => id,
                "follow" => plan.follow,
                "simulate" => plan.simulate,
                "develop" => plan.develop,
                "earn" => plan.earn,
            },
        )?;
        Ok(id)
    }

    fn add_plugin(&mut self, p: &Plugin) -> DbResult<PluginId> {
        let machines = machines_json(&p.machines)?;
        self.insert(
            "plugins.insert",
            db_params! {
                "user_id" => p.user_id,
                "name" => &p.name,
                "source" => &p.source,
                "machines" => machines,
                "lib" => p.lib.clone(),
                "version" => &p.version,
                "price" => p.price,
                "published" => p.published,
            },
        )
    }

    fn plugin(&mut self, id: PluginId) -> DbResult<Option<Plugin>> {
        self.rows("plugins.by_id", db_params! { "id" => id })?.first().map(plugin_from).transpose()
    }

    fn plugin_by_name(&mut self, user: UserId, name: &str) -> DbResult<Option<Plugin>> {
        self.rows("plugins.by_name", db_params! { "user_id" => user, "name" => name })?
            .first()
            .map(plugin_from)
            .transpose()
    }

    fn plugins(&mut self) -> DbResult<Vec<Plugin>> {
        self.rows("plugins.all", db_params!())?.iter().map(plugin_from).collect()
    }

    fn save_plugin(&mut self, p: &Plugin) -> DbResult<()> {
        let machines = machines_json(&p.machines)?;
        self.exec(
            "plugins.save",
            db_params! {
                "id" => p.id,
                "user_id" => p.user_id,
                "name" => &p.name,
                "source" => &p.source,
                "machines" => machines,
                "lib" => p.lib.clone(),
                "version" => &p.version,
                "price" => p.price,
                "date" => p.date,
                "published" => p.published,
            },
        )?;
        Ok(())
    }

    fn plugin_name(&mut self, id: PluginId) -> DbResult<Option<PluginName>> {
        self.rows("plugins.name", db_params! { "id" => id })?.first().map(|r| r.string("name")).transpose()
    }

    fn plugin_lib(&mut self, id: PluginId) -> DbResult<Option<(PluginName, Option<Vec<u8>>)>> {
        self.rows("plugins.lib", db_params! { "id" => id })?
            .first()
            .map(|r| Ok((r.string("name")?, r.opt_bytes("lib")?)))
            .transpose()
    }

    fn plugin_listings(&mut self) -> DbResult<Vec<PluginListing>> {
        self.rows("plugins.listings", db_params!())?
            .iter()
            .map(|r| {
                Ok(PluginListing {
                    id: r.u32("id")?,
                    owner_id: r.u32("owner_id")?,
                    owner_name: r.opt_string("owner_name")?.unwrap_or_default(),
                    owner_lastname: r.opt_string("owner_lastname")?,
                    owner_email: r.opt_string("owner_email")?.unwrap_or_default(),
                    name: r.string("name")?,
                    machines: r.opt_string("machines")?,
                    version: r.string("version")?,
                    price: r.opt_f32("price")?,
                    date: r.opt_date("date")?,
                    published: r.bool("published")?,
                })
            })
            .collect()
    }

    fn subscribe(&mut self, s: &Subscription) -> DbResult<()> {
        self.exec(
            "subscriptions.insert",
            db_params! { "user_id" => s.user_id, "plugin_id" => s.plugin_id, "renew" => s.renew, "expire" => s.expire },
        )?;
        Ok(())
    }

    fn unsubscribe(&mut self, user: UserId, plugin: PluginId) -> DbResult<()> {
        self.exec("subscriptions.delete", db_params! { "user_id" => user, "plugin_id" => plugin })?;
        Ok(())
    }

    fn subscribers(&mut self, plugin: PluginId) -> DbResult<Vec<(UserId, NaiveDate)>> {
        self.rows("subscriptions.by_plugin", db_params! { "plugin_id" => plugin })?
            .iter()
            .map(|r| Ok((r.u32("user_id")?, r.date("expire")?)))
            .collect()
    }

    fn add_bot(&mut self, b: &StoredBot) -> DbResult<RunId> {
        self.insert(
            "bots.insert",
            db_params! {
                "user_id" => b.user_id,
                "plugin_id" => b.plugin_id,
                "machine" => &b.machine,
                "server_id" => b.server_id,
            },
        )
    }

    fn update_bot(&mut self, id: RunId, machine: &str) -> DbResult<()> {
        self.exec("bots.update", db_params! { "id" => id, "machine" => machine })?;
        Ok(())
    }

    fn remove_bot(&mut self, id: RunId) -> DbResult<()> {
        self.exec("bots.delete", db_params! { "id" => id })?;
        Ok(())
    }

    fn bot(&mut self, id: RunId) -> DbResult<Option<StoredBot>> {
        self.rows("bots.by_id", db_params! { "id" => id })?.first().map(|r| bot_from(r, false)).transpose()
    }

    fn bot_plugins(&mut self, server: Option<i64>) -> DbResult<Vec<PluginId>> {
        self.rows("bots.plugins_for_server", db_params! { "server_id" => server })?
            .iter()
            .map(|r| r.u32("plugin_id"))
            .collect()
    }

    fn server_bots(&mut self, plugin: PluginId, server: Option<i64>) -> DbResult<Vec<StoredBot>> {
        self.rows("bots.for_plugin_server", db_params! { "plugin_id" => plugin, "server_id" => server })?
            .iter()
            .map(|r| bot_from(r, false))
            .collect()
    }

    fn bots(&mut self) -> DbResult<Vec<StoredBot>> {
        self.rows("bots.all", db_params!())?.iter().map(|r| bot_from(r, true)).collect()
    }

    fn config_get(&mut self, kind: &str, name: &str) -> DbResult<Option<ConfigRecord>> {
        self.rows("configs.get", db_params! { "owner" => self.owner, "kind" => kind, "name" => name })?.first().map(config_from).transpose()
    }

    fn config_list(&mut self, kind: Option<&str>) -> DbResult<Vec<ConfigRecord>> {
        let rows = match kind {
            Some(k) => self.rows("configs.by_kind", db_params! { "owner" => self.owner, "kind" => k })?,
            None => self.rows("configs.list", db_params! { "owner" => self.owner })?,
        };
        rows.iter().map(config_from).collect()
    }

    fn config_put(&mut self, kind: &str, name: &str, body: &serde_json::Value, expected: Option<i64>) -> DbResult<ConfigRecord> {
        let text = serde_json::to_string(body).map_err(|e| err(format!("could not encode config {kind}/{name}: {e}")))?;
        match (self.config_get(kind, name)?, expected) {
            (None, Some(v)) if v != 0 => {
                return Err(conflict(format!("config {kind}/{name} does not exist (expected version {v})")))
            }
            (None, _) => {
                let res = self.exec("configs.insert", db_params! { "owner" => self.owner, "kind" => kind, "name" => name, "body" => &text, "now" => now() });
                if let Err(e) = res {
                    if !self.in_tx && self.config_get(kind, name)?.is_some() {
                        return Err(conflict(format!("config {kind}/{name} was created by someone else meanwhile")));
                    }
                    return Err(e);
                }
            }
            (Some(cur), Some(v)) if cur.version != v => {
                return Err(conflict(format!(
                    "config {kind}/{name} is at version {}, not {v}: it changed since it was read",
                    cur.version
                )))
            }
            (Some(cur), _) => {
                let n = self.exec(
                    "configs.update",
                    db_params! { "owner" => self.owner, "kind" => kind, "name" => name, "body" => &text, "now" => now(), "version" => cur.version },
                )?;
                if n == 0 {
                    return Err(conflict(format!("config {kind}/{name} changed while it was being saved")));
                }
            }
        }
        self.config_get(kind, name)?.ok_or_else(|| err(format!("config {kind}/{name} was not saved")))
    }

    fn config_delete(&mut self, kind: &str, name: &str) -> DbResult<bool> {
        Ok(self.exec("configs.delete", db_params! { "owner" => self.owner, "kind" => kind, "name" => name })? > 0)
    }

    fn set_owner(&mut self, owner: UserId) -> DbResult<()> {
        self.owner = owner;
        Ok(())
    }

    fn config_set_shared(&mut self, kind: &str, name: &str, shared: bool) -> DbResult<bool> {
        if self.owner != 0 {
            return Err(err("only the admin's records can be shared"));
        }
        // Looked up first: MySQL counts no row for a flag that already has that value.
        if self.config_get(kind, name)?.is_none() {
            return Ok(false);
        }
        self.exec("configs.set_shared", db_params! { "owner" => self.owner, "kind" => kind, "name" => name, "shared" => u32::from(shared) })?;
        Ok(true)
    }

    fn config_shared(&mut self, kind: &str) -> DbResult<Vec<String>> {
        self.rows("configs.shared", db_params! { "kind" => kind })?.iter().map(|r| r.string("name")).collect()
    }

    fn secret_put(&mut self, s: &SealedSecret) -> DbResult<i64> {
        let stored = self.stored_secret(&s.name)?;
        let params = || {
            db_params! {
                "name" => &stored,
                "key_id" => &s.key_id,
                "nonce" => s.nonce.clone(),
                "ciphertext" => s.ciphertext.clone(),
                "now" => now(),
            }
        };
        if self.exec("secrets.update", params())? == 0 {
            self.exec("secrets.insert", params())?;
        }
        self.rows("secrets.version", db_params! { "name" => &stored })?
            .first()
            .map(|r| r.i64("version"))
            .transpose()?
            .ok_or_else(|| err(format!("secret {} was not saved", s.name)))
    }

    fn secret_get(&mut self, name: &str) -> DbResult<Option<SealedSecret>> {
        let stored = self.stored_secret(name)?;
        self.rows("secrets.get", db_params! { "name" => &stored })?
            .first()
            .map(|r| {
                Ok(SealedSecret {
                    name: name.to_owned(),
                    key_id: r.string("key_id")?,
                    nonce: r.opt_bytes("nonce")?.unwrap_or_default(),
                    ciphertext: r.opt_bytes("ciphertext")?.unwrap_or_default(),
                    version: r.i64("version")?,
                    created_at: r.opt_datetime("created_at")?,
                    updated_at: r.opt_datetime("updated_at")?,
                })
            })
            .transpose()
    }

    fn secret_list(&mut self) -> DbResult<Vec<SecretInfo>> {
        let prefix = self.stored_secret("")?;
        let mut mine = vec![];
        for r in self.rows("secrets.list", db_params!())? {
            let stored = r.string("name")?;
            let name = match self.owner {
                0 => Some(stored.as_str()).filter(|n| !n.starts_with('@')),
                _ => stored.strip_prefix(&prefix),
            };
            if let Some(name) = name {
                mine.push((name.to_owned(), r));
            }
        }
        mine.iter()
            .map(|(name, r)| {
                Ok(SecretInfo {
                    name: name.clone(),
                    key_id: r.string("key_id")?,
                    version: r.i64("version")?,
                    created_at: r.opt_datetime("created_at")?,
                    updated_at: r.opt_datetime("updated_at")?,
                })
            })
            .collect()
    }

    fn secret_delete(&mut self, name: &str) -> DbResult<bool> {
        let stored = self.stored_secret(name)?;
        Ok(self.exec("secrets.delete", db_params! { "name" => &stored })? > 0)
    }

    fn ai_answer_add(&mut self, a: &StoredAnswer) -> DbResult<i64> {
        let params = db_params! {
            "source" => &a.source,
            "conn" => &a.conn,
            "question_key" => &a.question_key,
            "answer" => &a.answer,
            "error" => &a.error,
            "now" => now(),
        };
        self.run(|d, s| d.insert(s.get("ai_answers.insert")?, &params))
    }

    fn ai_answer_find(&mut self, conn: &str, question_key: &str) -> DbResult<Option<String>> {
        match self.rows("ai_answers.find", db_params! { "conn" => conn, "question_key" => question_key })?.first() {
            Some(r) => r.opt_string("answer"),
            None => Ok(None),
        }
    }

    fn ai_answers_for(&mut self, source: &str) -> DbResult<Vec<StoredAnswer>> {
        self.rows("ai_answers.by_source", db_params! { "source" => source })?
            .iter()
            .map(|r| {
                Ok(StoredAnswer {
                    id: r.i64("id")?,
                    source: r.string("source")?,
                    conn: r.string("conn")?,
                    question_key: r.string("question_key")?,
                    answer: r.opt_string("answer")?,
                    error: r.opt_string("error")?,
                    created_at: r.opt_datetime("created_at")?,
                })
            })
            .collect()
    }
}

/// Rewrite `:name` parameters as `$1`, `$2`, ... (a repeated name keeps its number) and return
/// the names in order. `::` casts and text in quotes are left alone.
pub fn named_to_numbered(sql: &str) -> (String, Vec<String>) {
    let mut out = String::with_capacity(sql.len());
    let mut names: Vec<String> = vec![];
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0;
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            out.push(c);
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                out.push(c);
                i += 1;
            }
            ':' if i + 1 < chars.len() && chars[i + 1] == ':' => {
                out.push_str("::");
                i += 2;
            }
            ':' if i + 1 < chars.len() && (chars[i + 1].is_ascii_alphabetic() || chars[i + 1] == '_') => {
                let start = i + 1;
                let mut end = start;
                while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
                    end += 1;
                }
                let name: String = chars[start..end].iter().collect();
                let n = match names.iter().position(|x| *x == name) {
                    Some(p) => p + 1,
                    None => {
                        names.push(name);
                        names.len()
                    }
                };
                out.push_str(&format!("${n}"));
                i = end;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    (out, names)
}

/// The value of a named parameter (NULL when the statement uses a name it wasn't given).
pub fn param<'a>(params: &'a Params, name: &str) -> &'a Value {
    params.iter().find(|(k, _)| *k == name).map(|(_, v)| v).unwrap_or(&Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbering() {
        let (sql, names) =
            named_to_numbered("SELECT x::text FROM t WHERE a = :a AND b = ':not' AND c IS NOT DISTINCT FROM :b OR d = :a");
        assert_eq!(sql, "SELECT x::text FROM t WHERE a = $1 AND b = ':not' AND c IS NOT DISTINCT FROM $2 OR d = $1");
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn builtin_files_are_complete() {
        for driver in ["mysql", "postgres", "sqlite"] {
            let cfg = DbConfig { backend: driver.into(), ..Default::default() };
            let s = Statements::for_config(&cfg).unwrap();
            assert!(!s.schema().is_empty(), "{driver} has no schema");
            for (k, v) in &s.stmts {
                assert!(!v.contains('{'), "{driver} {k} has an unfilled placeholder: {v}");
            }
        }
    }

    #[test]
    fn table_names_and_overrides() {
        let dir = std::env::temp_dir().join(format!("ez-stmts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("o.toml");
        std::fs::write(&f, "[bots]\ndelete = \"DELETE FROM {bots} WHERE id = :id AND 1 = 1\"\n").unwrap();
        let mut cfg = DbConfig { backend: "sqlite".into(), statements: Some(f.display().to_string()), ..Default::default() };
        cfg.tables.insert("bots".into(), "ez_bots".into());
        let s = Statements::for_config(&cfg).unwrap();
        assert_eq!(s.get("bots.delete").unwrap(), "DELETE FROM ez_bots WHERE id = :id AND 1 = 1");
        assert!(s.get("bots.all").unwrap().contains("ez_bots"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unknown_backend_needs_all_statements() {
        let cfg = DbConfig { backend: "duckdb".into(), ..Default::default() };
        let e = Statements::for_config(&cfg).unwrap_err().to_string();
        assert!(e.contains("missing") && e.contains("plugins.by_id"), "{e}");
    }
}
