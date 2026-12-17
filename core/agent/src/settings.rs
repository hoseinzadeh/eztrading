//! The assistant's settings: which AI connection it uses and within what
//! limits. Every value has a default here and can be changed in Studio's
//! Settings page (stored with its other settings) or on `ezt-agent`'s command line.

use crate::agent::Config;
use ezt_inference::ChatOptions;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

/// Longest a single request to the provider may be allowed to take.
pub const MAX_TIMEOUT_SECS: u64 = 3600;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// The AI connection to use; empty = the default connection.
    pub connection: String,
    /// A model to use instead of the connection's; empty = the connection's.
    pub model: String,
    /// Longest answer per turn, in tokens.
    pub max_tokens: u32,
    /// Sent only when set.
    pub temperature: Option<f64>,
    /// Reasoning effort, sent only when set and only to providers whose
    /// mapping says where it goes (for example low, medium, high).
    pub effort: String,
    /// For one request to the provider.
    pub timeout_secs: u64,
    /// Extra tries after a rate-limit or server error.
    pub retries: u32,
    /// How long to wait for the connection's per-minute limit to have room.
    pub rate_wait_secs: u64,
    /// Model turns before giving up.
    pub max_turns: usize,
    /// Largest strategy the assistant may accept, in bytes.
    pub max_source_bytes: usize,
    /// Longest description a user may send, in characters.
    pub max_request_chars: usize,
    /// Largest reply accepted from the provider, in bytes.
    pub max_reply_bytes: u64,
    /// A folder whose files replace the built-in prompts; empty = built in.
    pub prompts_dir: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            connection: String::new(),
            model: String::new(),
            max_tokens: 16_000,
            temperature: None,
            effort: String::new(),
            timeout_secs: 600,
            retries: 3,
            rate_wait_secs: 60,
            max_turns: 12,
            max_source_bytes: 64 * 1024,
            max_request_chars: 8_000,
            max_reply_bytes: 4 * 1024 * 1024,
            prompts_dir: String::new(),
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<(), String> {
        if !self.connection.is_empty() && !ezt_inference::valid_name(&self.connection) {
            return Err(format!("`{}` is not a valid connection name", self.connection));
        }
        let check = |name: &str, v: u64, lo: u64, hi: u64| {
            if v < lo || v > hi {
                Err(format!("`{name}` must be between {lo} and {hi}"))
            } else {
                Ok(())
            }
        };
        check("max_tokens", self.max_tokens as u64, 256, 1_000_000)?;
        check("timeout_secs", self.timeout_secs, 5, MAX_TIMEOUT_SECS)?;
        check("retries", self.retries as u64, 0, 10)?;
        check("rate_wait_secs", self.rate_wait_secs, 0, 600)?;
        check("max_turns", self.max_turns as u64, 1, 200)?;
        check("max_source_bytes", self.max_source_bytes as u64, 1024, 16 * 1024 * 1024)?;
        check("max_request_chars", self.max_request_chars as u64, 100, 1_000_000)?;
        check("max_reply_bytes", self.max_reply_bytes, 64 * 1024, 64 * 1024 * 1024)?;
        if let Some(t) = self.temperature {
            if !(0.0..=2.0).contains(&t) {
                return Err("`temperature` must be between 0 and 2".into());
            }
        }
        if self.effort.len() > 32 || !self.effort.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err("`effort` must be a short word such as low, medium or high".into());
        }
        Ok(())
    }

    /// Reads settings from JSON, filling in defaults, and checks them.
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let s: Settings = serde_json::from_value(strip_nulls(v)).map_err(|e| format!("assistant settings: {e}"))?;
        s.validate()?;
        Ok(s)
    }

    /// Applies the fields set in `overrides` (a JSON object) on top.
    pub fn with(&self, overrides: &Value) -> Result<Self, String> {
        let mut base = serde_json::to_value(self).map_err(|e| e.to_string())?;
        if let (Some(b), Some(o)) = (base.as_object_mut(), overrides.as_object()) {
            for (k, v) in o {
                b.insert(k.clone(), v.clone());
            }
        }
        Self::from_json(&base)
    }

    pub fn chat_options(&self) -> ChatOptions {
        ChatOptions {
            model: Some(self.model.trim().to_owned()).filter(|m| !m.is_empty()),
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            effort: Some(self.effort.trim().to_owned()).filter(|e| !e.is_empty()),
            timeout: Duration::from_secs(self.timeout_secs),
            retries: self.retries,
            max_retry_wait: Duration::from_secs(60),
            max_reply_bytes: self.max_reply_bytes,
            rate_wait: Duration::from_secs(self.rate_wait_secs),
        }
    }

    pub fn config(&self, allow_cpp: bool, verbose: bool) -> Config {
        Config { max_turns: self.max_turns, allow_cpp, verbose, max_source_bytes: self.max_source_bytes }
    }

    pub fn prompts_dir(&self) -> Option<std::path::PathBuf> {
        Some(self.prompts_dir.trim()).filter(|d| !d.is_empty()).map(std::path::PathBuf::from)
    }

    /// The prompts folder to read: a relative one is inside the workspace.
    pub fn prompts_path(&self, workspace: &std::path::Path) -> Option<std::path::PathBuf> {
        self.prompts_dir().map(|d| workspace.join(d))
    }
}

/// The model the settings point at: their AI connection (or the default
/// one), with the assistant's own options on top.
pub fn model(reg: &ezt_inference::Registry, s: &Settings) -> Result<std::sync::Arc<dyn ezt_inference::ChatModel>, String> {
    reg.chat_model(s.connection.trim(), &s.chat_options()).map_err(|e| match e {
        ezt_inference::AiError::NoConnection(_) => format!("{e}. Add one under AI connections in the AI section of Studio's Settings, or import one from a JSON file (see docs/inference.md)."),
        other => other.to_string(),
    })
}

/// `null` means "use the default".
fn strip_nulls(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().filter(|(k, v)| !v.is_null() || *k == "temperature").map(|(k, v)| (k.clone(), v.clone())).collect()),
        other => other.clone(),
    }
}

/// The settings section for the assistant, in the JSON form a settings page
/// registers (`register_json`). The page stores the values wherever it keeps
/// its settings (the database, when one is set up); [`Settings::from_json`]
/// reads them back.
pub fn schema() -> Value {
    let d = Settings::default();
    json!({
        "section": "assistant",
        "title": "Strategy assistant",
        "help": "The assistant that writes, fixes and explains strategies. It uses one of the AI connections; any provider whose mapping has a `chat` section works. Changes apply to the next request.",
        "fields": [
            {"key": "connection", "label": "AI connection", "kind": "text", "default": "", "help": "One of the AI connections above. Empty uses the default one."},
            {"key": "model", "label": "Model", "kind": "text", "default": "", "help": "Leave empty to use the connection's model."},
            {"key": "max_tokens", "label": "Longest answer per turn (tokens)", "kind": "integer", "default": d.max_tokens, "min": 256, "max": 1000000},
            {"key": "temperature", "label": "Temperature", "kind": "number", "min": 0.0, "max": 2.0, "help": "Leave empty to use the model's own; some models accept none."},
            {"key": "effort", "label": "Reasoning effort", "kind": "text", "default": "", "help": "For example low, medium or high. Sent only to providers whose mapping has an effort setting."},
            {"key": "timeout_secs", "label": "Timeout per request (seconds)", "kind": "integer", "default": d.timeout_secs, "min": 5, "max": MAX_TIMEOUT_SECS},
            {"key": "retries", "label": "Retries after a rate-limit or server error", "kind": "integer", "default": d.retries, "min": 0, "max": 10},
            {"key": "rate_wait_secs", "label": "Wait for the connection's per-minute limit (seconds)", "kind": "integer", "default": d.rate_wait_secs, "min": 0, "max": 600},
            {"key": "max_turns", "label": "Most model turns per task", "kind": "integer", "default": d.max_turns, "min": 1, "max": 200},
            {"key": "max_source_bytes", "label": "Largest strategy (bytes)", "kind": "integer", "default": d.max_source_bytes, "min": 1024, "max": 16777216},
            {"key": "max_request_chars", "label": "Longest description (characters)", "kind": "integer", "default": d.max_request_chars, "min": 100, "max": 1000000},
            {"key": "max_reply_bytes", "label": "Largest provider reply (bytes)", "kind": "integer", "default": d.max_reply_bytes, "min": 65536, "max": 67108864},
            {"key": "prompts_dir", "label": "Prompts folder", "kind": "text", "default": "", "help": "A folder inside the workspace whose files replace the built-in prompts (system.md, generate.md, fix.md, explain.md, tools.json, ...). Empty uses the built-in ones."}
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_overrides_and_checks() {
        let s = Settings::from_json(&json!({})).unwrap();
        assert_eq!(s, Settings::default());
        let s = s.with(&json!({"connection": "writer", "model": "m2", "temperature": 0.3, "effort": "high"})).unwrap();
        let o = s.chat_options();
        assert_eq!((o.model.as_deref(), o.temperature, o.effort.as_deref()), (Some("m2"), Some(0.3), Some("high")));
        assert!(Settings::default().with(&json!({"max_turns": 0})).is_err());
        assert!(Settings::default().with(&json!({"connection": "../x"})).is_err());
        assert!(Settings::default().with(&json!({"effort": "high; rm"})).is_err());
        assert!(Settings::from_json(&json!({"api_key": "x"})).is_err(), "keys belong to connections, not here");
        assert_eq!(Settings::from_json(&json!({"max_tokens": null})).unwrap().max_tokens, 16_000);
    }

    #[test]
    fn nothing_names_a_provider_or_model_by_default() {
        let d = Settings::default();
        assert_eq!((d.connection.as_str(), d.model.as_str(), d.effort.as_str()), ("", "", ""));
    }

    #[test]
    fn schema_lists_every_setting() {
        let v = schema();
        assert_eq!(v["section"], "assistant");
        let keys: Vec<&str> = v["fields"].as_array().unwrap().iter().map(|f| f["key"].as_str().unwrap()).collect();
        let all = serde_json::to_value(Settings::default()).unwrap();
        for k in all.as_object().unwrap().keys() {
            assert!(keys.contains(&k.as_str()), "{k} is not in the schema");
        }
    }
}
