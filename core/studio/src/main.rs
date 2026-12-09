//! `ezt-studio`: the Strategy Studio server. Run it, open the printed URL.

use actix_web::{web, App, HttpServer};
use clap::Parser;
use ezt_agent::compiler::Checker;
use ezt_agent::llm::{Anthropic, Options};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use studio::config;
use studio::server::{self, AppState, SharedLlm};
use studio::settings::Settings;

/// Model used when neither Settings, the command line nor EZT_AGENT_MODEL names one.
const DEFAULT_MODEL: &str = "claude-opus-5-5";

/// Command-line flags override what is saved in Settings (and the page shows them as locked).
/// Everything here can also be set in the Settings page or through the environment variable
/// that Settings lists for it; see docs/settings.md.
#[derive(Parser)]
#[command(name = "ezt-studio", version, about = "A browser editor for SML strategies: live diagnostics, state diagrams, backtests, tests and AI assist", long_about = None)]
struct Args {
    /// Workspace directory holding your .sm strategies and .test.json files (created and filled with examples if new).
    /// Settings are kept in its .studio folder unless --db-url is given.
    #[arg(long, default_value = "strategies")]
    dir: PathBuf,

    /// Keep settings in the platform database, shared with the servers, instead of the workspace:
    /// a URL without the password, e.g. mysql://ez@127.0.0.1:3306/eztrading. The password comes from
    /// EZTRADING_DB_PASSWORD or a password_file in the URL; secrets need EZTRADING_MASTER_KEY.
    /// See docs/database.md.
    #[arg(long, env = "EZTRADING_DB_URL")]
    db_url: Option<String>,

    /// Address to listen on (default 127.0.0.1). Keep it on loopback unless you know what you are doing.
    #[arg(long)]
    host: Option<String>,

    /// Port to listen on (default 8787)
    #[arg(long)]
    port: Option<u16>,

    /// Extra Host header name to accept (needed behind a reverse proxy). May be repeated.
    #[arg(long = "allow-host")]
    allow_host: Vec<String>,

    /// Path to the SML compiler (`compile`). Defaults to the one next to this binary, then PATH.
    #[arg(long)]
    compiler: Option<PathBuf>,

    /// Directory with the SML standard library (default package/libs)
    #[arg(long)]
    stdlib: Option<PathBuf>,

    /// Claude model used by the AI features
    #[arg(long)]
    model: Option<String>,

    /// Reasoning effort for the AI features: low, medium, high, xhigh or max
    #[arg(long)]
    effort: Option<String>,

    /// Address of the cluster's service manager (srvman), e.g. 127.0.0.1:2022, to deploy strategies to the server cluster
    #[arg(long)]
    srvman: Option<String>,

    /// Turn the AI features off even if an API key is configured
    #[arg(long)]
    no_ai: bool,

    /// Allow deployments to trade through brokerage connections that use real money (environment "live").
    /// Each such deployment additionally needs typed confirmation and order/position value limits.
    #[arg(long)]
    allow_live: bool,

    /// Import brokerage mappings and connections from a JSON file (`eztrading-config` format), or
    /// from every .json file in a folder, before starting: into the database with --db-url, into
    /// the workspace otherwise. They replace ones of the same name. Nothing is built in: see
    /// examples/brokers/ and docs/brokers.md. May be repeated.
    #[arg(long = "import", value_name = "PATH")]
    import: Vec<PathBuf>,
}

fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.parse::<std::net::IpAddr>().map_or(false, |ip| ip.is_loopback())
}

fn other(e: impl ToString) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, e.to_string())
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let args = Args::parse();
    server::prepare_workspace(&args.dir)?;

    let env: studio::settings::EnvFn = Arc::new(|name: &str| std::env::var(name).ok());
    let db_cfg = match &args.db_url {
        Some(url) => Some(com::db::DbConfig::from_url(url).and_then(|c| c.normalized()).map_err(other)?),
        None => None,
    };
    let settings = match &db_cfg {
        Some(cfg) => studio::db_settings::open_in_database(cfg, env.clone()).map_err(other)?,
        None => Settings::open(&args.dir, env.clone()).map_err(other)?,
    };
    println!("Settings are kept in {}", settings.storage());
    config::register(&settings, DEFAULT_MODEL);
    studio::db_settings::register(&settings).map_err(other)?;
    let flag = |section: &str, key: &str, value: serde_json::Value| settings.set_override(section, key, value, "command line");
    if let Some(h) = &args.host {
        flag(config::SERVER, "host", json!(h));
    }
    if let Some(p) = args.port {
        flag(config::SERVER, "port", json!(p));
    }
    if !args.allow_host.is_empty() {
        flag(config::SERVER, "allowed_hosts", json!(args.allow_host));
    }
    if let Some(c) = &args.compiler {
        flag(config::COMPILER, "compiler", json!(c.display().to_string()));
    }
    if let Some(d) = &args.stdlib {
        flag(config::COMPILER, "stdlib", json!(d.display().to_string()));
    }
    if let Some(m) = &args.model {
        flag(config::ASSISTANT, "model", json!(m));
    }
    if let Some(e) = &args.effort {
        flag(config::ASSISTANT, "effort", json!(e));
    }
    if let Some(a) = &args.srvman {
        flag(config::CLUSTER, "srvman", json!(a));
    }
    if args.no_ai {
        flag(config::ASSISTANT, "enabled", json!(false));
    }

    let host = settings.str(config::SERVER, "host");
    let port = u16::try_from(settings.int(config::SERVER, "port")).unwrap_or(config::DEFAULT_PORT);
    // Settings can be changed from the page only on loopback, unless a token guards them.
    let token = std::env::var("EZT_SETTINGS_TOKEN").ok().filter(|t| !t.trim().is_empty());
    settings.set_write_policy(is_loopback(&host), token);

    let stdlib = PathBuf::from(settings.opt_str(config::COMPILER, "stdlib").unwrap_or_else(|| config::DEFAULT_STDLIB.into()));
    let stdlib_text = std::fs::read_to_string(stdlib.join("std.sm")).unwrap_or_else(|e| {
        eprintln!("warning: cannot read {}: {e} (run from the repository root, or set the standard library folder in Settings or with --stdlib); the AI features need it", stdlib.join("std.sm").display());
        String::new()
    });
    let compiler = settings.opt_str(config::COMPILER, "compiler").map(PathBuf::from);
    let check_timeout = Duration::from_secs(settings.int(config::COMPILER, "check_timeout_secs").max(1) as u64);
    let checker = Arc::new(Checker::new(Checker::locate_compiler(compiler.as_deref()), stdlib.clone()).with_timeout(check_timeout));

    let model = settings.opt_str(config::ASSISTANT, "model").unwrap_or_else(|| DEFAULT_MODEL.into());
    let (llm, llm_note): (Option<SharedLlm>, String) = if !settings.bool(config::ASSISTANT, "enabled") {
        (None, "AI features are turned off (Settings or --no-ai).".into())
    } else {
        match settings.opt_str(config::ASSISTANT, "api_key") {
            None => (None, "No Anthropic API key is configured. Add one in Settings (AI assistant) or set ANTHROPIC_API_KEY, then restart Studio.".into()),
            Some(key) => {
                let opts = Options {
                    base_url: settings.opt_str(config::ASSISTANT, "base_url").unwrap_or_else(|| Options::default().base_url),
                    max_tokens: settings.int(config::ASSISTANT, "max_tokens").clamp(256, u32::MAX as i64) as u32,
                    timeout: Duration::from_secs(settings.int(config::ASSISTANT, "timeout_secs").max(5) as u64),
                };
                let effort = settings.opt_str(config::ASSISTANT, "effort");
                let m = model.clone();
                // The client is built on a blocking thread: reqwest's blocking client must not be
                // created (or dropped) inside the async runtime.
                match web::block(move || Anthropic::new(&key, &m, effort, opts)).await {
                    Ok(Ok(client)) => (Some(Arc::new(client)), String::new()),
                    Ok(Err(e)) => (None, e),
                    Err(e) => (None, format!("could not start the AI client: {e}")),
                }
            }
        }
    };

    // Mappings are records in the database (or files in the workspace without one); brokerage
    // connections are a section of Settings.
    let brokers = match &db_cfg {
        Some(cfg) => studio::brokers::Brokers::in_database(cfg, settings.clone(), args.allow_live).map_err(other)?,
        None => studio::brokers::Brokers::from_process_env(&args.dir, settings.clone(), args.allow_live),
    };
    for path in &args.import {
        let docs = studio::config_store::read_import(path, brokers.max_document_bytes()).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let r = brokers.import_files(&docs);
        println!("Imported from {}: {} mapping(s), {} connection(s)", path.display(), r.mappings.len(), r.connections.len());
        for e in &r.errors {
            eprintln!("warning: not imported: {e}");
        }
    }
    if brokers.list().is_empty() && brokers.mappings().is_empty() && args.dir.join("brokers").is_dir() {
        eprintln!(
            "note: brokerage setups are no longer read from {0}; import them once with --import {0}/mappings --import {0}, or set them up in Settings",
            args.dir.join("brokers").display()
        );
    }
    let brokers = Arc::new(brokers);
    let connections = brokers.list();
    if !connections.is_empty() {
        println!("Brokerage connections: {}", connections.iter().map(|b| format!("{}{}", b.name, if b.ready { "" } else { " (not ready)" })).collect::<Vec<_>>().join(", "));
    }
    if args.allow_live {
        eprintln!("warning: --allow-live is on: deployments may trade real money through connections whose environment is \"live\".");
    }
    // Restoring may talk to a brokerage (blocking HTTP), so it must not run on the async worker.
    // The limits are set before anything is restored so that the saved ones apply from the start.
    let dir = args.dir.clone();
    let inference = Arc::new(studio::inference_db::registry(&args.dir, db_cfg.as_ref(), env.clone()).map_err(other)?);
    println!("AI connections are kept in {}", inference.storage());
    let ai_connections = inference.connections();
    if !ai_connections.is_empty() {
        println!("AI connections: {}", ai_connections.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", "));
    }
    let limits = config::live_limits(&settings);
    // Market-data providers are records in the database: the platform's with --db-url, otherwise
    // a SQLite database in the workspace. Nothing is built in.
    let data_db = match &args.db_url {
        Some(url) => com::db::DbConfig::from_url(url).and_then(|c| c.normalized()).map_err(other)?,
        None => studio::data_store::workspace_db(&args.dir).map_err(other)?,
    };
    let data = Arc::new(studio::data_store::database(&data_db).map_err(other)?);
    println!("Market-data providers are kept in {}", data.config().describe());
    let live_manager = web::block(move || studio::live::Manager::open_full(&dir, brokers, inference, limits, data))
        .await
        .map_err(other)?
        .map_err(other)?;
    let restored = live_manager.list();
    if !restored.is_empty() {
        let running = restored.iter().filter(|d| d.status == studio::live::Status::Running).count();
        println!("Restored {} deployment(s); {running} running", restored.len());
    }
    let cluster = studio::cluster::Cluster::with_options(config::cluster_options(&settings));
    config::wire(&settings, live_manager.clone(), cluster.clone());

    let state = web::Data::new(AppState {
        dir: args.dir.clone(),
        checker,
        llm,
        llm_note,
        model,
        stdlib: stdlib_text,
        allowed_hosts: settings.list(config::SERVER, "allowed_hosts"),
        live: live_manager.clone(),
        cluster,
        settings: settings.clone(),
    });

    let url = format!("http://{}:{}/", if host == "0.0.0.0" { "localhost" } else { &host }, port);
    println!("Strategy Studio is running at {url}");
    println!("Workspace: {}", args.dir.display());
    if !is_loopback(&host) {
        eprintln!("warning: listening on {host}; Studio has no login and can run AI requests with your API key. Keep it on loopback or put it behind an authenticating proxy.");
        if !settings.needs_token() {
            eprintln!("note: Settings are read-only from the page while Studio listens beyond loopback. Set EZT_SETTINGS_TOKEN to allow changes with that token.");
        }
    }
    let result = HttpServer::new(move || App::new().configure(|c| server::configure(c, state.clone())))
        .bind((host.as_str(), port))?
        .run()
        .await;
    // Stop the deployment threads; their state is already on disk and they resume on the next start.
    live_manager.shutdown();
    result
}
