//! The storage interface every database backend implements.

use chrono::{NaiveDate, NaiveDateTime};
use serde::{Deserialize, Serialize};

use super::{Plugin, User};
use crate::{
    net::{PluginId, PluginName, RunId, UserId},
    status::Status,
};

pub type DbResult<T> = Result<T, Status>;

/// A plugin with its owner, as listed to users (no source or library).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginListing {
    pub id: PluginId,
    pub owner_id: UserId,
    pub owner_name: String,
    pub owner_lastname: Option<String>,
    pub owner_email: String,
    pub name: PluginName,
    /// The plugin's machines as stored (JSON of [`crate::data::Contents`]).
    pub machines: Option<String>,
    pub version: String,
    pub price: Option<f32>,
    pub date: Option<NaiveDate>,
    pub published: bool,
}

/// A user's subscription to a plugin.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Subscription {
    pub user_id: UserId,
    pub plugin_id: PluginId,
    pub renew: bool,
    pub expire: NaiveDate,
}

/// A launched machine (bot) as stored, so a job server can start it again after a restart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredBot {
    pub id: RunId,
    pub user_id: UserId,
    pub plugin_id: PluginId,
    /// Filled by [`Store::bots`] only.
    pub plugin_name: Option<PluginName>,
    /// The machine as JSON.
    pub machine: String,
    /// The job server it runs on (`None` for a job server started without srvman).
    pub server_id: Option<i64>,
}

/// One AI call a strategy made, as saved for replay: the answer (or why the call failed) to one
/// question for one connection. `source` says who asked (`bot 12`, `backtest`, ...); a replay looks
/// answers up by connection and question, whoever asked first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredAnswer {
    /// Filled in by the store.
    #[serde(default)]
    pub id: i64,
    pub source: String,
    /// The connection asked (`""`: the default one).
    pub conn: String,
    /// A stable hash of the question (the inference crate's `question_key`).
    pub question_key: String,
    pub answer: Option<String>,
    pub error: Option<String>,
    /// Filled in by the store.
    #[serde(default)]
    pub created_at: Option<NaiveDateTime>,
}

/// A stored configuration record: one data provider, brokerage account, AI provider, server and
/// so on. `kind` says what it configures (`data_provider`, `broker`, ...), `name` tells records of
/// a kind apart, and `body` is the configuration itself as JSON. `version` starts at 1 and goes up
/// by one with every change, so a writer can refuse to overwrite a change it hasn't seen.
///
/// A body never holds a secret value: it refers to one by name as `{"$secret": "name"}` (see
/// [`super::configs`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfigRecord {
    pub kind: String,
    pub name: String,
    pub version: i64,
    pub body: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<NaiveDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<NaiveDateTime>,
}

/// A secret as stored: encrypted, with the id of the key that encrypted it (see [`super::vault`]).
#[derive(Clone, Debug, PartialEq)]
pub struct SealedSecret {
    pub name: String,
    /// Which master key sealed it (a short hash of the key, never the key).
    pub key_id: String,
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
    pub version: i64,
    pub created_at: Option<NaiveDateTime>,
    pub updated_at: Option<NaiveDateTime>,
}

/// What can be listed about a secret without decrypting it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SecretInfo {
    pub name: String,
    pub key_id: String,
    pub version: i64,
    pub created_at: Option<NaiveDateTime>,
    pub updated_at: Option<NaiveDateTime>,
}

/// Everything EZTrading keeps in a database.
///
/// The servers only talk to the database through this trait, so any database can back the
/// platform: the SQL databases that ship ([`super::sql::SqlStore`] drives MySQL/MariaDB, PostgreSQL
/// and SQLite from statement files), another SQL database with a driver and a statement file, or
/// something that isn't SQL at all with its own implementation, registered with
/// [`super::register_backend`].
///
/// `begin`/`commit`/`rollback` group calls into one transaction; outside a transaction each call
/// stands alone. Use [`transaction`] rather than calling them by hand.
pub trait Store: Send {
    /// The backend's name, e.g. `mysql`.
    fn backend(&self) -> &str;
    /// Check the connection, reconnecting if it was lost.
    fn ping(&mut self) -> DbResult<()>;
    /// Create the tables if they don't exist.
    fn init_schema(&mut self) -> DbResult<()>;
    /// Apply the schema changes this database doesn't have yet and return their names.
    fn migrate(&mut self) -> DbResult<Vec<String>>;

    fn begin(&mut self) -> DbResult<()>;
    fn commit(&mut self) -> DbResult<()>;
    fn rollback(&mut self) -> DbResult<()>;

    // Users
    fn users(&mut self) -> DbResult<Vec<User>>;
    /// Store a new user with their plan and return the new id.
    fn add_user(&mut self, user: &User) -> DbResult<UserId>;

    // Plugins
    /// Store a new plugin (its `id` and `date` are ignored) and return the new id.
    fn add_plugin(&mut self, plugin: &Plugin) -> DbResult<PluginId>;
    fn plugin(&mut self, id: PluginId) -> DbResult<Option<Plugin>>;
    fn plugin_by_name(&mut self, user: UserId, name: &str) -> DbResult<Option<Plugin>>;
    fn plugins(&mut self) -> DbResult<Vec<Plugin>>;
    /// Update a stored plugin (a `None` date keeps the stored one).
    fn save_plugin(&mut self, plugin: &Plugin) -> DbResult<()>;
    fn plugin_name(&mut self, id: PluginId) -> DbResult<Option<PluginName>>;
    /// The plugin's name and compiled library.
    fn plugin_lib(&mut self, id: PluginId) -> DbResult<Option<(PluginName, Option<Vec<u8>>)>>;
    fn plugin_listings(&mut self) -> DbResult<Vec<PluginListing>>;

    // Subscriptions
    fn subscribe(&mut self, subscription: &Subscription) -> DbResult<()>;
    fn unsubscribe(&mut self, user: UserId, plugin: PluginId) -> DbResult<()>;
    fn subscribers(&mut self, plugin: PluginId) -> DbResult<Vec<(UserId, NaiveDate)>>;

    // Bots
    /// Store a launched bot (its `id` and `plugin_name` are ignored) and return the new id.
    fn add_bot(&mut self, bot: &StoredBot) -> DbResult<RunId>;
    fn remove_bot(&mut self, id: RunId) -> DbResult<()>;
    /// Change the machine (and so the parameters) a stored bot is started with.
    fn update_bot(&mut self, id: RunId, machine: &str) -> DbResult<()>;
    fn bot(&mut self, id: RunId) -> DbResult<Option<StoredBot>>;
    /// The plugins that have bots stored for this job server.
    fn bot_plugins(&mut self, server: Option<i64>) -> DbResult<Vec<PluginId>>;
    /// The bots of a plugin stored for this job server.
    fn server_bots(&mut self, plugin: PluginId, server: Option<i64>) -> DbResult<Vec<StoredBot>>;
    /// Every stored bot with its plugin's name, by id.
    fn bots(&mut self) -> DbResult<Vec<StoredBot>>;

    // Configuration records. Use [`super::configs::Configs`], which checks names and bodies.
    fn config_get(&mut self, kind: &str, name: &str) -> DbResult<Option<ConfigRecord>>;
    /// The records of one kind, or of every kind, ordered by kind and name.
    fn config_list(&mut self, kind: Option<&str>) -> DbResult<Vec<ConfigRecord>>;
    /// Create or replace a record and return it as stored. With `expected_version`, the write only
    /// happens if the stored version is that one (0: only if there is no record yet); otherwise it
    /// fails with [`crate::status::ErrorCode::Conflict`].
    fn config_put(&mut self, kind: &str, name: &str, body: &serde_json::Value, expected_version: Option<i64>) -> DbResult<ConfigRecord>;
    /// Remove a record; `false` if there was none.
    fn config_delete(&mut self, kind: &str, name: &str) -> DbResult<bool>;

    // Ownership. Owner 0 is the admin, whose records the servers use; any other owner is a user
    // id. A backend that keeps no owners serves the admin only.
    /// From now on, read and write this owner's records and secrets only.
    fn set_owner(&mut self, owner: UserId) -> DbResult<()> {
        match owner {
            0 => Ok(()),
            _ => Err(no_owners()),
        }
    }
    /// Let every user use this record, or stop; `false` if there is no such record. Only the
    /// admin's records are offered to others.
    fn config_set_shared(&mut self, _kind: &str, _name: &str, _shared: bool) -> DbResult<bool> {
        Err(no_owners())
    }
    /// The names of the admin's shared records of a kind, whoever is asking.
    fn config_shared(&mut self, _kind: &str) -> DbResult<Vec<String>> {
        Ok(vec![])
    }

    // Secrets, stored encrypted. Use [`super::vault::Vault`], which seals and opens them.
    /// Create or replace a sealed secret and return its new version.
    fn secret_put(&mut self, secret: &SealedSecret) -> DbResult<i64>;
    fn secret_get(&mut self, name: &str) -> DbResult<Option<SealedSecret>>;
    fn secret_list(&mut self) -> DbResult<Vec<SecretInfo>>;
    fn secret_delete(&mut self, name: &str) -> DbResult<bool>;

    // AI answers saved for replay.
    /// Save one answer (or failure) and return its id.
    fn ai_answer_add(&mut self, a: &StoredAnswer) -> DbResult<i64>;
    /// The latest saved answer to this question for this connection, if any call got one.
    fn ai_answer_find(&mut self, conn: &str, question_key: &str) -> DbResult<Option<String>>;
    /// Every call one source saved, oldest first.
    fn ai_answers_for(&mut self, source: &str) -> DbResult<Vec<StoredAnswer>>;
}

impl std::fmt::Debug for dyn Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Store({})", self.backend())
    }
}

/// Run `f` in one transaction: commit if it returns `Ok`, roll back if it returns `Err`.
pub fn transaction<T, E, F>(store: &mut dyn Store, f: F) -> Result<T, E>
where
    E: From<Status>,
    F: FnOnce(&mut dyn Store) -> Result<T, E>,
{
    transaction_if(store, f, |_| true)
}

/// Like [`transaction`], but an `Ok` result is only committed when `keep` says so.
pub fn transaction_if<T, E, F, K>(store: &mut dyn Store, f: F, keep: K) -> Result<T, E>
where
    E: From<Status>,
    F: FnOnce(&mut dyn Store) -> Result<T, E>,
    K: FnOnce(&T) -> bool,
{
    store.begin()?;
    match f(store) {
        Ok(v) => {
            if keep(&v) {
                store.commit()?;
            } else {
                store.rollback()?;
            }
            Ok(v)
        }
        Err(e) => {
            if let Err(re) = store.rollback() {
                eprintln!("Rollback failed: {re}");
            }
            Err(e)
        }
    }
}

/// A reply that says whether the work it reports should be committed.
pub trait TxnError {
    fn is_successful(&self) -> bool;
    fn is_failed(&self) -> bool {
        !self.is_successful()
    }
}

/// Run `f` in one transaction and commit only a successful reply.
pub fn txn<Rep, E, F>(store: &mut dyn Store, f: F) -> Result<Rep, E>
where
    Rep: TxnError,
    E: From<Status>,
    F: FnOnce(&mut dyn Store) -> Result<Rep, E>,
{
    transaction_if(store, f, |r| r.is_successful())
}

fn no_owners() -> Status {
    crate::failed!("this database backend keeps no records per user".to_owned(), crate::status::ErrorCode::Database)
}
