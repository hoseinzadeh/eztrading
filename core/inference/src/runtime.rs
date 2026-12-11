//! How a running strategy reaches AI: one trait, several ways to answer.
//!
//! - [`Off`] never calls (backtests without AI): every call falls back.
//! - [`Scripted`] answers from fixed rules (strategy tests).
//! - [`Live`] calls a connection through the [`Registry`], within its limits,
//!   unless the kill switch is on.
//! - [`Recording`] passes calls through and hands each result to a sink, so a
//!   deployment can write it to its log.
//! - [`Replay`] answers from that log first, so a restarted deployment gets the
//!   same answers without asking again, then passes through.
//! - [`Cache`] keeps answers in an [`AnswerStore`] (a file or the database), so
//!   backtests and reruns that use AI are repeatable.
//! - [`Budget`] caps the number of calls (a backtest's `max_calls`).

use crate::registry::Registry;
use crate::{question_key, AiError, Prompt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

/// One AI call as recorded: enough to give the same result again.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AiCall {
    /// The connection asked (`""` = default).
    pub conn: String,
    /// [`question_key`] of the question.
    pub key: String,
    /// The answer, or `None` if the call failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub trait Inference: Send {
    /// Asks connection `conn` (`""` = the default one).
    fn ask(&mut self, conn: &str, prompt: &Prompt) -> Result<String, AiError>;
}

/// Never calls.
pub struct Off(pub String);

impl Inference for Off {
    fn ask(&mut self, _: &str, _: &Prompt) -> Result<String, AiError> {
        Err(AiError::Off(self.0.clone()))
    }
}

/// Answers from rules: the first rule whose text is in the prompt wins.
#[derive(Debug, Clone, Default)]
pub struct Scripted {
    pub rules: Vec<(String, String)>,
    pub asked: Vec<String>,
}

impl Inference for Scripted {
    fn ask(&mut self, _: &str, p: &Prompt) -> Result<String, AiError> {
        self.asked.push(p.prompt.clone());
        let hay = format!("{}\n{}", p.system, p.prompt);
        self.rules
            .iter()
            .find(|(m, _)| hay.contains(m.as_str()))
            .map(|(_, a)| a.clone())
            .ok_or_else(|| AiError::Off("no scripted answer matches this prompt".into()))
    }
}

pub type StopFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Calls connections for real.
pub struct Live {
    pub registry: Arc<Registry>,
    /// True when the kill switch is on.
    pub stopped: StopFn,
}

impl Inference for Live {
    fn ask(&mut self, conn: &str, p: &Prompt) -> Result<String, AiError> {
        if (self.stopped)() {
            return Err(AiError::Stopped);
        }
        self.registry.complete(conn, p).map(|a| a.text)
    }
}

pub struct Recording<I: Inference> {
    pub inner: I,
    pub sink: Box<dyn FnMut(AiCall) + Send>,
}

impl<I: Inference> Inference for Recording<I> {
    fn ask(&mut self, conn: &str, p: &Prompt) -> Result<String, AiError> {
        let r = self.inner.ask(conn, p);
        if !matches!(r, Err(AiError::Diverged(_))) {
            (self.sink)(AiCall {
                conn: conn.to_owned(),
                key: question_key(conn, p),
                answer: r.as_ref().ok().cloned(),
                error: r.as_ref().err().map(|e| e.to_string()),
            });
        }
        r
    }
}

pub struct Replay<I: Inference> {
    pub recorded: VecDeque<AiCall>,
    pub then: I,
}

impl<I: Inference> Replay<I> {
    pub fn remaining(&self) -> usize {
        self.recorded.len()
    }
}

impl<I: Inference> Inference for Replay<I> {
    fn ask(&mut self, conn: &str, p: &Prompt) -> Result<String, AiError> {
        let Some(rec) = self.recorded.pop_front() else {
            return self.then.ask(conn, p);
        };
        let key = question_key(conn, p);
        if rec.conn != conn || rec.key != key {
            self.recorded.clear();
            return Err(AiError::Diverged(format!(
                "replaying the deployment's log: the strategy asked AI connection `{conn}` a different question than the log recorded; it no longer matches its history"
            )));
        }
        match rec.answer {
            Some(a) => Ok(a),
            None => Err(AiError::Off(rec.error.unwrap_or_else(|| "the recorded call failed".into()))),
        }
    }
}

/// Where [`Cache`] keeps answers: a file ([`FileAnswers`]), the platform database (the `db`
/// feature's `DbAnswers`), or anything else that can look an answer up and save one.
pub trait AnswerStore: Send {
    /// A saved answer to this question for this connection.
    fn find(&mut self, conn: &str, key: &str) -> Option<String>;
    /// Saves one call (its answer, or why it failed).
    fn save(&mut self, call: &AiCall);
    /// Where the answers are kept, in words.
    fn describe(&self) -> String;
}

/// Answers in a JSON-lines file, one [`AiCall`] per line.
pub struct FileAnswers {
    path: PathBuf,
    map: HashMap<(String, String), String>,
}

impl FileAnswers {
    pub fn open(path: PathBuf) -> Self {
        let mut map = HashMap::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                if let Ok(c) = serde_json::from_str::<AiCall>(line) {
                    if let Some(a) = c.answer {
                        map.insert((c.conn, c.key), a);
                    }
                }
            }
        }
        FileAnswers { path, map }
    }
}

impl AnswerStore for FileAnswers {
    fn find(&mut self, conn: &str, key: &str) -> Option<String> {
        self.map.get(&(conn.to_owned(), key.to_owned())).cloned()
    }

    fn save(&mut self, call: &AiCall) {
        let Some(answer) = &call.answer else { return };
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = writeln!(f, "{}", serde_json::to_string(call).unwrap_or_default());
        }
        self.map.insert((call.conn.clone(), call.key.clone()), answer.clone());
    }

    fn describe(&self) -> String {
        format!("the file {}", self.path.display())
    }
}

/// Answers from an [`AnswerStore`] first and asks `inner` only what it has not seen, saving the
/// new answers (repeatable backtests and reruns that use AI).
pub struct Cache<I: Inference> {
    pub inner: I,
    store: Box<dyn AnswerStore>,
    pub hits: usize,
}

impl<I: Inference> Cache<I> {
    /// Answers kept in a JSON-lines file.
    pub fn open(path: PathBuf, inner: I) -> Self {
        Self::new(Box::new(FileAnswers::open(path)), inner)
    }

    pub fn new(store: Box<dyn AnswerStore>, inner: I) -> Self {
        Cache { inner, store, hits: 0 }
    }

    pub fn describe(&self) -> String {
        self.store.describe()
    }
}

impl<I: Inference> Inference for Cache<I> {
    fn ask(&mut self, conn: &str, p: &Prompt) -> Result<String, AiError> {
        let key = question_key(conn, p);
        if let Some(a) = self.store.find(conn, &key) {
            self.hits += 1;
            return Ok(a);
        }
        let a = self.inner.ask(conn, p)?;
        self.store.save(&AiCall { conn: conn.to_owned(), key, answer: Some(a.clone()), error: None });
        Ok(a)
    }
}

pub struct Budget<I: Inference> {
    pub inner: I,
    pub left: usize,
    pub used: usize,
}

impl<I: Inference> Inference for Budget<I> {
    fn ask(&mut self, conn: &str, p: &Prompt) -> Result<String, AiError> {
        if self.left == 0 {
            return Err(AiError::Limit("this run's AI call budget is used up".into()));
        }
        self.left -= 1;
        self.used += 1;
        self.inner.ask(conn, p)
    }
}

impl Inference for Box<dyn Inference> {
    fn ask(&mut self, conn: &str, p: &Prompt) -> Result<String, AiError> {
        (**self).ask(conn, p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn q(s: &str) -> Prompt {
        Prompt { system: String::new(), prompt: s.into() }
    }

    fn scripted() -> Scripted {
        Scripted { rules: vec![("earnings".into(), "bullish".into())], asked: vec![] }
    }

    #[test]
    fn recording_then_replay_gives_the_same_answers_without_asking() {
        let log = Arc::new(Mutex::new(vec![]));
        let l2 = log.clone();
        let mut rec = Recording { inner: scripted(), sink: Box::new(move |c| l2.lock().unwrap().push(c)) };
        assert_eq!(rec.ask("a", &q("earnings beat")).unwrap(), "bullish");
        assert!(rec.ask("a", &q("weather")).is_err());
        let recorded: VecDeque<AiCall> = log.lock().unwrap().iter().cloned().collect();
        assert_eq!(recorded.len(), 2);

        // A replay answers from the log; the model behind it is not asked.
        let mut rep = Replay { recorded, then: Scripted::default() };
        assert_eq!(rep.ask("a", &q("earnings beat")).unwrap(), "bullish");
        assert!(rep.ask("a", &q("weather")).is_err());
        assert!(rep.then.asked.is_empty());
        // Then it passes through.
        assert!(rep.ask("a", &q("new")).is_err());
        assert_eq!(rep.then.asked, vec!["new".to_string()]);
    }

    #[test]
    fn a_different_question_on_replay_diverges() {
        let recorded = VecDeque::from(vec![AiCall { conn: "a".into(), key: question_key("a", &q("x")), answer: Some("1".into()), error: None }]);
        let mut rep = Replay { recorded, then: Off("off".into()) };
        let e = rep.ask("a", &q("y")).unwrap_err();
        assert!(e.is_fatal());
    }

    #[test]
    fn cache_answers_repeat_questions_from_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c/cache.jsonl");
        let mut c = Cache::open(path.clone(), scripted());
        assert_eq!(c.ask("a", &q("earnings")).unwrap(), "bullish");
        assert_eq!(c.ask("a", &q("earnings")).unwrap(), "bullish");
        assert_eq!(c.inner.asked.len(), 1);
        let mut c2 = Cache::open(path, Off("off".into()));
        assert_eq!(c2.ask("a", &q("earnings")).unwrap(), "bullish");
        assert_eq!(c2.hits, 1);
    }

    #[test]
    fn budget_and_kill_switch() {
        let mut b = Budget { inner: scripted(), left: 1, used: 0 };
        assert!(b.ask("a", &q("earnings")).is_ok());
        assert!(matches!(b.ask("a", &q("earnings")), Err(AiError::Limit(_))));

        let mut live = Live { registry: Arc::new(Registry::in_memory(Arc::new(|_| None))), stopped: Arc::new(|| true) };
        assert_eq!(live.ask("", &q("x")).unwrap_err(), AiError::Stopped);
    }
}
