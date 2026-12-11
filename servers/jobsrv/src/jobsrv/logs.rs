//! What each bot printed, kept in memory so it can be read per bot.
//!
//! A plugin's runtime puts `[bot N] ` in front of every line a bot writes and hands it
//! to [`collect`]. The line still goes to this server's output as before.

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Lines kept per bot; older ones are dropped.
const KEEP: usize = 500;
const MAX_LINE: usize = 2000;
const WARNING: c_int = 1;
const ERROR: c_int = 2;

fn store() -> MutexGuard<'static, HashMap<u32, VecDeque<String>>> {
    static LOGS: OnceLock<Mutex<HashMap<u32, VecDeque<String>>>> = OnceLock::new();
    LOGS.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner())
}

/// The bot a line is from and what it says.
fn split(line: &str) -> Option<(u32, &str)> {
    let (id, text) = line.strip_prefix("[bot ")?.split_once("] ")?;
    Some((id.parse().ok()?, text))
}

fn keep(line: &str, level: c_int) {
    let Some((id, text)) = split(line) else { return };
    let kind = match level {
        WARNING => "warning: ",
        ERROR => "error: ",
        _ => "",
    };
    let text: String = text.chars().take(MAX_LINE).collect();
    let mut logs = store();
    let lines = logs.entry(id).or_default();
    if lines.len() >= KEEP {
        lines.pop_front();
    }
    lines.push_back(format!("{}  {kind}{text}", com::chrono::Local::now().format("%H:%M:%S")));
}

/// A line from the server itself about a bot (a fill), kept with the bot's own lines.
pub fn note(id: u32, text: &str) {
    keep(&format!("[bot {id}] {text}"), 0);
}

/// The runtime's log hook.
///
/// # Safety
/// `line` must be a NUL-terminated string.
pub unsafe extern "C" fn collect(_ctx: *mut c_void, level: c_int, line: *const c_char) {
    if line.is_null() {
        return;
    }
    let line = CStr::from_ptr(line).to_string_lossy();
    if level == WARNING || level == ERROR {
        eprintln!("{line}");
    } else {
        println!("{line}");
    }
    keep(&line, level);
}

/// A bot's recent lines, oldest first.
pub fn of(id: u32) -> Vec<String> {
    store().get(&id).map(|l| l.iter().cloned().collect()).unwrap_or_default()
}

pub fn forget(id: u32) {
    store().remove(&id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_kept_per_bot_and_bounded() {
        for i in 0..KEEP + 10 {
            keep(&format!("[bot 901] line {i}"), 0);
        }
        keep("[bot 902] careful", WARNING);
        keep("not from a bot", 0);
        let first = of(901);
        assert_eq!(first.len(), KEEP);
        assert!(first[0].ends_with("line 10"), "{}", first[0]);
        assert!(of(902)[0].ends_with("warning: careful"));
        forget(901);
        assert!(of(901).is_empty() && of(902).len() == 1);
    }
}
