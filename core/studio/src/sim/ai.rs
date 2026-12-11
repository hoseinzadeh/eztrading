//! AI calls from strategies: `brain.ask(...)`, `brain.choose(...)`, ...
//!
//! Every call names a deterministic fallback, and the fallback is what the
//! strategy gets whenever the AI cannot give a usable answer: no connection,
//! a timeout, a rate or cost limit, the kill switch, an answer in the wrong
//! form, or a run where AI is off (backtests by default). An AI answer is only
//! a value: orders it leads to still go through sizing, the risk guard and the
//! kill switch like any other.

use super::{Interp, Value, R};
use ezt_inference::{AiError, Prompt};
use serde::Deserialize;
use std::collections::BTreeMap;

/// How a backtest answers AI calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiMode {
    /// No calls: every call uses its fallback (repeatable, free, no look-ahead).
    #[default]
    Off,
    /// Real calls, remembered in the workspace so a rerun asks nothing again.
    Cache,
    /// Real calls every time.
    Live,
}

/// What answers a backtest's AI calls. `Off` gives `None` (every call uses its
/// fallback). `Cache` answers from saved answers first and asks for real (within
/// `max_calls`) only what it has not seen; with `max_calls` 0 it only replays.
/// Saved answers are in the database when `db` is given (the answers live bots got
/// too, so a backtest can replay them), otherwise in
/// `<workspace>/.inference/cache.jsonl`. `Live` asks for real every time, within
/// `max_calls`. The kill switch stops real calls in every mode.
pub fn for_backtest(
    mode: AiMode,
    max_calls: usize,
    registry: &std::sync::Arc<ezt_inference::Registry>,
    workspace: &std::path::Path,
    db: Option<&ezt_inference::db::DbInference>,
    stopped: ezt_inference::runtime::StopFn,
) -> Option<Box<dyn ezt_inference::Inference>> {
    use ezt_inference::runtime::{Budget, Cache, Live};
    let live = Budget { inner: Live { registry: registry.clone(), stopped }, left: max_calls, used: 0 };
    match mode {
        AiMode::Off => None,
        AiMode::Cache => Some(match db {
            Some(db) => Box::new(Cache::new(Box::new(db.answers("backtest")), live)),
            None => Box::new(Cache::open(workspace.join(".inference").join("cache.jsonl"), live)),
        }),
        AiMode::Live => Some(Box::new(live)),
    }
}

/// The largest `max_calls` a backtest may ask for.
pub const MAX_BACKTEST_CALLS: usize = 10_000;

pub(crate) const METHODS: &[&str] = &["ask", "choose", "score", "yes", "json", "sentiment", "ok", "error"];

impl<'a> Interp<'a> {
    fn text_arg(&self, v: &Value) -> R<String> {
        Ok(match v {
            Value::Str(s) => s.clone(),
            v @ (Value::Tick { .. } | Value::Ind { .. }) => Value::Num(self.num(v)?).show(),
            other => other.show(),
        })
    }

    /// One call. `Ok(Err(why))` is a failure the strategy falls back from;
    /// `Err` stops the run (a restarted deployment that no longer matches its log).
    pub(super) fn ask_ai(&mut self, conn: &str, system: String, prompt: String) -> R<Result<String, String>> {
        self.st.ai_calls += 1;
        let p = Prompt { system, prompt };
        let r = match self.st.ai.as_mut() {
            Some(ai) => ai.ask(conn, &p),
            None => Err(AiError::Off("AI calls are off in this run".into())),
        };
        match r {
            Ok(text) => {
                self.st.ai_last_error = None;
                Ok(Ok(text.trim().to_owned()))
            }
            Err(e) if e.is_fatal() => self.err(e.to_string()),
            Err(e) => Ok(Err(e.to_string())),
        }
    }

    pub(super) fn fall_back(&mut self, why: String, fallback: Value) -> Value {
        self.st.ai_fallbacks += 1;
        let note = format!("AI: {why}; the fallback was used");
        if self.st.ai_reported.len() < 50 && self.st.ai_reported.insert(note.clone()) {
            self.st.warnings.push(note);
        }
        self.st.ai_last_error = Some(why);
        fallback
    }

    pub(super) fn ai_method(&mut self, conn: &str, m: &str, args: Vec<Value>) -> R<Value> {
        match (m, &args[..]) {
            ("ok", []) => Ok(Value::Bool(self.st.ai_last_error.is_none())),
            ("error", []) => Ok(Value::Str(self.st.ai_last_error.clone().unwrap_or_default())),
            ("sentiment", _) => self.sentiment(conn, &args),
            ("ask", [prompt, fallback]) => {
                let prompt = self.text_arg(prompt)?;
                match self.ask_ai(conn, "Answer briefly and plainly.".into(), prompt)? {
                    Ok(t) if !t.is_empty() => Ok(Value::Str(t)),
                    Ok(_) => Ok(self.fall_back("the answer was empty".into(), fallback.clone())),
                    Err(why) => Ok(self.fall_back(why, fallback.clone())),
                }
            }
            ("choose", [prompt, Value::List(options), fallback]) => {
                let mut opts = vec![];
                for o in options {
                    opts.push(self.text_arg(o)?);
                }
                if opts.is_empty() {
                    return self.err("`choose` needs at least one option");
                }
                let system = format!("Answer with exactly one of these options and nothing else: {}.", opts.join(", "));
                let prompt = self.text_arg(prompt)?;
                match self.ask_ai(conn, system, prompt)? {
                    Ok(t) => match pick_option(&t, &opts) {
                        Some(i) => Ok(options[i].clone()),
                        None => Ok(self.fall_back("the answer was not one of the options".into(), fallback.clone())),
                    },
                    Err(why) => Ok(self.fall_back(why, fallback.clone())),
                }
            }
            ("score", [prompt, lo, hi, fallback]) => {
                let (lo, hi) = (self.num(lo)?, self.num(hi)?);
                if !(lo < hi) {
                    return self.err("`score(prompt, low, high, fallback)` needs low < high");
                }
                let system = format!("Answer with a single number from {} to {} and nothing else.", Value::Num(lo).show(), Value::Num(hi).show());
                let prompt = self.text_arg(prompt)?;
                match self.ask_ai(conn, system, prompt)? {
                    Ok(t) => match first_number(&t) {
                        Some(x) if (lo..=hi).contains(&x) => Ok(Value::Num(x)),
                        Some(_) => Ok(self.fall_back("the score was out of range".into(), fallback.clone())),
                        None => Ok(self.fall_back("the answer was not a number".into(), fallback.clone())),
                    },
                    Err(why) => Ok(self.fall_back(why, fallback.clone())),
                }
            }
            ("yes", [prompt, fallback]) => {
                let prompt = self.text_arg(prompt)?;
                match self.ask_ai(conn, "Answer with yes or no and nothing else.".into(), prompt)? {
                    Ok(t) => match yes_no(&t) {
                        Some(b) => Ok(Value::Bool(b)),
                        None => Ok(self.fall_back("the answer was not yes or no".into(), fallback.clone())),
                    },
                    Err(why) => Ok(self.fall_back(why, fallback.clone())),
                }
            }
            ("json", [prompt, Value::List(fields)]) | ("json", [prompt, Value::List(fields), _]) => {
                let fallback = args.get(2).cloned().unwrap_or_else(|| Value::Map(BTreeMap::new()));
                let mut names = vec![];
                for f in fields {
                    names.push(self.text_arg(f)?);
                }
                let system = format!("Answer with one JSON object with exactly these fields and nothing else: {}.", names.join(", "));
                let prompt = self.text_arg(prompt)?;
                match self.ask_ai(conn, system, prompt)? {
                    Ok(t) => match json_object(&t) {
                        Some(obj) => {
                            let mut out = BTreeMap::new();
                            for name in &names {
                                if let Some(v) = obj.get(name).and_then(from_json) {
                                    out.insert(name.clone(), v);
                                }
                            }
                            if out.is_empty() && !names.is_empty() {
                                Ok(self.fall_back("the JSON answer had none of the fields".into(), fallback))
                            } else {
                                Ok(Value::Map(out))
                            }
                        }
                        None => Ok(self.fall_back("the answer was not a JSON object".into(), fallback)),
                    },
                    Err(why) => Ok(self.fall_back(why, fallback)),
                }
            }
            _ => self.err(format!(
                "an AI connection has no method `{m}` with {} argument(s); use sentiment(symbol, fallback), ask(prompt, fallback), choose(prompt, options, fallback), score(prompt, low, high, fallback), yes(prompt, fallback), json(prompt, fields), ok() or error()",
                args.len()
            )),
        }
    }
}

fn normalise(s: &str) -> String {
    s.trim().trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()
}

/// The option an answer names: an exact match (ignoring case and
/// punctuation), or the only option that appears in it as a whole word.
pub fn pick_option(answer: &str, opts: &[String]) -> Option<usize> {
    let a = normalise(answer);
    if let Some(i) = opts.iter().position(|o| normalise(o) == a) {
        return Some(i);
    }
    let words: Vec<String> = answer.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-')).map(str::to_lowercase).collect();
    let hits: Vec<usize> = opts.iter().enumerate().filter(|(_, o)| words.contains(&normalise(o))).map(|(i, _)| i).collect();
    if hits.len() == 1 {
        Some(hits[0])
    } else {
        None
    }
}

pub fn first_number(s: &str) -> Option<f64> {
    let mut start = None;
    for (i, c) in s.char_indices() {
        if c.is_ascii_digit() || c == '.' || ((c == '-' || c == '+') && start.is_none()) {
            start.get_or_insert(i);
        } else if let Some(st) = start {
            if let Ok(x) = s[st..i].parse::<f64>() {
                return Some(x);
            }
            start = None;
        }
    }
    start.and_then(|st| s[st..].parse().ok())
}

pub fn yes_no(s: &str) -> Option<bool> {
    let first = s.split(|c: char| !c.is_alphanumeric()).find(|w| !w.is_empty())?.to_lowercase();
    match first.as_str() {
        "yes" | "true" | "y" => Some(true),
        "no" | "false" | "n" => Some(false),
        _ => None,
    }
}

fn json_object(s: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let (a, b) = (s.find('{')?, s.rfind('}')?);
    match serde_json::from_str(s.get(a..=b)?).ok()? {
        serde_json::Value::Object(m) => Some(m),
        _ => None,
    }
}

fn from_json(v: &serde_json::Value) -> Option<Value> {
    use serde_json::Value as J;
    Some(match v {
        J::Null => return None,
        J::Bool(b) => Value::Bool(*b),
        J::Number(n) => Value::Num(n.as_f64()?),
        J::String(s) => Value::Str(s.clone()),
        J::Array(items) => Value::List(items.iter().filter_map(from_json).collect()),
        J::Object(m) => Value::Map(m.iter().filter_map(|(k, v)| Some((k.clone(), from_json(v)?))).collect()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_parsed_strictly() {
        let opts = vec!["buy".to_string(), "hold".to_string(), "sell".to_string()];
        assert_eq!(pick_option("Hold.", &opts), Some(1));
        assert_eq!(pick_option("I would sell now", &opts), Some(2));
        assert_eq!(pick_option("buy or sell", &opts), None);
        assert_eq!(pick_option("seller", &opts), None);
        assert_eq!(first_number("Score: 0.75/1"), Some(0.75));
        assert_eq!(first_number("-3"), Some(-3.0));
        assert_eq!(first_number("none"), None);
        assert_eq!(yes_no("Yes, it is."), Some(true));
        assert_eq!(yes_no("no"), Some(false));
        assert_eq!(yes_no("maybe"), None);
        assert!(json_object("Here: {\"a\": 1} done").is_some());
    }
}
