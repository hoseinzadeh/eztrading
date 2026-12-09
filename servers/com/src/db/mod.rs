//! Storage for users, plugins, subscriptions and bots, on any database.
//!
//! - [`Store`] is everything EZTrading keeps; the servers use nothing else.
//! - [`DbConfig`] says which database and how to reach it (a URL, `system.toml`, or settings).
//! - [`open`] turns a config into a `Store`, through the backends in the registry: MySQL/MariaDB,
//!   PostgreSQL and SQLite ship, and [`register_backend`] adds others.
//! - [`sql::SqlStore`] runs any SQL database from a statement file (`servers/com/sql/*.toml`), so
//!   no SQL is hard-coded in the servers.

pub mod config;
pub mod drivers;
mod plugin;
pub mod registry;
pub mod sql;
pub mod store;
pub mod testing;
mod user;
pub mod value;

pub use config::{DbArgs, DbConfig};
pub use plugin::*;
pub use registry::{backends, open, register_backend, settings_schema, test_connection, Backend, BackendInfo};
pub use store::{transaction, transaction_if, txn, DbResult, PluginListing, Store, StoredBot, Subscription, TxnError};
pub use user::*;
pub use value::{Params, Row, Value};
