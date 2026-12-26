//! Market data from any provider, described by a JSON mapping instead of code.
//!
//! A mapping (see [`spec::Spec`] and `docs/data-providers.md`) says where an API's
//! history, quote, market-hours and streaming endpoints are, how to read their replies,
//! which bar sizes it serves and which API keys it needs. Nothing is built in: the user
//! imports mappings or writes them in the dashboard, and [`config::ConfigSource`] keeps them
//! (the platform database). [`registry::Registry`] manages them;
//! [`source::Source`] talks to one provider.

pub mod barsize;
pub mod cache;
pub mod calendar;
pub mod config;
pub mod financials;
pub mod hours;
pub mod json;
pub mod keys;
pub mod registry;
pub mod remote;
pub mod resample;
pub mod source;
pub mod spec;
pub mod stream;
pub mod time;

pub use barsize::BarSize;
pub use cache::{Loaded, HISTORY_CACHE, RECENT_REUSE_SECS};
pub use calendar::Calendar;
pub use config::{Config, ConfigSource, MemoryConfig};
pub use hours::{Filled, TradingHours};
pub use keys::{KeySource, Keys, SecretStore};
pub use registry::{check_keys, check_mapping, ProviderInfo, Registry, TestResult};
pub use source::{Bar, Error, ErrorKind, History, MarketInfo, NewsItem, Quote, Source};
pub use spec::Spec;
pub use stream::Tick;
