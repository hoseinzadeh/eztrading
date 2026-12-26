//! Studio's own settings sections (server, limits, cluster, AI assistant, compiler) and how
//! their values reach the parts of Studio that use them.
//!
//! Other parts of the platform register their own sections the same way: see
//! [`crate::settings`] and `docs/settings.md`.

use crate::cluster::{Cluster, ClusterOptions};
use crate::live::{self, LiveLimits, SimulatedCosts};
use ezt_broker::FillRule;
use crate::session::{self, Calendars};
use crate::settings::{Field, Resolved, Section, Settings, TestStep};
use crate::sweep;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

pub const SERVER: &str = "server";
pub const LIMITS: &str = "limits";
pub const SWEEPS: &str = "sweeps";
pub const SIMULATED: &str = "simulated";
pub const CLUSTER: &str = "cluster";
pub const ASSISTANT: &str = "assistant";
pub const COMPILER: &str = "compiler";
pub const ACCOUNTS: &str = "accounts";
/// The account email channel that prints emails in Studio's output (for trying Studio locally).
pub const TERMINAL: &str = "terminal";

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 8787;
pub const DEFAULT_STDLIB: &str = "package/libs";

/// Registers Studio's sections.
pub fn register(s: &Settings) {
    s.register(
        Section::single(SERVER, "Studio server", vec![
            Field::text("host", "Listen address").default(DEFAULT_HOST).restart()
                .help("Keep it on loopback (127.0.0.1). Studio speaks plain HTTP: on any other address put it behind an HTTPS proxy. Settings become read-only there unless EZT_SETTINGS_TOKEN is set."),
            Field::integer("port", "Port").default(DEFAULT_PORT).range(1.0, 65535.0).restart(),
            Field::list("allowed_hosts", "Extra host names").restart()
                .help("Host names to accept besides localhost (needed behind a reverse proxy)."),
            Field::integer("max_body_kib", "Largest request (KiB)").default(2048).range(64.0, 65536.0).restart(),
        ])
        .description("Where Studio listens. Changes apply after a restart.")
        .order(10),
    );
    let d = LiveLimits::default();
    s.register(
        Section::single(LIMITS, "Limits", vec![
            Field::integer("max_file_kib", "Largest strategy or test file (KiB)").default(256).range(1.0, 10240.0),
            Field::integer("max_tests", "Tests per test file").default(crate::testing::MAX_TESTS as i64).range(1.0, 100_000.0),
            Field::integer("max_deployments", "Deployments kept").default(d.max_deployments as i64).range(1.0, 100_000.0),
            Field::integer("max_running", "Deployments running at once").default(d.max_running as i64).range(1.0, 10_000.0)
                .help("Each running deployment uses one thread."),
            Field::integer("max_bars", "Bars per deployment").default(d.max_bars as i64).range(1.0, 1_000_000_000.0)
                .help("A deployment finishes after this many bars."),
            Field::integer("max_events", "Activity events kept in memory per deployment").default(d.max_events as i64).range(100.0, 10_000_000.0)
                .help("Older events stay on disk."),
            Field::integer("max_feed_failures", "Feed failures in a row before pausing").default(d.max_feed_failures as i64).range(1.0, 100_000.0),
            Field::integer("max_strategy_kib", "Largest deployed strategy (KiB)").default((d.max_source_bytes / 1024) as i64).range(1.0, 10240.0),
            Field::integer("runs_kept", "Backtests kept for apps").default(30).range(0.0, 1_000.0)
                .help("A connected app such as an AI chat can read all trades and log lines of a backtest it ran, page by page, while the run is kept. The oldest are removed first. 0 keeps none."),
            Field::integer("runs_mib", "Space for kept backtests (MiB)").default(50).range(1.0, 1_024.0),
            Field::integer("runs_hours", "How long a backtest is kept (hours)").default(48).range(1.0, 8_760.0),
        ])
        .description("Sizes and counts. Changes apply at once.")
        .order(20),
    );
    let w = sweep::Limits::default();
    s.register(
        Section::single(SWEEPS, "Parameter sweeps", vec![
            Field::integer("max_combinations", "Most combinations of values").default(w.combinations as i64).range(1.0, 100_000.0)
                .help("The more are tried, the more likely the best one is luck."),
            Field::integer("max_seconds", "Longest run time (seconds)").default(w.time.as_secs() as i64).range(1.0, 3_600.0)
                .help("Without the time to load prices. A sweep that takes longer is stopped and reports what it has. Apps such as an AI chat may stop waiting after about a minute."),
            Field::integer("workers", "Backtests side by side").default(w.workers as i64).range(1.0, 64.0)
                .help("Each one keeps a processor core busy that running bots may need."),
            Field::number("test_pct", "Prices kept for the test period (%)").default(w.test_pct).range(1.0, 90.0)
                .help("When a sweep does not say how long its test period is. The most recent prices are kept."),
            Field::integer("min_trades", "Warn under this many closed trades").default(w.min_trades as i64).range(0.0, 100_000.0)
                .help("In the training period or in the test period. 0 never warns."),
            Field::number("max_gap_pct", "Warn when training and test differ by more than (%)").default(w.max_gap_pct).range(0.0, 1_000.0)
                .help("The two results are compared as if both periods were equally long: the difference, in percent of the larger one. Over 100 means that one gained and the other lost."),
        ])
        .description("Trying many parameter values on past prices, ranked on a training period and checked on a later test period. Changes apply at once.")
        .order(22),
    );
    let c = SimulatedCosts::default();
    s.register(
        Section::single(SIMULATED, "Simulated trading costs", vec![
            Field::number("fee_bps", "Fee per trade (bps, 100 = 1%)").default(c.fee_bps).range(0.0, 1000.0)
                .help("Charged on the value of every buy and sell."),
            Field::number("slippage_bps", "Slippage (bps, 100 = 1%)").default(c.slippage_bps).range(0.0, 1000.0)
                .help("How much worse than the price market and stop orders fill: what the gap between the buying and the selling price costs you."),
            Field::select("fill", "Market orders in a backtest fill at", &FillRule::NAMES).option_labels(&["The same close", "The next open"]).default(c.fill.as_str())
                .help("The same close: the close the strategy has just read, which makes results look somewhat better than they would be. The next open: the open of the next bar, as an order sent after the price is known. Tests and bots do not use this."),
        ])
        .description("What trading costs in backtests and practice bots that do not say so themselves, and when a backtest's orders fill. Zero makes results look better than they would be. Bots keep the costs they started with, and orders at a brokerage never get these.")
        .order(25),
    );
    let c = ClusterOptions::default();
    s.register(
        Section::single(CLUSTER, "Server cluster", vec![
            Field::address("srvman", "Service manager (srvman)").env("EZT_SRVMAN").placeholder("127.0.0.1:2022")
                .help("host:port of the cluster's srvman. Leave empty to turn the cluster features off."),
            Field::secret("token", "Cluster token").env("EZT_CLUSTER_TOKEN")
                .help("The cluster's Studio token (its studio_token_file). Needed to keep data providers on the cluster."),
            Field::integer("request_timeout_secs", "Request timeout (seconds)").default(c.request_timeout.as_secs() as i64).range(1.0, 3600.0),
            Field::integer("build_timeout_secs", "Build timeout (seconds)").default(c.build_timeout.as_secs() as i64).range(10.0, 86_400.0),
            Field::integer("max_tasks", "Deploy tasks kept").default(c.max_tasks as i64).range(1.0, 10_000.0),
            Field::integer("subscription_days", "Subscription length (days)").default(c.subscription_days).range(1.0, 36_500.0)
                .help("How long a strategy deployed from Studio stays subscribed."),
        ])
        .description("Studio as a client of the server cluster. Changes apply at once.")
        .order(30),
    );
    session::register(s);
    s.register_json(&assistant_section()).expect("the assistant's settings are described correctly");
    s.register(
        Section::single(COMPILER, "Compiler", vec![
            Field::path("compiler", "SML compiler").env("EZT_COMPILER").placeholder("next to ezt-studio, then PATH").restart(),
            Field::path("stdlib", "Standard library folder").default(DEFAULT_STDLIB).env("EZT_STDLIB").restart(),
            Field::integer("check_timeout_secs", "Compile timeout (seconds)").default(30).range(1.0, 3600.0).restart(),
        ])
        .description("The SML compiler that checks strategies. Changes apply after a restart.")
        .order(50),
    );
    s.register_tester(CLUSTER, "", Arc::new(test_cluster));
}

/// The owner's section on sign-up and password reset (see [`crate::auth`]). Only the owner's
/// workspace has it: the other accounts' settings don't decide who can sign in.
pub fn register_accounts(s: &Settings) {
    s.register(
        Section::single(ACCOUNTS, "Accounts", vec![
            Field::select("sign_up", "Who can create an account", &["off", "approval", "open"]).default("approval").env("EZT_SIGN_UP")
                .help("off: only the owner adds people (under the account button). approval: anyone can ask for an account on the sign-in page; it works once the owner approves it under the account button. open: anyone can create an account and use it at once. Accounts keep apart people who trust each other; they are not a sandbox, so keep approval on a public server."),
            Field::text("email_channel", "Email channel for account emails").env("EZT_ACCOUNT_EMAIL_CHANNEL").placeholder("name of an email notification channel")
                .help("One of the owner's email channels under Notifications (Resend, SendGrid or your own). It sends password-reset links, tells the owner about accounts waiting for approval, and tells people when theirs is approved; its To address is replaced by each person's own. Empty: no password reset by email. terminal: print the emails in Studio's output instead, to try it on your own computer; this works only when Studio is opened as localhost."),
            Field::text("site_url", "Address in emailed links").env("EZT_SITE_URL").placeholder("https://eztrading.cc")
                .help("Where the links in these emails point. Empty: the address the request came to."),
        ])
        .description("Sign-up and password reset on the sign-in page. Changes apply at once.")
        .order(15),
    );
}

/// The assistant's section: the agent's own settings (see `ezt_agent::settings::schema`)
/// plus a switch for the AI features. They are read again for every request.
pub fn assistant_section() -> Value {
    let mut v = ezt_agent::settings::schema();
    v["section"] = json!(ASSISTANT);
    v["order"] = json!(40);
    if let Some(fields) = v["fields"].as_array_mut() {
        fields.insert(0, json!({"key": "enabled", "label": "Use the AI features", "kind": "bool", "default": true}));
    }
    v
}

/// The assistant's settings as saved (with command-line overrides on top), or why
/// the AI features are off.
pub fn assistant_settings(s: &Settings) -> Result<ezt_agent::settings::Settings, String> {
    let mut values = s.resolved(ASSISTANT).map_err(|e| e.to_string())?.values;
    if values.remove("enabled").and_then(|v| v.as_bool()) == Some(false) {
        return Err("AI features are turned off (Settings or --no-ai).".into());
    }
    ezt_agent::settings::Settings::from_json(&Value::Object(values))
}

pub fn live_limits(s: &Settings) -> LiveLimits {
    let d = LiveLimits::default();
    let pos = |k: &str, def: usize| match s.usize(LIMITS, k) {
        0 => def,
        n => n,
    };
    LiveLimits {
        max_deployments: pos("max_deployments", d.max_deployments),
        max_running: pos("max_running", d.max_running),
        max_bars: pos("max_bars", d.max_bars),
        max_events: pos("max_events", d.max_events),
        max_feed_failures: pos("max_feed_failures", d.max_feed_failures as usize) as u32,
        max_source_bytes: pos("max_strategy_kib", d.max_source_bytes / 1024) * 1024,
    }
}

pub fn simulated_costs(s: &Settings) -> SimulatedCosts {
    let r = s.resolved(SIMULATED).ok();
    let bps = |k: &str| r.as_ref().and_then(|r| r.values.get(k)).and_then(Value::as_f64).unwrap_or(0.0);
    let fill = r.as_ref().and_then(|r| r.values.get("fill")).and_then(Value::as_str).and_then(FillRule::from_name).unwrap_or_default();
    SimulatedCosts { fee_bps: bps("fee_bps"), slippage_bps: bps("slippage_bps"), fill }
}

pub fn cluster_options(s: &Settings) -> ClusterOptions {
    cluster_options_from(&s.resolved(CLUSTER).unwrap_or_else(|_| Resolved { name: CLUSTER.into(), kind: String::new(), values: Default::default() }))
}

fn cluster_options_from(r: &Resolved) -> ClusterOptions {
    let d = ClusterOptions::default();
    let secs = |k: &str, def: Duration| match r.int(k) {
        n if n > 0 => Duration::from_secs(n as u64),
        _ => def,
    };
    ClusterOptions {
        addr: Some(r.str("srvman")).filter(|a| !a.trim().is_empty()),
        token: Some(r.str("token")).map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()),
        request_timeout: secs("request_timeout_secs", d.request_timeout),
        build_timeout: secs("build_timeout_secs", d.build_timeout),
        max_tasks: match r.int("max_tasks") {
            n if n > 0 => n as usize,
            _ => d.max_tasks,
        },
        subscription_days: match r.int("subscription_days") {
            n if n > 0 => n,
            _ => d.subscription_days,
        },
    }
}

/// Largest strategy or test file accepted by the API, in bytes.
pub fn max_file_bytes(s: &Settings) -> usize {
    s.usize(LIMITS, "max_file_kib").max(1) * 1024
}

/// How many of an app's backtests are kept, how much they may take and how long.
pub fn run_limits(s: &Settings) -> crate::runs::Limits {
    crate::runs::Limits {
        runs: s.usize(LIMITS, "runs_kept"),
        bytes: s.usize(LIMITS, "runs_mib") as u64 * 1024 * 1024,
        age: Duration::from_secs(s.usize(LIMITS, "runs_hours") as u64 * 3600),
    }
}

/// What a parameter sweep may do, and when it warns.
pub fn sweep_limits(s: &Settings) -> sweep::Limits {
    let d = sweep::Limits::default();
    let Ok(r) = s.resolved(SWEEPS) else { return d };
    let whole = |k: &str, least: i64| r.int(k).max(least) as usize;
    let number = |k: &str, def: f64| r.values.get(k).and_then(Value::as_f64).unwrap_or(def);
    sweep::Limits {
        combinations: whole("max_combinations", 1),
        time: Duration::from_secs(whole("max_seconds", 1) as u64),
        workers: whole("workers", 1),
        test_pct: number("test_pct", d.test_pct),
        min_trades: whole("min_trades", 0),
        max_gap_pct: number("max_gap_pct", d.max_gap_pct),
    }
}

/// Keeps the live manager and the cluster client in step with Settings.
pub fn wire(s: &Settings, live: Arc<live::Manager>, cluster: Arc<Cluster>) {
    live.set_limits(live_limits(s));
    live.set_simulated_costs(simulated_costs(s));
    let l = live.clone();
    s.on_change(SIMULATED, Arc::new(move |s: &Settings| l.set_simulated_costs(simulated_costs(s))));
    live.set_calendars(Calendars::read(s));
    cluster.set_options(cluster_options(s));
    let l = live.clone();
    s.on_change(session::SECTION, Arc::new(move |s: &Settings| l.set_calendars(Calendars::read(s))));
    s.on_change(LIMITS, Arc::new(move |s: &Settings| live.set_limits(live_limits(s))));
    s.on_change(CLUSTER, Arc::new(move |s: &Settings| cluster.set_options(cluster_options(s))));
}

fn test_cluster(r: &Resolved) -> Vec<TestStep> {
    let opts = cluster_options_from(r);
    let Some(addr) = opts.addr.clone() else {
        return vec![TestStep { name: "address".into(), ok: false, detail: "no srvman address is set".into() }];
    };
    let probe = Cluster::with_options(ClusterOptions { request_timeout: opts.request_timeout.min(Duration::from_secs(10)), ..opts });
    let status = probe.status();
    let ok = status["connected"] == json!(true);
    let detail = if ok {
        format!("srvman at {addr} answered; {} server(s) listed", status["servers"].as_array().map_or(0, |a| a.len()))
    } else {
        status["error"].as_str().unwrap_or("no answer").to_owned()
    };
    vec![TestStep { name: "reach srvman".into(), ok, detail }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    fn settings() -> Arc<Settings> {
        let s = Settings::in_memory(Arc::new(|_| None));
        register(&s);
        s
    }

    #[test]
    fn defaults_match_the_built_in_values() {
        let s = settings();
        assert_eq!(live_limits(&s), LiveLimits::default());
        assert_eq!(cluster_options(&s), ClusterOptions::default());
        assert_eq!(sweep_limits(&s), sweep::Limits::default());
        assert_eq!(assistant_settings(&s).unwrap(), ezt_agent::settings::Settings::default());
        assert_eq!(s.str(SERVER, "host"), DEFAULT_HOST);
        assert_eq!(max_file_bytes(&s), 256 * 1024);
    }

    #[test]
    fn changes_reach_the_live_manager_and_the_cluster() {
        let s = settings();
        let dir = tempfile::tempdir().unwrap();
        let live = live::Manager::open(dir.path()).unwrap();
        let cluster = Cluster::new(None);
        wire(&s, live.clone(), cluster.clone());
        let mut m = Map::new();
        m.insert("max_running".into(), json!(2));
        m.insert("max_bars".into(), json!(500));
        s.update(LIMITS, &m).unwrap();
        assert_eq!((live.limits().max_running, live.limits().max_bars), (2, 500));
        assert_eq!(live.simulated_costs(), SimulatedCosts::default());
        let mut m = Map::new();
        m.insert("fee_bps".into(), json!(1.5));
        m.insert("slippage_bps".into(), json!(2));
        m.insert("fill".into(), json!("next_open"));
        s.update(SIMULATED, &m).unwrap();
        assert_eq!(live.simulated_costs(), SimulatedCosts { fee_bps: 1.5, slippage_bps: 2.0, fill: FillRule::NextOpen });
        m.insert("fill".into(), json!("tomorrow"));
        assert!(s.update(SIMULATED, &m).is_err());
        m.insert("fill".into(), json!("same_close"));
        m.insert("slippage_bps".into(), json!(-1));
        assert!(s.update(SIMULATED, &m).is_err());
        let mut m = Map::new();
        m.insert("srvman".into(), json!("127.0.0.1:1"));
        m.insert("build_timeout_secs".into(), json!(60));
        s.update(CLUSTER, &m).unwrap();
        assert_eq!(cluster.addr().as_deref(), Some("127.0.0.1:1"));
        assert_eq!(cluster.options().build_timeout, Duration::from_secs(60));
        let t = s.test(CLUSTER, None).unwrap();
        assert_eq!(t["ok"], false, "nothing listens on port 1: {t}");
        live.shutdown();
    }
}
