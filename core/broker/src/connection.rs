//! A connection file (`brokers/<name>.json`) is either a declarative REST
//! description ([`Spec`]) or names a native adapter (`"adapter": "tradier"`).

use crate::*;
use serde_json::Value;

#[derive(Debug, Clone)]
pub enum ConnectionSpec {
    Rest(Spec),
    Tradier(TradierSpec),
}

impl ConnectionSpec {
    /// Parse and check a connection file (without reading any environment variables).
    pub fn parse(v: &Value) -> std::result::Result<ConnectionSpec, String> {
        match v.get("adapter").and_then(Value::as_str) {
            None => Spec::parse(v).map(ConnectionSpec::Rest),
            Some("tradier") => TradierSpec::parse(v).map(ConnectionSpec::Tradier),
            Some(other) => Err(format!("unknown adapter `{other}` (known: tradier)")),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            ConnectionSpec::Rest(s) => &s.name,
            ConnectionSpec::Tradier(s) => &s.name,
        }
    }

    pub fn description(&self) -> &str {
        match self {
            ConnectionSpec::Rest(s) => &s.description,
            ConnectionSpec::Tradier(s) => &s.description,
        }
    }

    pub fn environment(&self) -> Environment {
        match self {
            ConnectionSpec::Rest(s) => s.environment,
            ConnectionSpec::Tradier(s) => s.environment,
        }
    }

    pub fn base_url(&self) -> String {
        match self {
            ConnectionSpec::Rest(s) => s.base_url.clone(),
            ConnectionSpec::Tradier(s) => s.base_url(),
        }
    }

    pub fn limits(&self) -> &Limits {
        match self {
            ConnectionSpec::Rest(s) => &s.limits,
            ConnectionSpec::Tradier(s) => &s.limits,
        }
    }

    /// Environment variables the connection needs.
    pub fn env_names(&self) -> Vec<String> {
        match self {
            ConnectionSpec::Rest(s) => s.env_names(),
            ConnectionSpec::Tradier(s) => s.env_names(),
        }
    }

    /// Whether the connection can place multi-leg option orders.
    pub fn supports_options(&self) -> bool {
        matches!(self, ConnectionSpec::Tradier(_))
    }

    /// Open the connection described by `raw`; `env` supplies `${NAME}` placeholders.
    pub fn connect(raw: &Value, env: &dyn Fn(&str) -> Option<String>) -> Result<Box<dyn Broker>> {
        match Self::parse(raw).map_err(|e| BrokerError::rejected(format!("invalid broker description: {e}")))? {
            ConnectionSpec::Rest(_) => Ok(Box::new(RestBroker::connect(raw, env)?)),
            ConnectionSpec::Tradier(_) => Ok(Box::new(TradierBroker::connect(raw, env)?)),
        }
    }
}
