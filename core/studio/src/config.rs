//! Studio's own settings sections (server, limits, cluster, AI assistant, compiler) and how
//! their values reach the parts of Studio that use them.
//!
//! Other parts of the platform register their own sections the same way: see
//! [`crate::settings`] and `docs/settings.md`.

use crate::cluster::{Cluster, ClusterOptions};
use crate::live::{self, LiveLimits};
use crate::settings::{Field, Resolved, Section, Settings, TestStep};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

pub const SERVER: &str = "server";
pub const LIMITS: &str = "limits";
pub const CLUSTER: &str = "cluster";
pub const ASSISTANT: &str = "assistant";
pub const COMPILER: &str = "compiler";

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 8787;
pub const DEFAULT_STDLIB: &str = "package/libs";

/// Registers Studio's sections. `default_model` is the AI model used when none is configured.
pub fn register(s: &Settings, default_model: &str) {
    s.register(
        Section::single(SERVER, "Studio server", vec![
            Field::text("host", "Listen address").default(DEFAULT_HOST).restart()
                .help("Keep it on loopback (127.0.0.1). Studio has no login: on any other address anyone who can reach it can use it, and settings become read-only unless EZT_SETTINGS_TOKEN is set."),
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
            Field::integer("max_prompt_chars", "Longest AI prompt (characters)").default(8000).range(100.0, 1_000_000.0),
            Field::integer("max_deployments", "Deployments kept").default(d.max_deployments as i64).range(1.0, 100_000.0),
            Field::integer("max_running", "Deployments running at once").default(d.max_running as i64).range(1.0, 10_000.0)
                .help("Each running deployment uses one thread."),
            Field::integer("max_bars", "Bars per deployment").default(d.max_bars as i64).range(1.0, 1_000_000_000.0)
                .help("A deployment finishes after this many bars."),
            Field::integer("max_events", "Activity events kept in memory per deployment").default(d.max_events as i64).range(100.0, 10_000_000.0)
                .help("Older events stay on disk."),
            Field::integer("max_feed_failures", "Feed failures in a row before pausing").default(d.max_feed_failures as i64).range(1.0, 100_000.0),
            Field::integer("max_strategy_kib", "Largest deployed strategy (KiB)").default((d.max_source_bytes / 1024) as i64).range(1.0, 10240.0),
        ])
        .description("Sizes and counts. Changes apply at once.")
        .order(20),
    );
    let c = ClusterOptions::default();
    s.register(
        Section::single(CLUSTER, "Server cluster", vec![
            Field::address("srvman", "Service manager (srvman)").env("EZT_SRVMAN").placeholder("127.0.0.1:2022")
                .help("host:port of the cluster's srvman. Leave empty to turn the cluster features off."),
            Field::integer("request_timeout_secs", "Request timeout (seconds)").default(c.request_timeout.as_secs() as i64).range(1.0, 3600.0),
            Field::integer("build_timeout_secs", "Build timeout (seconds)").default(c.build_timeout.as_secs() as i64).range(10.0, 86_400.0),
            Field::integer("max_tasks", "Deploy tasks kept").default(c.max_tasks as i64).range(1.0, 10_000.0),
            Field::integer("subscription_days", "Subscription length (days)").default(c.subscription_days).range(1.0, 36_500.0)
                .help("How long a strategy deployed from Studio stays subscribed."),
        ])
        .description("Studio as a client of the server cluster. Changes apply at once.")
        .order(30),
    );
    s.register(
        Section::single(ASSISTANT, "AI assistant", vec![
            Field::bool("enabled", "Use the AI features").default(true).restart(),
            Field::secret("api_key", "Anthropic API key").env("ANTHROPIC_API_KEY").restart()
                .help("Saved in the workspace's .studio/secrets.toml (owner-only), or type ${NAME} to read it from an environment variable."),
            Field::url("base_url", "API address").default("https://api.anthropic.com").env("ANTHROPIC_BASE_URL").restart()
                .help("Changing it clears a saved key, so a key is never sent to a new address by accident."),
            Field::text("model", "Model").default(default_model).env("EZT_AGENT_MODEL").restart(),
            Field::select("effort", "Reasoning effort", &["", "low", "medium", "high", "xhigh", "max"]).default("").env("EZT_AGENT_EFFORT").restart(),
            Field::integer("max_tokens", "Longest answer (tokens)").default(16_000).range(256.0, 1_000_000.0).restart(),
            Field::integer("timeout_secs", "Request timeout (seconds)").default(600).range(5.0, 3600.0).restart(),
        ])
        .description("The assistant that writes and fixes strategies in the editor. Changes apply after a restart.")
        .order(40),
    );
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

/// Keeps the live manager and the cluster client in step with Settings.
pub fn wire(s: &Settings, live: Arc<live::Manager>, cluster: Arc<Cluster>) {
    live.set_limits(live_limits(s));
    cluster.set_options(cluster_options(s));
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
        register(&s, "test-model");
        s
    }

    #[test]
    fn defaults_match_the_built_in_values() {
        let s = settings();
        assert_eq!(live_limits(&s), LiveLimits::default());
        assert_eq!(cluster_options(&s), ClusterOptions::default());
        assert_eq!(s.str(ASSISTANT, "model"), "test-model");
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
