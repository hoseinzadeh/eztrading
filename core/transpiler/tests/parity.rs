//! Studio and the compiled engine must agree. Each example in tests/parity is run twice on
//! the same prices: once in Studio's simulator and once compiled to C++, built against the
//! runtime in package/, loaded as a plugin and stepped one bar at a time by the test
//! scheduler (package/test/step_scheduler.cpp). The printed lines must match exactly.
//!
//! AI calls are answered by local stand-ins (scripted answers, a recording and its replay),
//! never by a real provider: no keys and no network.
//!
//! The test needs a C++20 compiler (`g++`, or `$CXX`). Without one it is skipped with a note.

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use ezt_inference::engine::{AskFn, EngineBridge};
use ezt_inference::runtime::{AiCall, Recording, Replay, Scripted};
use ezt_inference::{AiError, Inference, Prompt};
use studio::sim::{backtest_with_ai, market_from_closes, Config};

const BAR_SECS: f64 = 86_400.0;
const WARNING: c_int = 1;
const ERROR: c_int = 2;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn cxx() -> String {
    std::env::var("CXX").unwrap_or_else(|_| "g++".into())
}

/// Directory with the runtime objects, built once per test run. None when no compiler is found.
fn runtime() -> Option<&'static (PathBuf, Vec<PathBuf>)> {
    static RT: OnceLock<Option<(PathBuf, Vec<PathBuf>)>> = OnceLock::new();
    RT.get_or_init(|| {
        if Command::new(cxx()).arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) {
            eprintln!("note: no C++ compiler ({}) found, so the Studio/engine parity tests are skipped", cxx());
            return None;
        }
        let root = root();
        let dir = std::env::temp_dir().join(format!("ezt-parity-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // package/libs/std.cpp and std.h are generated (and git-ignored): the compiler writes
        // them when it first compiles a strategy that uses the standard library.
        let warmup = dir.join("std-warmup");
        std::fs::create_dir_all(&warmup).unwrap();
        std::fs::copy(root.join("tests/parity/language.sm"), warmup.join("language.sm")).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_compile")).current_dir(&warmup).arg("-I").arg(root.join("package/libs")).arg("language.sm").output().unwrap();
        assert!(root.join("package/libs/std.cpp").exists(), "the SML compiler did not generate the standard library:\n{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let sources = [
            "package/common/account.cpp",
            "package/common/contents.cpp",
            "package/common/eztrading.cpp",
            "package/common/json.cpp",
            "package/common/sml.cpp",
            "package/libs/std.cpp",
            "package/test/step_scheduler.cpp",
        ];
        let mut objects = vec![];
        for src in sources {
            let obj = dir.join(Path::new(src).file_stem().unwrap()).with_extension("o");
            let out = Command::new(cxx())
                .args(["-std=c++20", "-O1", "-fPIC", "-pthread", "-c"])
                .arg("-I").arg(root.join("package/inc"))
                .arg("-I").arg(root.join("package/libs"))
                .arg(root.join(src))
                .arg("-o").arg(&obj)
                .output()
                .unwrap();
            assert!(out.status.success(), "{src} does not build:\n{}", String::from_utf8_lossy(&out.stderr));
            objects.push(obj);
        }
        Some((dir, objects))
    })
    .as_ref()
}

/// Compile `tests/parity/<name>.sm` and link it with the runtime into a plugin.
fn plugin(name: &str) -> Option<PathBuf> {
    let (dir, objects) = runtime()?;
    static BUILT: OnceLock<Mutex<std::collections::BTreeMap<String, PathBuf>>> = OnceLock::new();
    let built = BUILT.get_or_init(Default::default);
    let mut built = built.lock().unwrap();
    if let Some(p) = built.get(name) {
        return Some(p.clone());
    }
    let root = root();
    let work = dir.join(name);
    std::fs::create_dir_all(&work).unwrap();
    std::fs::copy(root.join(format!("tests/parity/{name}.sm")), work.join(format!("{name}.sm"))).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_compile"))
        .current_dir(&work)
        .arg("-I")
        .arg(root.join("package/libs"))
        .arg(format!("{name}.sm"))
        .output()
        .unwrap();
    assert!(out.status.success() && work.join(format!("{name}.cpp")).exists(), "the SML compiler rejected {name}.sm:\n{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let so = work.join(format!("{name}.so"));
    let out = Command::new(cxx())
        .args(["-std=c++20", "-O1", "-fPIC", "-shared", "-pthread"])
        .arg("-I").arg(root.join("package/inc"))
        .arg("-I").arg(&work)
        .arg(work.join(format!("{name}.cpp")))
        .args(objects)
        .arg("-o").arg(&so)
        .output()
        .unwrap();
    assert!(out.status.success(), "the C++ for {name}.sm does not build:\n{}", String::from_utf8_lossy(&out.stderr));
    built.insert(name.into(), so.clone());
    Some(so)
}

/// What the engine printed, with Studio's "bar N: " prefix on ordinary lines.
#[derive(Default)]
struct Output {
    bar: AtomicUsize,
    logs: Mutex<Vec<String>>,
    warnings: Mutex<Vec<String>>,
    errors: Mutex<Vec<String>>,
}

unsafe extern "C" fn on_log(ctx: *mut c_void, level: c_int, line: *const c_char) {
    let out = &*(ctx as *const Output);
    let line = CStr::from_ptr(line).to_string_lossy().into_owned();
    match level {
        WARNING => out.warnings.lock().unwrap().push(line),
        ERROR => out.errors.lock().unwrap().push(line),
        _ => out.logs.lock().unwrap().push(format!("bar {}: {line}", out.bar.load(Ordering::SeqCst))),
    }
}

enum Ai {
    /// No inference hook at all: every call falls back.
    None,
    Some(Box<dyn Inference>),
}

struct Engine {
    logs: Vec<String>,
    warnings: Vec<String>,
    errors: Vec<String>,
    /// Why the run stopped, as the job server reads it (`ezt_run_failure`); None while it runs.
    failure: Option<String>,
}

/// Run a plugin on the closes, one bar at a time.
fn run_engine(so: &Path, machine: &str, closes: &[f64], ai: Ai, stopped: bool) -> Engine {
    // Each run gets its own copy of the plugin, so the runtime's globals (prices, bars,
    // hooks) start empty. The library is never closed: its process threads stay parked.
    static RUN: AtomicU64 = AtomicU64::new(1);
    let run = RUN.fetch_add(1, Ordering::SeqCst);
    let copy = so.with_file_name(format!("run{run}.so"));
    std::fs::copy(so, &copy).unwrap();
    let lib = Box::leak(Box::new(dlopen::raw::Library::open(&copy).expect("the plugin loads")));
    let out: &'static Output = Box::leak(Box::default());
    unsafe {
        let set_log: unsafe extern "C" fn(unsafe extern "C" fn(*mut c_void, c_int, *const c_char), *mut c_void) = lib.symbol("ezt_set_log").unwrap();
        set_log(on_log, out as *const Output as *mut c_void);
        let set_bar_secs: unsafe extern "C" fn(f64) = lib.symbol("ezt_set_bar_seconds").unwrap();
        set_bar_secs(BAR_SECS);
        let set_stopped: unsafe extern "C" fn(c_int) = lib.symbol("ezt_ai_set_stopped").unwrap();
        set_stopped(stopped as c_int);
        if let Ai::Some(inner) = ai {
            let bridge: &'static EngineBridge = Box::leak(EngineBridge::new(inner));
            let set_inference: unsafe extern "C" fn(AskFn, *mut c_void) = lib.symbol("ezt_set_inference").unwrap();
            set_inference(EngineBridge::ask, bridge.ctx());
        }
        let set_ticker: unsafe extern "C" fn(*const c_char, i64, f32, f32, f32, f32, c_int) = lib.symbol("ezt_set_ticker").unwrap();
        let step_new: unsafe extern "C" fn() -> *mut c_void = lib.symbol("ezt_step_new").unwrap();
        let step_bar: unsafe extern "C" fn(*mut c_void) = lib.symbol("ezt_step_bar").unwrap();
        let launch: unsafe extern "C" fn(u32, *mut c_void, *const c_char, *mut c_char) -> *mut c_void = lib.symbol("launch").unwrap();

        let sym = CString::new("TEST").unwrap();
        let bars = studio::market::bars_from_closes(closes, BAR_SECS);
        let run_failure: unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> usize = lib.symbol("ezt_run_failure").unwrap();
        let sch = step_new();
        let mut machine_ptr = std::ptr::null_mut();
        for (i, b) in bars.iter().enumerate() {
            out.bar.store(i, Ordering::SeqCst);
            let ts = (i as f64 * BAR_SECS) as i64;
            set_ticker(sym.as_ptr(), ts, b.open as f32, b.high as f32, b.low as f32, b.close as f32, b.volume as c_int);
            if i == 0 {
                let name = CString::new(machine).unwrap();
                machine_ptr = launch(run as u32, sch, name.as_ptr(), std::ptr::null_mut());
                assert!(!machine_ptr.is_null(), "the plugin has no machine {machine}");
            }
            step_bar(sch);
        }
        let mut buf = vec![0 as c_char; 512];
        let n = run_failure(machine_ptr, buf.as_mut_ptr(), buf.len());
        let failure = (n > 0).then(|| CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned());
        let take = |m: &Mutex<Vec<String>>| std::mem::take(&mut *m.lock().unwrap());
        Engine { logs: take(&out.logs), warnings: take(&out.warnings), errors: take(&out.errors), failure }
    }
}

fn studio_run(name: &str, closes: &[f64], ai: Option<Box<dyn Inference>>) -> Result<studio::sim::Backtest, studio::sim::SimError> {
    let src = std::fs::read_to_string(root().join(format!("tests/parity/{name}.sm"))).unwrap();
    let strat = studio::model::parse(&src).unwrap_or_else(|e| panic!("Studio rejects {name}.sm: {e:?}"));
    backtest_with_ai(&strat, &market_from_closes("TEST", closes, BAR_SECS), &Config::default(), ai)
}

/// Studio's AI fallback notes, which the engine logs as warnings.
fn ai_notes(warnings: &[String]) -> Vec<String> {
    warnings.iter().filter(|w| w.starts_with("AI: ")).cloned().collect()
}

fn assert_same(what: &str, studio: &[String], engine: &[String]) {
    if studio != engine {
        let n = studio.len().max(engine.len());
        let mut diff = String::new();
        for i in 0..n {
            let (s, e) = (studio.get(i).map(String::as_str).unwrap_or("<none>"), engine.get(i).map(String::as_str).unwrap_or("<none>"));
            diff += &format!("{} studio: {s}\n  engine: {e}\n", if s == e { " " } else { "!" });
        }
        panic!("{what}: Studio and the engine differ\n{diff}");
    }
}

/// A wavy price series long enough for every indicator (RSI and ATR need 15 bars).
fn wave() -> Vec<f64> {
    [100.0, 101.5, 103.25, 102.0, 104.75, 106.0, 105.5, 103.0, 104.0, 107.25, 108.5, 106.75, 105.0, 103.5, 104.25, 106.5, 109.0, 110.25, 108.0, 107.5, 104.0, 102.75, 105.0, 106.25]
        .to_vec()
}

#[test]
fn language_matches() {
    let Some(so) = plugin("language") else { return };
    let closes = [100.0, 102.5, 101.0, 104.0];
    let studio = studio_run("language", &closes, None).unwrap();
    let engine = run_engine(&so, "language::Language", &closes, Ai::None, false);
    assert!(engine.errors.is_empty(), "{:?}", engine.errors);
    assert!(!studio.logs.is_empty());
    assert_same("language.sm", &studio.logs, &engine.logs);
}

#[test]
fn indicators_match() {
    let Some(so) = plugin("indicators") else { return };
    let closes = wave();
    let studio = studio_run("indicators", &closes, None).unwrap();
    let engine = run_engine(&so, "indicators::Indicators", &closes, Ai::None, false);
    assert!(engine.errors.is_empty(), "{:?}", engine.errors);
    assert!(studio.logs.iter().any(|l| l.contains("fast above slow") || l.contains("fast below slow")), "the example should cross: {:?}", studio.logs);
    assert_same("indicators.sm", &studio.logs, &engine.logs);
}

fn script() -> Scripted {
    Scripted {
        rules: vec![
            ("Mood for".into(), "Buy.".into()),
            ("confidence".into(), "I'd say 0.8".into()),
            ("is it up?".into(), "Yes, it is".into()),
            ("levels".into(), "{\"stop\": 95.5, \"target\": \"110\"}".into()),
            ("say something".into(), "  steady  ".into()),
        ],
        asked: vec![],
    }
}

#[test]
fn ai_answers_match() {
    let Some(so) = plugin("ai") else { return };
    let closes = [100.0, 101.0, 99.5];
    let studio = studio_run("ai", &closes, Some(Box::new(script()))).unwrap();
    let engine = run_engine(&so, "ai::AiCalls", &closes, Ai::Some(Box::new(script())), false);
    assert!(engine.errors.is_empty(), "{:?}", engine.errors);
    assert_same("ai.sm (answered)", &studio.logs, &engine.logs);
    assert_same("ai.sm warnings (answered)", &ai_notes(&studio.warnings), &engine.warnings);
}

#[test]
fn ai_falls_back_when_off() {
    let Some(so) = plugin("ai") else { return };
    let closes = [100.0, 101.0];
    // backtests use the fallback by default: Studio without AI, the engine without a hook
    let studio = studio_run("ai", &closes, None).unwrap();
    let engine = run_engine(&so, "ai::AiCalls", &closes, Ai::None, false);
    assert_same("ai.sm (off)", &studio.logs, &engine.logs);
    assert_same("ai.sm warnings (off)", &ai_notes(&studio.warnings), &engine.warnings);
    assert!(engine.warnings.iter().any(|w| w.contains("AI calls are off in this run")), "{:?}", engine.warnings);
}

/// Studio's side of the kill switch: every call is refused as stopped.
struct Stopped;
impl Inference for Stopped {
    fn ask(&mut self, _: &str, _: &Prompt) -> Result<String, AiError> {
        Err(AiError::Stopped)
    }
}

/// Counts the calls that reach it; the kill switch must keep them all away.
struct Counting(Arc<AtomicUsize>);
impl Inference for Counting {
    fn ask(&mut self, _: &str, _: &Prompt) -> Result<String, AiError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok("buy".into())
    }
}

#[test]
fn kill_switch_stops_every_call() {
    let Some(so) = plugin("ai") else { return };
    let closes = [100.0, 101.0];
    let calls = Arc::new(AtomicUsize::new(0));
    let studio = studio_run("ai", &closes, Some(Box::new(Stopped))).unwrap();
    let engine = run_engine(&so, "ai::AiCalls", &closes, Ai::Some(Box::new(Counting(calls.clone()))), true);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no call may reach the provider while the kill switch is on");
    assert_same("ai.sm (kill switch)", &studio.logs, &engine.logs);
    assert_same("ai.sm warnings (kill switch)", &ai_notes(&studio.warnings), &engine.warnings);
    assert!(engine.warnings.iter().any(|w| w.contains("the kill switch is on")), "{:?}", engine.warnings);
}

#[test]
fn recorded_answers_replay_after_a_restart() {
    let Some(so) = plugin("ai") else { return };
    let closes = [100.0, 101.0, 99.5];
    let log: Arc<Mutex<Vec<AiCall>>> = Arc::default();
    let sink = log.clone();
    let first = run_engine(&so, "ai::AiCalls", &closes, Ai::Some(Box::new(Recording { inner: script(), sink: Box::new(move |c| sink.lock().unwrap().push(c)) })), false);
    let recorded: VecDeque<AiCall> = log.lock().unwrap().clone().into();
    assert!(!recorded.is_empty());
    // the restarted run answers from the log; anything past it would fall back
    let calls = Arc::new(AtomicUsize::new(0));
    let again = run_engine(&so, "ai::AiCalls", &closes, Ai::Some(Box::new(Replay { recorded, then: Counting(calls.clone()) })), false);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "a replay must not call the provider again");
    assert_same("ai.sm (replay)", &first.logs, &again.logs);
}

#[test]
fn errors_stop_the_whole_run_with_the_same_message() {
    let Some(so) = plugin("errors") else { return };
    let closes = [100.0, 101.0, 102.0];
    let err = studio_run("errors", &closes, None).expect_err("Studio stops the run");
    assert_eq!(err.bar, Some(1));
    let engine = run_engine(&so, "errors::Errors", &closes, Ai::None, false);
    // p fails on bar 1, before q wakes, so nothing is printed from bar 1 on (Studio stops there)
    assert_eq!(engine.logs, vec!["bar 0: before".to_string(), "bar 0: q 0".to_string()]);
    assert_eq!(engine.errors.len(), 1, "{:?}", engine.errors);
    assert!(engine.errors[0].contains(&err.message), "Studio: {}\nengine: {}", err.message, engine.errors[0]);
    assert_eq!(engine.failure.as_deref(), Some(err.message.as_str()), "the job server sees why the run stopped");
}

#[test]
fn a_healthy_run_has_no_failure() {
    let Some(so) = plugin("language") else { return };
    let engine = run_engine(&so, "language::Language", &[100.0, 101.0], Ai::None, false);
    assert_eq!(engine.failure, None);
}
