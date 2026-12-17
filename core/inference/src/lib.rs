//! Generic connections to AI inference providers, for strategies.
//!
//! Nothing here knows any one provider, and nothing is built in. A provider is
//! a JSON *mapping* (see [`spec`]) that says how to call its HTTP API; a
//! *connection* (see [`registry`]) picks a mapping, a model and limits. Both
//! are records in a config store (see [`store`]), added by importing JSON or
//! from the Studio's settings. `examples/inference-providers/` holds example
//! mappings to import; nothing loads them by itself. Keys are kept apart, in a
//! write-only secret store, and never leave the server.
//!
//! Strategies reach a connection through [`runtime::Inference`], which adds the
//! safety a trading bot needs: every call has a timeout and rate and cost
//! limits, a tripped kill switch stops all calls, and answers are recorded so
//! a restarted deployment replays them instead of asking again.

pub mod chat;
pub mod client;
#[cfg(feature = "db")]
pub mod db;
pub mod engine;
pub mod gate;
pub mod registry;
pub mod runtime;
pub mod spec;
pub mod store;

pub use chat::{ChatMessage, ChatModel, ChatOptions, ChatReply, ChatRequest, Stop, ToolCall, ToolOutput, ToolSpec};
pub use client::HttpModel;
pub use gate::{Limits, Usage};
pub use registry::{ConnectionConfig, Imported, Registry};
pub use store::{ConfigStore, SecretStore};
pub use runtime::{AiCall, Inference};
pub use spec::ProviderSpec;

use serde::{Deserialize, Serialize};
use std::fmt;

/// One question for a model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Prompt {
    /// Extra instructions, added after the connection's own system prompt.
    pub system: String,
    pub prompt: String,
}

/// A model's answer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    pub text: String,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AiError {
    /// No connection by that name (or no default connection).
    NoConnection(String),
    /// The mapping needs a key and none is saved.
    NoKey(String),
    /// Refused before calling: a rate, call or cost limit, or a prompt too long.
    Limit(String),
    /// The kill switch is tripped.
    Stopped,
    /// AI calls are off here (for example in a backtest without AI).
    Off(String),
    Timeout,
    /// The provider answered with an error, or could not be reached.
    Provider(String),
    /// The reply did not have the answer where the mapping says.
    BadReply(String),
    /// A restarted deployment asked something other than what its log recorded.
    Diverged(String),
}

impl AiError {
    /// Errors that must stop the strategy, not just fall back.
    pub fn is_fatal(&self) -> bool {
        matches!(self, AiError::Diverged(_))
    }
}

impl fmt::Display for AiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AiError::NoConnection(n) if n.is_empty() => write!(f, "no default AI connection is set up"),
            AiError::NoConnection(n) => write!(f, "no AI connection named `{n}`"),
            AiError::NoKey(n) => write!(f, "AI connection `{n}` needs an API key; add it in Settings"),
            AiError::Limit(m) => write!(f, "{m}"),
            AiError::Stopped => write!(f, "the kill switch is on, so AI calls are stopped"),
            AiError::Off(m) => write!(f, "{m}"),
            AiError::Timeout => write!(f, "the AI provider did not answer in time"),
            AiError::Provider(m) => write!(f, "AI provider error: {m}"),
            AiError::BadReply(m) => write!(f, "unexpected reply from the AI provider: {m}"),
            AiError::Diverged(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for AiError {}

/// A model: anything that answers a prompt. [`HttpModel`] is the real one;
/// tests use stand-ins.
pub trait Model: Send + Sync {
    fn complete(&self, prompt: &Prompt) -> Result<Answer, AiError>;
}

/// Names of providers and connections: they become record names.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A base URL must be `https://`, or `http://` to this machine or a private
/// network (a model server such as Ollama on the LAN). No user name,
/// password, query or fragment.
pub fn check_base_url(s: &str) -> Result<(), String> {
    let u = url::Url::parse(s).map_err(|e| format!("`{s}` is not a URL: {e}"))?;
    if !u.username().is_empty() || u.password().is_some() {
        return Err("the base URL may not hold a user name or password; keys go in the API key field".into());
    }
    if u.query().is_some() || u.fragment().is_some() {
        return Err("the base URL may not have a query or fragment".into());
    }
    let host = u.host().ok_or_else(|| format!("`{s}` has no host"))?;
    match u.scheme() {
        "https" => Ok(()),
        "http" if is_local(&host) => Ok(()),
        "http" => Err("use https:// (plain http:// is only allowed to this machine or a private network)".into()),
        other => Err(format!("`{other}://` is not supported; use https://")),
    }
}

fn is_local(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(d) => *d == "localhost" || d.ends_with(".local"),
        url::Host::Ipv4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        url::Host::Ipv6(ip) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// The host (and port, if not the default) of a URL, lower case.
pub fn host_of(s: &str) -> Option<String> {
    let u = url::Url::parse(s).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    Some(match u.port() {
        Some(p) => format!("{host}:{p}"),
        None => host,
    })
}

/// A stable key for a question, so a recorded answer can be matched to the
/// question that a replay asks: FNV-1a 64 over the connection and prompt.
pub fn question_key(conn: &str, prompt: &Prompt) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for part in [conn, "\u{1}", &prompt.system, "\u{1}", &prompt.prompt] {
        for b in part.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    format!("{h:016x}")
}

/// The example files in `examples/inference-providers/` (each one mapping, in
/// the database's configuration file format), for tests only.
#[cfg(test)]
pub(crate) const EXAMPLE_FILES: &[(&str, &str)] = &[
    ("anthropic", include_str!("../../../examples/inference-providers/anthropic.json")),
    ("gemini", include_str!("../../../examples/inference-providers/gemini.json")),
    ("ollama", include_str!("../../../examples/inference-providers/ollama.json")),
    ("openai-chat", include_str!("../../../examples/inference-providers/openai-chat.json")),
];

/// The DeepSeek example: a mapping with fields of its own, and a connection
/// without a key.
#[cfg(test)]
pub(crate) const DEEPSEEK_EXAMPLE: &str = include_str!("../../../examples/deepseek-connection.json");

/// The mapping in one example file.
#[cfg(test)]
pub(crate) fn example_mapping(name: &str) -> serde_json::Value {
    let text = EXAMPLE_FILES.iter().find(|(n, _)| *n == name).unwrap().1;
    let doc: serde_json::Value = serde_json::from_str(text).unwrap();
    doc["configs"][0]["body"].clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls_must_be_https_unless_local() {
        assert!(check_base_url("https://api.example.com").is_ok());
        assert!(check_base_url("http://127.0.0.1:11434").is_ok());
        assert!(check_base_url("http://192.168.1.20:8000").is_ok());
        assert!(check_base_url("http://localhost:8080").is_ok());
        assert!(check_base_url("http://api.example.com").is_err());
        assert!(check_base_url("https://user:pw@api.example.com").is_err());
        assert!(check_base_url("https://api.example.com/?key=1").is_err());
        assert!(check_base_url("ftp://api.example.com").is_err());
    }

    #[test]
    fn question_keys_are_stable_and_distinct() {
        let p = Prompt { system: "s".into(), prompt: "is it up?".into() };
        assert_eq!(question_key("a", &p), question_key("a", &p));
        assert_ne!(question_key("a", &p), question_key("b", &p));
        assert_ne!(question_key("a", &p), question_key("a", &Prompt { prompt: "is it down?".into(), ..p.clone() }));
        assert_eq!(host_of("https://API.example.com/x").as_deref(), Some("api.example.com"));
        assert_eq!(host_of("http://127.0.0.1:11434").as_deref(), Some("127.0.0.1:11434"));
    }
}
