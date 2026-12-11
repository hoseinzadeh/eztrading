//! Storage for users, plugins, subscriptions, bots and every adapter's configuration, on any
//! database.
//!
//! - [`Store`] is everything EZTrading keeps; the servers use nothing else.
//! - [`DbConfig`] says which database and how to reach it (a URL, `system.toml`, or settings).
//!   It is the only configuration kept outside the database.
//! - [`open`] turns a config into a `Store`, through the backends in the registry: MySQL/MariaDB,
//!   PostgreSQL and SQLite ship, and [`register_backend`] adds others.
//! - [`configs::Configs`] keeps data providers, brokers, AI providers, servers and the rest as
//!   records in the database, imported from or exported to JSON.
//! - [`vault::Vault`] keeps secrets in the database encrypted with a master key held outside it.
//! - [`sql::SqlStore`] runs any SQL database from a statement file (`servers/com/sql/*.toml`), so
//!   no SQL is hard-coded in the servers.

pub mod config;
pub mod configs;
pub mod data_config;
pub mod drivers;
mod plugin;
pub mod registry;
pub mod settings_store;
pub mod sql;
pub mod store;
pub mod testing;
mod user;
pub mod value;
pub mod vault;

pub use config::{DbArgs, DbConfig};
pub use configs::{Configs, ImportMode, ImportReport};
pub use plugin::*;
pub use registry::{backends, open, register_backend, settings_schema, test_connection, Backend, BackendInfo};
pub use store::{
    transaction, transaction_if, txn, ConfigRecord, DbResult, PluginListing, SealedSecret, SecretInfo, Store, StoredAnswer, StoredBot,
    Subscription, TxnError,
};
pub use user::*;
pub use value::{Params, Row, Value};
pub use settings_store::DbSettingsStore;
pub use data_config::DataConfig;
pub use vault::{MasterKey, Vault};
