//! Backtest results kept for a while, so that an app can read all of a long run page by page.
//!
//! They are files in the person's own workspace, `.runs/<id>.json`, so nobody else's session can
//! read them. How many are kept, how long and how much they may take are settings (Limits).
//! Runs over a limit are removed when the next one is kept or read, and when Studio starts.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const DIR: &str = ".runs";
/// Characters of an id: 12 random bytes in hex.
const ID_LEN: usize = 24;
/// About how much text one page holds. A page always has at least one item.
const PAGE_BYTES: usize = 100_000;
pub const MAX_ITEMS: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// 0 keeps none.
    pub runs: usize,
    pub bytes: u64,
    pub age: Duration,
}

pub struct Runs {
    dir: PathBuf,
    limits: Limits,
}

struct Kept {
    path: PathBuf,
    bytes: u64,
    at: SystemTime,
}

impl Runs {
    pub fn in_workspace(workspace: &Path, limits: Limits) -> Self {
        Runs { dir: workspace.join(DIR), limits }
    }

    /// Keeps a run, an object of lists, and gives its id. The oldest ones make room for it.
    pub fn keep(&self, run: &Value) -> Result<String, String> {
        if self.limits.runs == 0 {
            return Err("Studio's Settings say to keep no runs (Limits)".into());
        }
        let text = run.to_string();
        if text.len() as u64 > self.limits.bytes {
            return Err(format!("this run takes {:.1} MiB, more than the {:.1} MiB allowed for kept runs in Studio's Settings (Limits)", mib(text.len() as u64), mib(self.limits.bytes)));
        }
        let id = crate::accounts::random(ID_LEN / 2)?;
        crate::settings::create_private_dir(&self.dir)
            .and_then(|()| std::fs::write(self.dir.join(".gitignore"), "# Kept backtest results.\n*\n"))
            .and_then(|()| crate::settings::write_private(&self.path(&id), &text, true))
            .map_err(|e| format!("cannot keep the run: {e}"))?;
        self.tidy(Some(&self.path(&id)));
        Ok(id)
    }

    /// One page of a list of a run: at most `count` items from number `from` (the first is 0).
    pub fn page(&self, id: &str, part: &str, from: usize, count: usize) -> Result<Value, String> {
        self.tidy(None);
        let gone = || format!("there is no run `{id}`: runs are kept for {} and then removed, the oldest first if there are too many. Run the backtest again.", crate::ast::show_duration(self.limits.age.as_secs_f64()));
        if id.len() != ID_LEN || !id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return Err(gone());
        }
        let text = match std::fs::read_to_string(self.path(id)) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(gone()),
            Err(e) => return Err(format!("cannot read the run: {e}")),
        };
        let run: Value = serde_json::from_str(&text).map_err(|e| format!("cannot read the run: {e}"))?;
        let all = run[part].as_array().ok_or_else(|| format!("a run has no `{part}`"))?;
        let (mut items, mut bytes) = (vec![], 0);
        for item in all.iter().skip(from).take(count.clamp(1, MAX_ITEMS)) {
            bytes += item.to_string().len();
            if bytes > PAGE_BYTES && !items.is_empty() {
                break;
            }
            items.push(item);
        }
        let next = from.saturating_add(items.len());
        Ok(json!({ "run": id, "part": part, "total": all.len(), "from": from, "items": items, "next": (next < all.len()).then_some(next) }))
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// Removes the runs that are too old, too many or too large together; never `keep`.
    pub fn tidy(&self, keep: Option<&Path>) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        let mut kept: Vec<Kept> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| e.metadata().ok().and_then(|m| Some(Kept { path: e.path(), bytes: m.len(), at: m.modified().ok()? })))
            .collect();
        // The newest first.
        kept.sort_by_key(|k| (Some(k.path.as_path()) != keep, std::cmp::Reverse(k.at)));
        let now = SystemTime::now();
        let mut bytes = 0;
        for (i, k) in kept.iter().enumerate() {
            bytes += k.bytes;
            let old = now.duration_since(k.at).is_ok_and(|age| age > self.limits.age);
            if Some(k.path.as_path()) != keep && (old || i >= self.limits.runs || bytes > self.limits.bytes) {
                let _ = std::fs::remove_file(&k.path);
            }
        }
    }
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn numbers(n: usize) -> Value {
        json!({ "log": (0..n).map(|i| format!("line {i}")).collect::<Vec<_>>() })
    }

    #[test]
    fn every_item_of_a_run_is_on_some_page() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::in_workspace(dir.path(), Limits { runs: 5, bytes: 1 << 20, age: HOUR });
        let id = runs.keep(&numbers(2_345)).unwrap();
        let (mut at, mut seen) = (Some(0), vec![]);
        while let Some(from) = at {
            let p = runs.page(&id, "log", from as usize, 500).unwrap();
            assert_eq!(p["total"], 2_345);
            seen.extend(p["items"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()));
            at = p["next"].as_u64();
        }
        assert_eq!(seen, (0..2_345).map(|i| format!("line {i}")).collect::<Vec<_>>());
        assert_eq!(runs.page(&id, "log", 9_999, 10).unwrap()["items"], json!([]));
        assert!(runs.page(&id, "trades", 0, 10).unwrap_err().contains("no `trades`"));

        // A page of long lines ends early and says where to go on.
        let id = runs.keep(&json!({ "log": vec!["x".repeat(60_000); 3] })).unwrap();
        let p = runs.page(&id, "log", 0, 100).unwrap();
        assert_eq!((p["items"].as_array().unwrap().len(), &p["next"]), (1, &json!(1)));
    }

    #[test]
    fn runs_expire_and_make_room() {
        let dir = tempfile::tempdir().unwrap();
        let with = |runs, bytes, age| Runs::in_workspace(dir.path(), Limits { runs, bytes, age });
        let files = || std::fs::read_dir(dir.path().join(DIR)).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "json")).count();
        let runs = with(2, 1 << 20, HOUR);
        let ids: Vec<String> = (0..3).map(|_| {
            std::thread::sleep(Duration::from_millis(15));
            runs.keep(&numbers(10)).unwrap()
        }).collect();
        assert!(runs.page(&ids[0], "log", 0, 1).unwrap_err().contains("kept for 1 hour"));
        assert!(runs.page(&ids[1], "log", 0, 1).is_ok() && runs.page(&ids[2], "log", 0, 1).is_ok());

        // All of them together have a size limit, and so does one.
        let size = std::fs::metadata(runs.path(&ids[2])).unwrap().len();
        let small = with(9, size + size / 2, HOUR);
        let newest = small.keep(&numbers(10)).unwrap();
        assert_eq!(files(), 1);
        assert!(small.keep(&numbers(1_000)).unwrap_err().contains("MiB allowed"));
        assert!(small.page(&newest, "log", 0, 1).is_ok());

        std::thread::sleep(Duration::from_millis(15));
        assert!(with(9, 1 << 20, Duration::from_millis(5)).page(&newest, "log", 0, 1).is_err());
        assert_eq!(files(), 0);
        assert!(with(0, 1 << 20, HOUR).keep(&numbers(1)).is_err());
    }

    #[test]
    fn an_id_is_not_a_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.json"), "{\"log\":[\"no\"]}").unwrap();
        let runs = Runs::in_workspace(dir.path(), Limits { runs: 5, bytes: 1 << 20, age: HOUR });
        runs.keep(&numbers(1)).unwrap();
        for id in ["../secret", "", "/etc/passwd", "../../../../../../secret", "ABCDEFABCDEFABCDEFABCDEF"] {
            assert!(runs.page(id, "log", 0, 1).unwrap_err().contains("there is no run"), "{id}");
        }
    }
}
