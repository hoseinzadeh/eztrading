//! Answers AI calls made by compiled strategies (the C++ engine).
//!
//! The engine's runtime (package/common/sml.cpp) asks through one C callback, installed with
//! `ezt_set_inference(callback, ctx)`. [`EngineBridge`] is that callback over any [`Inference`]:
//! the host builds the same chain Studio uses ([`Live`](crate::runtime::Live) over the connections
//! saved in its config store, wrapped in [`Recording`](crate::runtime::Recording) to log answers
//! and [`Replay`](crate::runtime::Replay) after a restart), so a deployment and a backtest follow
//! the same rules. Nothing about a provider is decided here.
//!
//! The kill switch has a second, direct path: `ezt_ai_set_stopped(1)` makes the runtime return
//! every call's fallback without calling the host at all.

use crate::{runtime::Inference, Prompt};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::Mutex;

/// `write(sink, text, len)`: appends the answer (or the failure reason) on the engine's side.
pub type WriteFn = unsafe extern "C" fn(sink: *mut c_void, s: *const c_char, n: usize);

/// The callback's signature, as `ezt_set_inference` takes it.
pub type AskFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    conn: *const c_char,
    system: *const c_char,
    prompt: *const c_char,
    sink: *mut c_void,
    write: WriteFn,
) -> c_int;

/// The answer was written.
pub const ANSWERED: c_int = 0;
/// The call failed; the reason was written and the strategy uses its fallback.
pub const FAILED: c_int = 1;
/// The run must stop (a restarted deployment no longer matches its log); the reason was written.
pub const FATAL: c_int = 2;

pub struct EngineBridge {
    inner: Mutex<Box<dyn Inference>>,
}

impl EngineBridge {
    /// Keep the box alive for as long as the engine may call: pass [`EngineBridge::ctx`] and
    /// [`EngineBridge::ask`] to `ezt_set_inference`.
    pub fn new(inner: Box<dyn Inference>) -> Box<Self> {
        Box::new(Self { inner: Mutex::new(inner) })
    }

    pub fn ctx(&self) -> *mut c_void {
        self as *const Self as *mut c_void
    }

    /// One call: the same result the inference chain gives Studio.
    pub fn answer(&self, conn: &str, prompt: &Prompt) -> (c_int, String) {
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        match inner.ask(conn, prompt) {
            Ok(text) => (ANSWERED, text),
            Err(e) if e.is_fatal() => (FATAL, e.to_string()),
            Err(e) => (FAILED, e.to_string()),
        }
    }

    /// The C callback.
    ///
    /// # Safety
    /// `ctx` must come from [`EngineBridge::ctx`] of a live bridge, the strings must be valid
    /// NUL-terminated text, and `write` must accept `sink`.
    pub unsafe extern "C" fn ask(
        ctx: *mut c_void,
        conn: *const c_char,
        system: *const c_char,
        prompt: *const c_char,
        sink: *mut c_void,
        write: WriteFn,
    ) -> c_int {
        let text = |p: *const c_char| if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() };
        let bridge = &*(ctx as *const EngineBridge);
        let p = Prompt { system: text(system), prompt: text(prompt) };
        let conn = text(conn);
        let (status, out) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bridge.answer(&conn, &p)))
            .unwrap_or_else(|_| (FAILED, "the AI call failed unexpectedly".to_owned()));
        write(sink, out.as_ptr() as *const c_char, out.len());
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{AiCall, Recording, Replay, Scripted};
    use crate::AiError;
    use std::collections::VecDeque;
    use std::ffi::CString;
    use std::sync::{Arc, Mutex as M};

    unsafe extern "C" fn collect(sink: *mut c_void, s: *const c_char, n: usize) {
        let out = &mut *(sink as *mut String);
        out.push_str(std::str::from_utf8(std::slice::from_raw_parts(s as *const u8, n)).unwrap());
    }

    fn call(bridge: &EngineBridge, system: &str, prompt: &str) -> (c_int, String) {
        let (c, s, p) = (CString::new("").unwrap(), CString::new(system).unwrap(), CString::new(prompt).unwrap());
        let mut out = String::new();
        let st = unsafe { EngineBridge::ask(bridge.ctx(), c.as_ptr(), s.as_ptr(), p.as_ptr(), &mut out as *mut String as *mut c_void, collect) };
        (st, out)
    }

    #[test]
    fn answers_failures_and_fatal_errors_reach_the_engine() {
        let bridge = EngineBridge::new(Box::new(Scripted { rules: vec![("mood".into(), "buy".into())], asked: vec![] }));
        assert_eq!(call(&bridge, "", "mood?"), (ANSWERED, "buy".into()));
        assert_eq!(call(&bridge, "", "weather?"), (FAILED, "no scripted answer matches this prompt".into()));

        let recorded = VecDeque::from(vec![AiCall { conn: "".into(), key: "other".into(), answer: Some("x".into()), error: None }]);
        let bridge = EngineBridge::new(Box::new(Replay { recorded, then: crate::runtime::Off("off".into()) }));
        let (st, why) = call(&bridge, "", "mood?");
        assert_eq!(st, FATAL, "{why}");
    }

    #[test]
    fn recorded_answers_replay_after_a_restart() {
        let log: Arc<M<Vec<AiCall>>> = Arc::default();
        let sink = log.clone();
        let rec = Recording { inner: Scripted { rules: vec![("mood".into(), "hold".into())], asked: vec![] }, sink: Box::new(move |c| sink.lock().unwrap().push(c)) };
        let bridge = EngineBridge::new(Box::new(rec));
        assert_eq!(call(&bridge, "sys", "mood?").1, "hold");
        // after a restart the provider is gone, but the log still answers the same question
        let recorded: VecDeque<AiCall> = log.lock().unwrap().clone().into();
        let bridge = EngineBridge::new(Box::new(Replay { recorded, then: crate::runtime::Off("off".into()) }));
        assert_eq!(call(&bridge, "sys", "mood?"), (ANSWERED, "hold".into()));
        assert_eq!(call(&bridge, "sys", "mood?"), (FAILED, AiError::Off("off".into()).to_string()));
    }
}
