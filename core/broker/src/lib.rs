//! A tiny brokerage abstraction.
//!
//! * [`Broker`] is the one trait the rest of the platform talks to.
//! * [`PaperBroker`] is a deterministic simulated account used for backtests and paper trading.
//! * [`RestBroker`] drives any HTTP brokerage from a [`Mapping`], a JSON description of its API (see `docs/brokers.md`).
//! * [`Guarded`] wraps any broker with hard limits and a kill switch.
//! * [`Recording`] / [`Replay`] make a broker-backed run recoverable after a restart.
//! * [`ConnectionSpec`] is one account: a mapping, paper or live, where each credential comes from, and limits.

mod connection;
pub mod mapping;
pub mod fake;
pub mod fake_mcp;
pub mod mcp;
mod fills;
mod guard;
pub mod options;
mod paper;
mod record;
mod rest;
mod types;

pub use ezt_data::Filled;
pub use connection::{env_only, read_secret_file, ConnectionSpec, CredentialRef, TokenSource};
pub use mapping::Mapping;
pub use fills::{Fill, FillTracker};
pub use guard::{Guarded, KillSwitch, Limits};
pub use paper::PaperBroker;
pub use record::{Call, Recording, Replay, ReplayGate, Sink};
pub use options::{Greeks, Leg, MultiLegRequest, NetPrice, OptionQuote};
pub use rest::RestBroker;
pub use types::*;

use std::collections::BTreeMap;

/// Everything the platform needs from a brokerage. Implementations are blocking:
/// each deployment runs on its own thread.
pub trait Broker: Send {
    fn name(&self) -> &str;
    fn environment(&self) -> Environment;

    /// For a connection to an MCP server: compares its tools with what the mapping calls,
    /// and says what it found. `None` for everything else, where there is nothing to compare.
    fn check_tools(&mut self) -> Result<Option<String>> {
        Ok(None)
    }

    fn account(&mut self) -> Result<Account>;
    fn positions(&mut self) -> Result<Vec<Position>>;
    fn quote(&mut self, symbol: &str) -> Result<Quote>;
    fn place_order(&mut self, req: &OrderRequest) -> Result<Order>;
    fn cancel_order(&mut self, id: &str) -> Result<Order>;
    fn order(&mut self, id: &str) -> Result<Order>;
    fn open_orders(&mut self) -> Result<Vec<Order>>;

    /// For a program that alone places this account's orders and serves many bots
    /// at once: from now on positions, the order list and quotes are read once and
    /// shared, and the brokerage's request limits are kept to. Returns how long a
    /// shared read is used before it is read again.
    fn share_reads(&mut self) -> std::time::Duration {
        std::time::Duration::from_millis(200)
    }
    /// Drops shared reads, so the next one asks the brokerage.
    fn forget_reads(&mut self) {}
    /// Every order the brokerage lists, finished ones too.
    fn listed_orders(&mut self) -> Result<Vec<Order>> {
        Err(BrokerError::unsupported(format!("{} does not list its orders", self.name())))
    }
    /// `place_order` for a client id that has certainly never been sent, which
    /// spares the requests that guard against sending one twice.
    fn place_new_order(&mut self, req: &OrderRequest) -> Result<Order> {
        self.place_order(req)
    }

    /// Sells shares that are not held (opens or adds to a short position). Buying
    /// them back is an ordinary buy. Only the simulated account supports it; a
    /// brokerage refuses, so an ordinary sell can never open a short by accident.
    fn place_short(&mut self, req: &OrderRequest) -> Result<Order> {
        Err(BrokerError::unsupported(format!("short selling is only available in the simulated account, not {} (client id {})", self.name(), req.client_id)))
    }

    /// A multi-leg option order (a spread), filled all together or not at all.
    /// Brokers without option support refuse it.
    fn place_multileg(&mut self, req: &MultiLegRequest) -> Result<Order> {
        Err(BrokerError::unsupported(format!("{} does not support multi-leg option orders (client id {})", self.name(), req.client_id)))
    }

    /// The order placed earlier under this client id, if the brokerage has one.
    /// `Ok(None)` only when the brokerage can say for sure it has none; an error
    /// whenever it cannot tell. Restart recovery uses it to find an order instead
    /// of sending it again.
    fn find_by_client_id(&mut self, client_id: &str) -> Result<Option<Order>> {
        Err(BrokerError::unsupported(format!("{} cannot look up orders by client id ({client_id})", self.name())))
    }

    /// The market's calendar around `now` (Unix seconds): which days it trades and from when to
    /// when. `days_back` replaces how far back the mapping asks for.
    fn trading_hours(&mut self, now: i64, days_back: Option<u32>) -> Result<Filled> {
        let _ = (now, days_back);
        Err(BrokerError::unsupported(format!("{} does not say when its market is open", self.name())))
    }

    /// The option expiries listed for an underlying, as `YYYY-MM-DD`.
    /// Brokers without option support refuse it.
    fn option_expirations(&mut self, underlying: &str) -> Result<Vec<String>> {
        Err(BrokerError::unsupported(format!("{} does not list options (asked for `{underlying}`)", self.name())))
    }

    /// The strikes listed for an underlying's options expiring on `expiry` (`YYYY-MM-DD`).
    fn option_strikes(&mut self, underlying: &str, expiry: &str) -> Result<Vec<f64>> {
        Err(BrokerError::unsupported(format!("{} does not list options (asked for `{underlying}` {expiry})", self.name())))
    }

    /// Every listed contract (calls and puts) of an underlying expiring on `expiry`
    /// (`YYYY-MM-DD`), with prices and, when the brokerage gives them, volume, open
    /// interest, implied volatility and greeks. By default it is built from
    /// [`Broker::option_strikes`] and one quote per contract.
    fn option_chain(&mut self, underlying: &str, expiry: &str) -> Result<Vec<OptionQuote>> {
        options::chain_from_quotes(self, underlying, expiry)
    }

    /// The time of the bar about to be processed, in days since 1970-01-01 (UTC).
    /// Simulated brokers use it to price and expire options; real brokerages ignore it.
    fn on_clock(&mut self, _now: f64) {}

    /// A new bar closed. Simulated brokers use it to work resting orders;
    /// real brokerages ignore it.
    fn on_bar(&mut self, _candles: &BTreeMap<String, Candle>) {}

    /// Human-readable notes about things the wrapper did (reduced, blocked...).
    fn drain_notes(&mut self) -> Vec<String> {
        Vec::new()
    }
}

impl Broker for Box<dyn Broker> {
    fn name(&self) -> &str {
        (**self).name()
    }
    fn environment(&self) -> Environment {
        (**self).environment()
    }
    fn check_tools(&mut self) -> Result<Option<String>> {
        (**self).check_tools()
    }
    fn account(&mut self) -> Result<Account> {
        (**self).account()
    }
    fn positions(&mut self) -> Result<Vec<Position>> {
        (**self).positions()
    }
    fn quote(&mut self, symbol: &str) -> Result<Quote> {
        (**self).quote(symbol)
    }
    fn place_order(&mut self, req: &OrderRequest) -> Result<Order> {
        (**self).place_order(req)
    }
    fn cancel_order(&mut self, id: &str) -> Result<Order> {
        (**self).cancel_order(id)
    }
    fn order(&mut self, id: &str) -> Result<Order> {
        (**self).order(id)
    }
    fn open_orders(&mut self) -> Result<Vec<Order>> {
        (**self).open_orders()
    }
    fn share_reads(&mut self) -> std::time::Duration {
        (**self).share_reads()
    }
    fn forget_reads(&mut self) {
        (**self).forget_reads()
    }
    fn listed_orders(&mut self) -> Result<Vec<Order>> {
        (**self).listed_orders()
    }
    fn place_new_order(&mut self, req: &OrderRequest) -> Result<Order> {
        (**self).place_new_order(req)
    }
    fn place_short(&mut self, req: &OrderRequest) -> Result<Order> {
        (**self).place_short(req)
    }
    fn place_multileg(&mut self, req: &MultiLegRequest) -> Result<Order> {
        (**self).place_multileg(req)
    }
    fn find_by_client_id(&mut self, client_id: &str) -> Result<Option<Order>> {
        (**self).find_by_client_id(client_id)
    }
    fn trading_hours(&mut self, now: i64, days_back: Option<u32>) -> Result<Filled> {
        (**self).trading_hours(now, days_back)
    }
    fn option_expirations(&mut self, underlying: &str) -> Result<Vec<String>> {
        (**self).option_expirations(underlying)
    }
    fn option_strikes(&mut self, underlying: &str, expiry: &str) -> Result<Vec<f64>> {
        (**self).option_strikes(underlying, expiry)
    }
    fn option_chain(&mut self, underlying: &str, expiry: &str) -> Result<Vec<OptionQuote>> {
        (**self).option_chain(underlying, expiry)
    }
    fn on_clock(&mut self, now: f64) {
        (**self).on_clock(now)
    }
    fn on_bar(&mut self, candles: &BTreeMap<String, Candle>) {
        (**self).on_bar(candles)
    }
    fn drain_notes(&mut self) -> Vec<String> {
        (**self).drain_notes()
    }
}
