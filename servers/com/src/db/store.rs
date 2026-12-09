//! The storage interface every database backend implements.

use chrono::NaiveDate;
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
    fn bot(&mut self, id: RunId) -> DbResult<Option<StoredBot>>;
    /// The plugins that have bots stored for this job server.
    fn bot_plugins(&mut self, server: Option<i64>) -> DbResult<Vec<PluginId>>;
    /// The bots of a plugin stored for this job server.
    fn server_bots(&mut self, plugin: PluginId, server: Option<i64>) -> DbResult<Vec<StoredBot>>;
    /// Every stored bot with its plugin's name, by id.
    fn bots(&mut self) -> DbResult<Vec<StoredBot>>;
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
