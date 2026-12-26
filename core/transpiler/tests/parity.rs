//! Studio and the compiled engine must agree. Each example in tests/parity is run twice on
//! the same prices: once in Studio's simulator and once compiled to C++, built against the
//! runtime in package/, loaded as a plugin and stepped one bar at a time by the test
//! scheduler (package/test/step_scheduler.cpp). The printed lines must match exactly.
//!
//! AI calls are answered by local stand-ins (scripted answers, a recording and its replay),
//! never by a real provider: no keys and no network.
//!
//! The test needs a C++20 compiler (`g++`, or `$CXX`). Without one it is skipped with a note.
//! The runtime and the strategies are built in parallel, and the objects and plugins are kept
//! in target/tmp/parity between runs (keyed by a hash of their sources, the headers, the flags
//! and the compiler's version), so a run where nothing changed builds nothing.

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

/// The strategies in tests/parity. They are all built together, before the first test runs.
const STRATEGIES: [&str; 14] = ["on_enter", "same_bar", "session", "end_of_day", "division", "bars_back", "language", "indicators", "ai", "errors", "trend_rider", "per_run", "snapshot", "snapshot_static"];

/// Where a strategy's source lives: tests/parity, or examples/ for a shipped example.
fn source(name: &str) -> PathBuf {
    let root = root();
    let test = root.join(format!("tests/parity/{name}.sm"));
    if test.exists() { test } else { root.join(format!("examples/{name}.sm")) }
}

/// The runtime sources each plugin is linked with.
const RUNTIME: [&str; 7] = [
    "package/common/account.cpp",
    "package/common/contents.cpp",
    "package/common/eztrading.cpp",
    "package/common/json.cpp",
    "package/common/sml.cpp",
    "package/libs/std.cpp",
    "package/test/step_scheduler.cpp",
];

const CXXFLAGS: [&str; 5] = ["-std=c++20", "-O1", "-fPIC", "-pthread", "-c"];

/// A stable hash (FNV-1a), so cache keys stay the same between runs and Rust versions.
#[derive(Clone, Copy)]
struct Key(u64);
impl Key {
    fn new() -> Self {
        Key(0xcbf2_9ce4_8422_2325)
    }
    fn add(mut self, bytes: &[u8]) -> Self {
        for b in bytes.iter().chain(&[0xff]) {
            self.0 = (self.0 ^ *b as u64).wrapping_mul(0x100_0000_01b3);
        }
        self
    }
    /// A file's name and contents (not its folder, which differs between runs).
    fn file(self, path: &Path) -> Self {
        self.add(path.file_name().unwrap_or_default().to_string_lossy().as_bytes()).add(&std::fs::read(path).unwrap_or_default())
    }
    fn hex(self) -> String {
        format!("{:016x}", self.0)
    }
}

/// Run a command and panic with its output if it fails.
fn run(cmd: &mut Command, what: &str) {
    let out = cmd.output().unwrap_or_else(|e| panic!("{what}: {e}"));
    assert!(out.status.success(), "{what}:\n{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}

/// Compile a C++ file to `obj` unless the cache already has it. Writes go to a temporary name
/// first, so an interrupted build never leaves a broken object behind.
fn cxx_object(src: &Path, obj: &Path, includes: &[&Path]) {
    if obj.exists() {
        return;
    }
    let tmp = obj.with_extension(format!("tmp{}", std::process::id()));
    let mut cmd = Command::new(cxx());
    cmd.args(CXXFLAGS);
    for i in includes {
        cmd.arg("-I").arg(i);
    }
    run(cmd.arg(src).arg("-o").arg(&tmp), &format!("{} does not build", src.display()));
    std::fs::rename(&tmp, obj).unwrap();
}

/// Build every plugin once per test run, reusing what earlier runs built.
///
/// The SML compiler runs first, one strategy at a time, because it (re)writes the generated
/// standard library in package/libs. Then the runtime and the strategies are compiled with
/// C++ in parallel and linked. Objects and plugins are kept under target/tmp, keyed by a hash
/// of their sources and headers, the flags and the compiler's version, so a run where nothing
/// changed only checks the hashes.
fn plugins() -> Option<&'static std::collections::BTreeMap<String, PathBuf>> {
    static BUILT: OnceLock<Option<std::collections::BTreeMap<String, PathBuf>>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let version = match Command::new(cxx()).arg("--version").output() {
                Ok(o) if o.status.success() => o.stdout,
                _ => {
                    eprintln!("note: no C++ compiler ({}) found, so the Studio/engine parity tests are skipped", cxx());
                    return None;
                }
            };
            let root = root();
            let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("parity");
            let (inc, libs) = (root.join("package/inc"), root.join("package/libs"));

            // 1. SML to C++, in a scratch folder per strategy (fast; generates package/libs/std.*)
            let gen = cache.join(format!("gen-{}", std::process::id()));
            for name in STRATEGIES {
                let work = gen.join(name);
                std::fs::create_dir_all(&work).unwrap();
                std::fs::copy(source(name), work.join(format!("{name}.sm"))).unwrap();
                run(Command::new(env!("CARGO_BIN_EXE_compile")).current_dir(&work).arg("-I").arg(&libs).arg(format!("{name}.sm")), &format!("the SML compiler rejected {name}.sm"));
                assert!(work.join(format!("{name}.cpp")).exists(), "the SML compiler wrote no C++ for {name}.sm");
            }
            assert!(libs.join("std.cpp").exists(), "the SML compiler did not generate the standard library");

            // 2. cache keys: every header the runtime and the generated code can include
            let mut headers = Key::new().add(&version).add(CXXFLAGS.join(" ").as_bytes());
            let mut names: Vec<PathBuf> = std::fs::read_dir(&inc).unwrap().map(|e| e.unwrap().path()).collect();
            names.push(libs.join("std.h"));
            names.sort();
            for h in &names {
                headers = headers.file(h);
            }
            let objects = cache.join("objects");
            let plugins = cache.join("plugins");
            std::fs::create_dir_all(&objects).unwrap();
            std::fs::create_dir_all(&plugins).unwrap();
            let runtime: Vec<(PathBuf, PathBuf)> = RUNTIME
                .iter()
                .map(|src| {
                    let src = root.join(src);
                    let stem = src.file_stem().unwrap().to_string_lossy().into_owned();
                    let obj = objects.join(format!("{stem}-{}.o", headers.file(&src).hex()));
                    (src, obj)
                })
                .collect();
            let runtime_key = runtime.iter().fold(headers, |k, (_, o)| k.add(o.to_string_lossy().as_bytes()));
            let strategies: Vec<(String, PathBuf, PathBuf, PathBuf)> = STRATEGIES
                .iter()
                .map(|name| {
                    let work = gen.join(name);
                    let cpp = work.join(format!("{name}.cpp"));
                    let key = headers.file(&cpp).file(&work.join(format!("{name}.h"))).hex();
                    (name.to_string(), work, objects.join(format!("{name}-{key}.o")), plugins.join(format!("{name}-{}.so", runtime_key.file(&cpp).hex())))
                })
                .collect();

            // 3. C++: runtime and strategies compile in parallel, then each plugin links
            std::thread::scope(|s| {
                let (inc, libs) = (&inc, &libs);
                for (src, obj) in &runtime {
                    s.spawn(move || cxx_object(src, obj, &[inc, libs]));
                }
                for (name, work, obj, _) in &strategies {
                    s.spawn(move || cxx_object(&work.join(format!("{name}.cpp")), obj, &[inc, work]));
                }
            });
            let mut built = std::collections::BTreeMap::new();
            std::thread::scope(|s| {
                let handles: Vec<_> = strategies
                    .iter()
                    .map(|(name, _, obj, so)| {
                        let runtime = &runtime;
                        s.spawn(move || {
                            if !so.exists() {
                                let tmp = so.with_extension(format!("tmp{}", std::process::id()));
                                let mut cmd = Command::new(cxx());
                                cmd.args(["-shared", "-pthread"]).arg(obj).args(runtime.iter().map(|(_, o)| o)).arg("-o").arg(&tmp);
                                run(&mut cmd, &format!("the plugin for {name}.sm does not link"));
                                std::fs::rename(&tmp, so).unwrap();
                            }
                            (name.clone(), so.clone())
                        })
                    })
                    .collect();
                for h in handles {
                    let (name, so) = h.join().unwrap();
                    built.insert(name, so);
                }
            });
            let _ = std::fs::remove_dir_all(&gen);
            // drop what no build has used for a day (older sources), so the cache stays small
            let keep: Vec<&PathBuf> = runtime.iter().map(|(_, o)| o).chain(strategies.iter().flat_map(|(_, _, o, so)| [o, so])).collect();
            for dir in [&objects, &plugins] {
                for entry in std::fs::read_dir(dir).unwrap().flatten() {
                    let old = entry.metadata().and_then(|m| m.modified()).map(|t| t.elapsed().map(|e| e.as_secs() > 86_400).unwrap_or(false)).unwrap_or(false);
                    if old && !keep.contains(&&entry.path()) {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
            Some(built)
        })
        .as_ref()
}

/// The plugin built from `tests/parity/<name>.sm` (or `examples/<name>.sm`). None when no C++ compiler is found.
fn plugin(name: &str) -> Option<PathBuf> {
    Some(plugins()?.get(name).unwrap_or_else(|| panic!("{name} is not in STRATEGIES")).clone())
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
    run_engine_with(so, machine, closes, ai, stopped, None)
}

/// `run_engine`, with the machine's parameters as JSON (None: every default).
fn run_engine_with(so: &Path, machine: &str, closes: &[f64], ai: Ai, stopped: bool, params: Option<&str>) -> Engine {
    let bars: Vec<_> = studio::market::bars_from_closes(closes, BAR_SECS).into_iter().enumerate().map(|(i, b)| ((i as f64 * BAR_SECS) as i64, b)).collect();
    run_engine_on(so, machine, &bars, BAR_SECS, None, ai, stopped, params)
}

/// `run_engine_with`, on whole bars that start at the given Unix times, with a trading calendar.
#[allow(clippy::too_many_arguments)]
fn run_engine_on(so: &Path, machine: &str, bars: &[(i64, studio::market::Bar)], bar_secs: f64, calendar: Option<&str>, ai: Ai, stopped: bool, params: Option<&str>) -> Engine {
    // Each run gets its own copy of the plugin, so the runtime's globals (prices, bars,
    // hooks) start empty. The library is never closed: its process threads stay parked.
    static RUN: AtomicU64 = AtomicU64::new(1);
    let run = RUN.fetch_add(1, Ordering::SeqCst);
    let copies = std::env::temp_dir().join(format!("ezt-parity-{}", std::process::id()));
    std::fs::create_dir_all(&copies).unwrap();
    let copy = copies.join(format!("run{run}.so"));
    std::fs::copy(so, &copy).unwrap();
    let lib = Box::leak(Box::new(dlopen::raw::Library::open(&copy).expect("the plugin loads")));
    let out: &'static Output = Box::leak(Box::default());
    unsafe {
        let set_log: unsafe extern "C" fn(unsafe extern "C" fn(*mut c_void, c_int, *const c_char), *mut c_void) = lib.symbol("ezt_set_log").unwrap();
        set_log(on_log, out as *const Output as *mut c_void);
        let set_bar_secs: unsafe extern "C" fn(f64) = lib.symbol("ezt_set_bar_seconds").unwrap();
        set_bar_secs(bar_secs);
        if let Some(days) = calendar {
            let set_calendar: unsafe extern "C" fn(*const c_char) = lib.symbol("ezt_set_calendar").unwrap();
            set_calendar(CString::new(days).unwrap().as_ptr());
        }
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
        let run_failure: unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> usize = lib.symbol("ezt_run_failure").unwrap();
        let sch = step_new();
        let mut machine_ptr = std::ptr::null_mut();
        for (i, (ts, b)) in bars.iter().enumerate() {
            out.bar.store(i, Ordering::SeqCst);
            set_ticker(sym.as_ptr(), *ts, b.open as f32, b.high as f32, b.low as f32, b.close as f32, b.volume as c_int);
            if i == 0 {
                let name = CString::new(machine).unwrap();
                let params = params.map(|p| CString::new(p).unwrap());
                let params_ptr = params.as_ref().map_or(std::ptr::null_mut(), |p| p.as_ptr() as *mut c_char);
                machine_ptr = launch(run as u32, sch, name.as_ptr(), params_ptr);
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
    let src = std::fs::read_to_string(source(name)).unwrap();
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

/// A market in New York around a holiday, a half day and the change to summer time.
fn exchange() -> ezt_data::Calendar {
    let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
    ezt_data::Calendar { name: "exchange".into(), time_zone: "America/New_York".into(), hours: list(&["Mon-Fri 09:30-16:00"]), closed: list(&["2025-11-27"]), special: list(&["2025-11-28 09:30-13:00"]) }
}

/// A machine's `equities` for the engine, which takes a list as comma-separated text in a
/// hex-encoded value.
fn equities(machine: &str) -> String {
    let hex: String = "TEST".bytes().map(|b| format!("{b:02x}")).collect();
    format!(r#"{{"name": "{machine}", "params": [{{"id": "equities", "name": "Equities", "value": {{"size": 4, "data": "{hex}"}}}}]}}"#)
}

/// One strategy in Studio and in the engine on bars at these times. With `params`, both trade TEST.
fn both_on(name: &str, machine: &str, times: &[&str], bar_secs: f64, params: Option<&str>) -> Option<(studio::sim::Backtest, Engine)> {
    let so = plugin(name)?;
    let closes: Vec<f64> = (0..times.len()).map(|i| 100.0 + i as f64).collect();
    let bars: Vec<_> = studio::market::bars_from_closes(&closes, bar_secs)
        .into_iter()
        .zip(times)
        .map(|(b, t)| {
            let (at, label) = studio::market::parse_time(t).unwrap();
            (at, studio::market::Bar { label, ..b })
        })
        .collect();
    let market = studio::market::Market::single("TEST", bars.iter().map(|(_, b)| b.clone()).collect(), bar_secs);
    let strategy = studio::model::parse(&std::fs::read_to_string(source(name)).unwrap()).unwrap();
    let cfg = Config { session: studio::session::Sessions::new(&exchange()).unwrap(), params: params.iter().map(|_| ("equities".to_owned(), serde_json::json!(["TEST"]))).collect(), ..Default::default() };
    let studio = backtest_with_ai(&strategy, &market, &cfg, None).unwrap();
    let days = exchange().schedule().unwrap().table(bars[0].0 - 86_400, bars[bars.len() - 1].0 + 86_400);
    let engine = run_engine_on(&so, machine, &bars, bar_secs, Some(&days), Ai::None, false, params);
    assert!(engine.errors.is_empty(), "{:?}", engine.errors);
    Some((studio, engine))
}

#[test]
fn the_trading_session_matches() {
    let half_hours = [
        // it starts in the middle of a session, and the bar at 20:00 is missing
        "2025-11-26T17:00:00Z", "2025-11-26T17:30:00Z", "2025-11-26T19:30:00Z", "2025-11-26T20:30:00Z", "2025-11-26T21:00:00Z",
        // a holiday, then a half day
        "2025-11-27T15:00:00Z", "2025-11-28T14:00:00Z", "2025-11-28T14:30:00Z", "2025-11-28T17:30:00Z", "2025-11-28T18:00:00Z",
        // a weekend, and the last session of winter time beside the first of summer time
        "2025-11-29T15:00:00Z", "2026-03-06T14:30:00Z", "2026-03-06T20:30:00Z", "2026-03-09T13:30:00Z", "2026-03-09T19:30:00Z",
    ];
    let Some((studio, engine)) = both_on("session", "session::SessionParity", &half_hours, 1800.0, None) else { return };
    assert_same("session.sm on half hours", &studio.logs, &engine.logs);
    let all = studio.logs.join("\n");
    for line in ["open 180 210", "open 390 0", "closed 0 0", "a new day: 2025-11-28", "open 210 0", "a new day: 2026-03-09", "open 30 360"] {
        assert!(all.contains(line), "no `{line}` in\n{all}");
    }
    assert_eq!(all.matches("last bar").count(), 4, "{all}");
    let days = ["2025-11-26", "2025-11-27", "2025-11-28", "2025-12-01"];
    let (studio, engine) = both_on("session", "session::SessionParity", &days, 86_400.0, None).unwrap();
    assert_same("session.sm on days", &studio.logs, &engine.logs);
}

#[test]
fn the_end_of_day_exit_matches() {
    let times = ["2025-11-28T14:30:00Z", "2025-11-28T14:45:00Z", "2025-11-28T15:00:00Z", "2025-11-28T17:15:00Z", "2025-11-28T17:30:00Z", "2025-11-28T17:45:00Z"];
    let params = equities("EndOfDay");
    let Some((studio, engine)) = both_on("end_of_day", "end_of_day::EndOfDay", &times, 900.0, Some(&params)) else { return };
    assert_eq!(studio.trades.iter().map(|t| (t.bar, t.side)).collect::<Vec<_>>(), [(2, "buy"), (4, "sell")]);
    assert_eq!(studio.logs.len(), 2);
    assert_same("end_of_day.sm", &studio.logs, &engine.logs);
}

#[test]
fn divisions_match() {
    let Some(so) = plugin("division") else { return };
    let closes: Vec<f64> = (0..10).map(|i| 100.0 + i as f64 * 1.5).collect();
    let studio = studio_run("division", &closes, None).unwrap();
    let engine = run_engine(&so, "division::Division", &closes, Ai::None, false);
    assert!(engine.errors.is_empty(), "{:?}", engine.errors);
    assert_eq!(studio.logs.len(), 12, "{:?}", studio.logs);
    assert!(studio.logs.iter().any(|l| l.ends_with("3 -3 -3 3 0")), "{:?}", studio.logs);
    assert_same("division.sm", &studio.logs, &engine.logs);

    // One bar more divides by zero, which stops both with the same words.
    let longer: Vec<f64> = closes.iter().copied().chain([100.0]).collect();
    let err = studio_run("division", &longer, None).expect_err("Studio stops the run");
    let engine = run_engine(&so, "division::Division", &longer, Ai::None, false);
    assert!(err.message.contains("division by zero"), "{}", err.message);
    assert_eq!(engine.failure.as_deref(), Some(err.message.as_str()));
}

#[test]
fn earlier_bars_match() {
    let Some(so) = plugin("bars_back") else { return };
    let closes = wave();
    let studio = studio_run("bars_back", &closes, None).unwrap();
    let engine = run_engine(&so, "bars_back::BarsBack", &closes, Ai::None, false);
    assert!(engine.errors.is_empty(), "{:?}", engine.errors);
    assert!(studio.logs.len() > 10);
    assert_same("bars_back.sm", &studio.logs, &engine.logs);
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

/// A rise, a sideways stretch and a fall, on prices a float holds exactly (quarters), long
/// enough for a 50-bar average: the shipped trend-rider example enters and exits on it.
fn trend_then_fall() -> Vec<f64> {
    let mut closes = vec![];
    let mut p = 100.0;
    for i in 0..160 {
        let step = match i {
            0..=79 => [0.75, -0.25, 1.0, -0.5, 0.5][i % 5],
            80..=99 => [0.5, -0.75, 0.25, -0.25, 0.25][i % 5],
            _ => [-1.0, 0.25, -1.25, 0.5, -0.75][i % 5],
        };
        p += step;
        closes.push(p);
    }
    closes
}

#[test]
fn trend_rider_trades_the_same() {
    let Some(so) = plugin("trend_rider") else { return };
    let closes = trend_then_fall();
    // Studio trades every symbol when Equities is empty; the engine needs them named.
    let src = std::fs::read_to_string(source("trend_rider")).unwrap();
    let strat = studio::model::parse(&src).unwrap();
    let cfg = Config { params: [("equities".to_owned(), serde_json::json!(["TEST"]))].into(), ..Config::default() };
    let studio = backtest_with_ai(&strat, &market_from_closes("TEST", &closes, BAR_SECS), &cfg, None).unwrap();
    let params = equities("TrendRider");
    let engine = run_engine_with(&so, "trend_rider::TrendRider", &closes, Ai::None, false, Some(&params));
    assert!(engine.errors.is_empty() && engine.failure.is_none(), "{:?} {:?}", engine.errors, engine.failure);
    assert!(studio.logs.iter().any(|l| l.contains(" buy ")) && studio.logs.iter().any(|l| l.contains(" sell ")), "no round trip: {:?}", studio.logs);
    assert_same("trend rider", &studio.logs, &engine.logs);
}

/// One bot's settings, as the job server gives them before launching it.
struct RunSetup {
    ai: Option<Box<dyn Inference>>,
    ai_stopped: bool,
    bar_secs: f64,
}

/// Two runs of one plugin in the same library, stepped together, each launched with its own
/// settings (`ezt_next_machine`) and no library-wide AI hook or bar size. Lines are printed in
/// launch order on every bar. `stop_second_at` turns the second run's AI off from that bar on
/// (`ezt_machine_ai_set_stopped`).
fn run_two(so: &Path, machine: &str, closes: &[f64], runs: [RunSetup; 2], stop_second_at: Option<usize>) -> Engine {
    static RUN: AtomicU64 = AtomicU64::new(1);
    let run = RUN.fetch_add(1, Ordering::SeqCst);
    let copies = std::env::temp_dir().join(format!("ezt-parity-two-{}", std::process::id()));
    std::fs::create_dir_all(&copies).unwrap();
    let copy = copies.join(format!("run{run}.so"));
    std::fs::copy(so, &copy).unwrap();
    let lib = Box::leak(Box::new(dlopen::raw::Library::open(&copy).expect("the plugin loads")));
    let out: &'static Output = Box::leak(Box::default());
    unsafe {
        let set_log: unsafe extern "C" fn(unsafe extern "C" fn(*mut c_void, c_int, *const c_char), *mut c_void) = lib.symbol("ezt_set_log").unwrap();
        set_log(on_log, out as *const Output as *mut c_void);
        let next: unsafe extern "C" fn(Option<AskFn>, *mut c_void, c_int, f64) = lib.symbol("ezt_next_machine").unwrap();
        let set_stopped: unsafe extern "C" fn(*mut c_void, c_int) = lib.symbol("ezt_machine_ai_set_stopped").unwrap();
        let set_ticker: unsafe extern "C" fn(*const c_char, i64, f32, f32, f32, f32, c_int) = lib.symbol("ezt_set_ticker").unwrap();
        let step_new: unsafe extern "C" fn() -> *mut c_void = lib.symbol("ezt_step_new").unwrap();
        let step_bar: unsafe extern "C" fn(*mut c_void) = lib.symbol("ezt_step_bar").unwrap();
        let launch: unsafe extern "C" fn(u32, *mut c_void, *const c_char, *mut c_char) -> *mut c_void = lib.symbol("launch").unwrap();
        let sym = CString::new("TEST").unwrap();
        let bars = studio::market::bars_from_closes(closes, BAR_SECS);
        let sch = step_new();
        let mut machines = vec![];
        let mut setups: Vec<RunSetup> = runs.into_iter().collect();
        for (i, b) in bars.iter().enumerate() {
            out.bar.store(i, Ordering::SeqCst);
            let ts = (i as f64 * BAR_SECS) as i64;
            set_ticker(sym.as_ptr(), ts, b.open as f32, b.high as f32, b.low as f32, b.close as f32, b.volume as c_int);
            if i == 0 {
                for (k, setup) in setups.iter_mut().enumerate() {
                    let (ask, ctx) = match setup.ai.take() {
                        Some(inner) => {
                            let bridge: &'static EngineBridge = Box::leak(EngineBridge::new(inner));
                            (Some(EngineBridge::ask as AskFn), bridge.ctx())
                        }
                        None => (None, std::ptr::null_mut()),
                    };
                    next(ask, ctx, setup.ai_stopped as c_int, setup.bar_secs);
                    let name = CString::new(machine).unwrap();
                    let m = launch(run as u32 * 10 + k as u32, sch, name.as_ptr(), std::ptr::null_mut());
                    assert!(!m.is_null(), "the plugin has no machine {machine}");
                    machines.push(m);
                }
            }
            if stop_second_at == Some(i) {
                set_stopped(machines[1], 1);
            }
            step_bar(sch);
        }
        let take = |m: &Mutex<Vec<String>>| std::mem::take(&mut *m.lock().unwrap());
        Engine { logs: take(&out.logs), warnings: take(&out.warnings), errors: take(&out.errors), failure: None }
    }
}

/// Answers every question with a fixed word and counts the calls.
struct Word(&'static str, Arc<AtomicUsize>);
impl Inference for Word {
    fn ask(&mut self, _: &str, _: &Prompt) -> Result<String, AiError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok(self.0.into())
    }
}

#[test]
fn each_run_has_its_own_ai_kill_switch_and_bar_size() {
    let Some(so) = plugin("per_run") else { return };
    let closes = [100.0, 101.0, 102.0, 103.0, 104.0];
    let (a, b) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let engine = run_two(
        &so,
        "per_run::PerRun",
        &closes,
        [
            RunSetup { ai: Some(Box::new(Word("buy", a.clone()))), ai_stopped: false, bar_secs: BAR_SECS },
            // half-day bars: one day back is two bars back
            RunSetup { ai: Some(Box::new(Word("sell", b.clone()))), ai_stopped: false, bar_secs: BAR_SECS / 2.0 },
        ],
        Some(3),
    );
    assert!(engine.errors.is_empty(), "{:?}", engine.errors);
    // bar 0 has no history for either run; bar 1 only for the first (one bar back)
    let expected: Vec<String> = [
        "bar 1: buy 100.00",
        "bar 2: buy 101.00",
        "bar 2: sell 100.00",
        "bar 3: buy 102.00",
        "bar 3: none 101.00",
        "bar 4: buy 103.00",
        "bar 4: none 102.00",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(engine.logs, expected);
    // each run asked its own hook; the second stopped asking once its kill switch went on
    assert_eq!(a.load(Ordering::SeqCst), 5);
    assert_eq!(b.load(Ordering::SeqCst), 3);
    assert!(engine.warnings.iter().any(|w| w.contains("the kill switch is on")), "{:?}", engine.warnings);

    // A run launched with its kill switch on never reaches its hook.
    let c = Arc::new(AtomicUsize::new(0));
    let engine = run_two(
        &so,
        "per_run::PerRun",
        &closes,
        [
            RunSetup { ai: Some(Box::new(Word("buy", c.clone()))), ai_stopped: true, bar_secs: BAR_SECS },
            RunSetup { ai: None, ai_stopped: false, bar_secs: 0.0 },
        ],
        None,
    );
    assert_eq!(c.load(Ordering::SeqCst), 0);
    assert!(engine.logs.iter().all(|l| l.contains("none")), "{:?}", engine.logs);
}


/// A bot's saved state and the price history, as the job server keeps them.
type Saved = (String, String);

unsafe extern "C" fn keep(ctx: *mut c_void, s: *const c_char, n: usize) {
    let text = std::slice::from_raw_parts(s as *const u8, n);
    (*(ctx as *mut String)).push_str(&String::from_utf8_lossy(text));
}

type HaltFn = unsafe extern "C" fn(*mut c_void, u32) -> c_int;

/// What the runtime hands the host when a bot's state must not be lost.
#[derive(Default)]
struct Handed {
    states: Mutex<Vec<String>>,
    /// Stop the bot (as the job server does) while its first trade is still being kept.
    stop_at_first: std::sync::atomic::AtomicBool,
    machine: std::sync::atomic::AtomicUsize,
    halt: std::sync::OnceLock<HaltFn>,
    /// Whether the stop had to wait, and whether it then succeeded.
    stop: Mutex<Option<(bool, std::thread::JoinHandle<c_int>)>>,
}

unsafe extern "C" fn on_saved(ctx: *mut c_void, _run: u32, state: *const c_char) {
    let handed = &*(ctx as *const Handed);
    let state = CStr::from_ptr(state).to_string_lossy().into_owned();
    let traded = state.contains("\npos\t");
    handed.states.lock().unwrap().push(state);
    if traded && handed.stop_at_first.swap(false, Ordering::SeqCst) {
        let (machine, halt) = (handed.machine.load(Ordering::SeqCst), *handed.halt.get().unwrap());
        let stopping = std::thread::spawn(move || halt(machine as *mut c_void, 5_000));
        std::thread::sleep(std::time::Duration::from_millis(300));
        *handed.stop.lock().unwrap() = Some((!stopping.is_finished(), stopping));
    }
}

/// Runs `machine` on `closes[from..to]` in a fresh copy of the plugin, starting from `saved`.
fn run_part(so: &Path, machine: &str, closes: &[f64], from: usize, to: usize, saved: Option<&Saved>) -> (Vec<String>, Saved) {
    let (logs, state, _) = run_part_hooked(so, machine, closes, from, to, saved, Box::leak(Box::default()));
    (logs, state)
}

/// [`run_part`], with the states the runtime handed the host along the way.
fn run_part_hooked(so: &Path, machine: &str, closes: &[f64], from: usize, to: usize, saved: Option<&Saved>, handed: &'static Handed) -> (Vec<String>, Saved, Vec<String>) {
    static RUN: AtomicU64 = AtomicU64::new(1000);
    let run = RUN.fetch_add(1, Ordering::SeqCst);
    let copies = std::env::temp_dir().join(format!("ezt-parity-{}", std::process::id()));
    std::fs::create_dir_all(&copies).unwrap();
    let copy = copies.join(format!("run{run}.so"));
    std::fs::copy(so, &copy).unwrap();
    let lib = Box::leak(Box::new(dlopen::raw::Library::open(&copy).expect("the plugin loads")));
    let out: &'static Output = Box::leak(Box::default());
    unsafe {
        let set_log: unsafe extern "C" fn(unsafe extern "C" fn(*mut c_void, c_int, *const c_char), *mut c_void) = lib.symbol("ezt_set_log").unwrap();
        set_log(on_log, out as *const Output as *mut c_void);
        let set_saved: unsafe extern "C" fn(unsafe extern "C" fn(*mut c_void, u32, *const c_char), *mut c_void) = lib.symbol("ezt_set_saved_hook").unwrap();
        set_saved(on_saved, handed as *const Handed as *mut c_void);
        handed.halt.get_or_init(|| lib.symbol("ezt_machine_halt").unwrap());
        let set_bar_secs: unsafe extern "C" fn(f64) = lib.symbol("ezt_set_bar_seconds").unwrap();
        set_bar_secs(BAR_SECS);
        let set_ticker: unsafe extern "C" fn(*const c_char, i64, f32, f32, f32, f32, c_int) = lib.symbol("ezt_set_ticker").unwrap();
        let step_new: unsafe extern "C" fn() -> *mut c_void = lib.symbol("ezt_step_new").unwrap();
        let step_bar: unsafe extern "C" fn(*mut c_void) = lib.symbol("ezt_step_bar").unwrap();
        let launch: unsafe extern "C" fn(u32, *mut c_void, *const c_char, *mut c_char) -> *mut c_void = lib.symbol("launch").unwrap();
        let book: unsafe extern "C" fn(*mut c_void, Option<unsafe extern "C" fn(*mut c_void, *const c_char, f64, f64)>, *mut c_void) -> f64 = lib.symbol("ezt_machine_book").unwrap();
        let capital: unsafe extern "C" fn(f64) = lib.symbol("ezt_next_capital").unwrap();
        let next_snapshot: unsafe extern "C" fn(*const c_char) = lib.symbol("ezt_next_snapshot").unwrap();
        let snapshot: unsafe extern "C" fn(*mut c_void, unsafe extern "C" fn(*mut c_void, *const c_char, usize), *mut c_void) -> u64 = lib.symbol("ezt_machine_snapshot").unwrap();
        let history_save: unsafe extern "C" fn(unsafe extern "C" fn(*mut c_void, *const c_char, usize), *mut c_void) = lib.symbol("ezt_history_save").unwrap();
        let history_load: unsafe extern "C" fn(*const c_char) = lib.symbol("ezt_history_load").unwrap();

        if let Some((state, history)) = saved {
            history_load(CString::new(history.as_str()).unwrap().as_ptr());
            next_snapshot(CString::new(state.as_str()).unwrap().as_ptr());
        }
        let number: unsafe extern "C" fn(u32) = lib.symbol("ezt_next_run_id").unwrap();
        number(run as u32);
        capital(10_000.0);
        let sym = CString::new("TEST").unwrap();
        let bars = studio::market::bars_from_closes(closes, BAR_SECS);
        let sch = step_new();
        let mut machine_ptr: *mut c_void = std::ptr::null_mut();
        for (i, b) in bars.iter().enumerate().take(to).skip(from) {
            out.bar.store(i, Ordering::SeqCst);
            set_ticker(sym.as_ptr(), (i as f64 * BAR_SECS) as i64, b.open as f32, b.high as f32, b.low as f32, b.close as f32, b.volume as c_int);
            if machine_ptr.is_null() {
                let name = CString::new(machine).unwrap();
                machine_ptr = launch(run as u32, sch, name.as_ptr(), std::ptr::null_mut());
                assert!(!machine_ptr.is_null(), "the plugin has no machine {machine}");
                handed.machine.store(machine_ptr as usize, Ordering::SeqCst);
            }
            step_bar(sch);
        }
        let (mut state, mut history) = (String::new(), String::new());
        snapshot(machine_ptr, keep, &mut state as *mut String as *mut c_void);
        history_save(keep, &mut history as *mut String as *mut c_void);
        assert!(out.errors.lock().unwrap().is_empty(), "{:?}", out.errors.lock().unwrap());
        // What is committed adds up to the account itself.
        let cash: f64 = state.lines().find_map(|l| l.strip_prefix("cash\t")).unwrap().parse().unwrap();
        let real = book(machine_ptr, None, std::ptr::null_mut());
        assert!((cash - real).abs() < 1e-6, "saved cash {cash}, account {real}");
        let handed = std::mem::take(&mut *handed.states.lock().unwrap());
        // (without the bot's number, which differs from run to run)
        let tag = format!("[bot {run}] ");
        let logs = std::mem::take(&mut *out.logs.lock().unwrap()).into_iter().map(|l| l.replace(&tag, "")).collect();
        (logs, (state, history), handed)
    }
}

#[test]
fn a_bot_restarted_from_its_snapshot_carries_on_as_if_it_never_stopped() {
    let Some(so) = plugin("snapshot") else { return };
    let closes: Vec<f64> = (0..160).map(|i| 100.0 + 12.0 * (i as f64 / 7.0).sin() + (i % 5) as f64).collect();
    let (whole, _) = run_part(&so, "snapshot::Keeper", &closes, 0, closes.len(), None);
    assert!(whole.iter().filter(|l| l.contains("sell")).count() >= 3, "the strategy trades: {whole:?}");
    // Restarted while flat, while holding, early and late; and twice in a row.
    for cuts in [vec![3], vec![25], vec![41], vec![90], vec![33, 34, 101]] {
        let mut logs = vec![];
        let mut saved: Option<Saved> = None;
        let mut from = 0;
        for to in cuts.iter().copied().chain([closes.len()]) {
            let (part, state) = run_part(&so, "snapshot::Keeper", &closes, from, to, saved.as_ref());
            logs.extend(part);
            saved = Some(state);
            from = to;
        }
        assert_eq!(logs, whole, "restarted at {cuts:?}; last state:\n{}", saved.map(|s| s.0).unwrap_or_default());
    }
}

#[test]
fn static_variables_are_per_process_and_outlive_a_restart() {
    let Some(so) = plugin("snapshot_static") else { return };
    let closes: Vec<f64> = (0..160).map(|i| 100.0 + 12.0 * (i as f64 / 7.0).sin() + (i % 5) as f64).collect();
    // As Studio runs it: each process has its own variables.
    let (whole, _, handed) = run_part_hooked(&so, "snapshot_static::Twins", &closes, 0, closes.len(), None, Box::leak(Box::default()));
    let src = std::fs::read_to_string(source("snapshot_static")).unwrap();
    let studio = backtest_with_ai(&studio::model::parse(&src).unwrap(), &market_from_closes("TEST", &closes, BAR_SECS), &Config { initial_cash: 10_000.0, ..Config::default() }, None).unwrap();
    assert_same("snapshot_static.sm", &studio.logs, &whole);
    let trades = whole.iter().filter(|l| l.contains(" buy ") || l.contains(" sell ")).count();
    assert!(trades >= 8 && whole.iter().any(|l| l.contains("p1 sell")) && whole.iter().any(|l| l.contains("p3 sell")), "{whole:?}");
    // The host is handed the state at every trade, the position already in it.
    assert!(handed.len() >= trades, "{} states for {trades} trades", handed.len());
    assert!(handed.iter().any(|s| s.contains("pos\tTEST\t20")), "both processes holding: {handed:?}");

    let lasting = |logs: &[String]| logs.iter().filter(|l| !l.contains("uptime")).cloned().collect::<Vec<_>>();
    let uptimes = |logs: &[String]| logs.iter().filter_map(|l| l.split("uptime ").nth(1)?.parse::<u32>().ok()).collect::<Vec<_>>();
    for cuts in [vec![10], vec![25], vec![41], vec![90], vec![33, 34, 101]] {
        let (mut logs, mut saved, mut from): (Vec<String>, Option<Saved>, usize) = (vec![], None, 0);
        for to in cuts.iter().copied().chain([closes.len()]) {
            let (part, state) = run_part(&so, "snapshot_static::Twins", &closes, from, to, saved.as_ref());
            logs.extend(part);
            saved = Some(state);
            from = to;
        }
        assert_eq!(lasting(&logs), lasting(&whole), "restarted at {cuts:?}; last state:\n{}", saved.map(|s| s.0).unwrap_or_default());
        // the `transient` counter started again
        assert!(uptimes(&logs).last() < uptimes(&whole).last(), "restarted at {cuts:?}");
    }
}

#[test]
fn on_enter_runs_once_per_entry_and_not_again_after_a_restart() {
    let Some(so) = plugin("on_enter") else { return };
    let closes: Vec<f64> = (0..160).map(|i| 100.0 + 12.0 * (i as f64 / 7.0).sin() + (i % 5) as f64).collect();
    let studio = studio_run("on_enter", &closes, None).unwrap();
    let count = |logs: &[String], what: &str| logs.iter().filter(|l| l.contains(what)).count();
    let logs = &studio.logs;
    assert!(count(logs, "bought at") >= 3 && count(logs, "bought at").abs_diff(count(logs, "sold after")) <= 1, "{logs:?}");
    assert!(count(logs, "waiting at") >= 3 && count(logs, "entry ") > 30, "{logs:?}");
    assert_eq!((count(logs, "average"), count(logs, "ordered"), count(logs, "never printed"), count(logs, "once")), (1, 1, 0, 1), "{logs:?}");
    let engine = run_engine(&so, "on_enter::OnEnter", &closes, Ai::None, false);
    assert!(engine.errors.is_empty(), "{:?}", engine.errors);
    assert_same("on_enter.sm", logs, &engine.logs);

    let (whole, _) = run_part(&so, "on_enter::OnEnter", &closes, 0, closes.len(), None);
    // Restarted at every bar in turn: between entering a state and its first wake, and long after.
    for cut in (1..closes.len()).step_by(3) {
        let (mut logs, saved) = run_part(&so, "on_enter::OnEnter", &closes, 0, cut, None);
        logs.extend(run_part(&so, "on_enter::OnEnter", &closes, cut, closes.len(), Some(&saved)).0);
        assert_eq!(logs, whole, "restarted at {cut}; state:\n{}", saved.0);
    }
    // A bot saved by a version of the strategy without the blocks: they are not run for the
    // states it is in.
    let (before, saved) = run_part(&so, "on_enter::OnEnter", &closes, 0, 60, None);
    let old: String = saved.0.lines().filter(|l| !l.starts_with("var\ton enter\t")).map(|l| format!("{l}\n")).collect();
    assert_ne!(old, saved.0);
    let (after, _) = run_part(&so, "on_enter::OnEnter", &closes, 60, 61, Some(&(old, saved.1)));
    assert_eq!((count(&before, "once"), count(&after, "once"), count(&after, "ordered")), (1, 0, 0), "{after:?}");
}

#[test]
fn goto_now_runs_the_next_state_on_the_same_bar_in_both() {
    let Some(so) = plugin("same_bar") else { return };
    let closes: Vec<f64> = (0..160).map(|i| 100.0 + 12.0 * (i as f64 / 7.0).sin() + (i % 5) as f64).collect();
    let studio = studio_run("same_bar", &closes, None).unwrap();
    let logs = &studio.logs;
    let of = |bar: usize| logs.iter().filter_map(|l| l.strip_prefix(&format!("bar {bar}: "))).collect::<Vec<_>>();
    // The order is on the bar whose price sent it there: below 95, or 5% above the entry.
    let bought: Vec<_> = studio.trades.iter().filter(|t| t.state == "BUY").collect();
    assert!(bought.len() >= 3 && bought.iter().all(|t| t.price < 95.0 && closes[t.bar - 1] >= 95.0), "{logs:?}");
    // A ring of `now` ends: each state runs once per wake-up.
    assert_eq!(of(0).iter().filter(|l| l.starts_with("ring")).collect::<Vec<_>>(), [&"ring: A 1", &"ring: B 1", &"ring: into C 1"]);
    assert_eq!(of(1).iter().filter(|l| l.starts_with("ring")).collect::<Vec<_>>(), [&"ring: A 2", &"ring: B 2", &"ring: into C 2"]);
    // Too few bars in the new state: the process waits there, and what ran before is not repeated.
    let patient: Vec<_> = logs.iter().filter(|l| l.contains("patient: ") && !l.contains("asks")).map(|l| l.split(' ').take(4).collect::<Vec<_>>().join(" ")).collect();
    assert_eq!(patient, ["bar 0: patient: once", "bar 5: patient: average", "bar 5: patient: done"]);
    let hasty: Vec<_> = logs.iter().filter(|l| l.contains("hasty: ")).map(|l| l.split(' ').take(4).collect::<Vec<_>>().join(" ")).collect();
    assert_eq!(hasty, ["bar 0: hasty: ordered", "bar 7: hasty: average", "bar 7: hasty: second"]);

    let engine = run_engine(&so, "same_bar::SameBar", &closes, Ai::None, false);
    assert!(engine.errors.is_empty(), "{:?}", engine.errors);
    assert_same("same_bar.sm", logs, &engine.logs);

    // Restarted at any bar, it goes on as if it had not stopped.
    let (whole, _) = run_part(&so, "same_bar::SameBar", &closes, 0, closes.len(), None);
    for cut in (1..closes.len()).step_by(3) {
        let (mut logs, saved) = run_part(&so, "same_bar::SameBar", &closes, 0, cut, None);
        logs.extend(run_part(&so, "same_bar::SameBar", &closes, cut, closes.len(), Some(&saved)).0);
        assert_eq!(logs, whole, "restarted at {cut}; state:\n{}", saved.0);
    }
}

#[test]
fn stopping_a_bot_waits_for_its_trade_and_allows_no_more() {
    let Some(so) = plugin("snapshot_static") else { return };
    let closes: Vec<f64> = (0..60).map(|i| 100.0 + 12.0 * (i as f64 / 7.0).sin() + (i % 5) as f64).collect();
    let handed: &'static Handed = Box::leak(Box::default());
    handed.stop_at_first.store(true, Ordering::SeqCst);
    let (_, (state, _), _) = run_part_hooked(&so, "snapshot_static::Twins", &closes, 0, closes.len(), None, handed);
    let (waited, stopping) = handed.stop.lock().unwrap().take().expect("the bot traded");
    assert!(waited, "the stop did not wait for the trade to be kept");
    assert_eq!(stopping.join().unwrap(), 1, "the stop timed out");
    // Only the first order happened; the other process's buys, and the sells, were refused.
    assert!(state.contains("pos\tTEST\t5\n"), "{state}");
}
