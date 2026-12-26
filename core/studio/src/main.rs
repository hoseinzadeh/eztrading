//! `ezt-studio`: the Strategy Studio server. Run it, open the printed URL.

use actix_web::middleware::from_fn;
use actix_web::{web, App, HttpServer};
use clap::Parser;
use ezt_agent::compiler::Checker;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use studio::config;
use studio::server::{self, AppState};
use studio::settings::Settings;

/// Command-line flags override what is saved in Settings (and the page shows them as locked).
/// Everything here can also be set in the Settings page or through the environment variable
/// that Settings lists for it; see docs/settings.md.
#[derive(Parser)]
#[command(name = "ezt-studio", version, about = "A browser editor for SML strategies: live diagnostics, state diagrams, backtests, tests and AI assist", long_about = None)]
struct Args {
    /// Check a strategy file and print its problems, one per line, then exit: status 1 if
    /// there are errors. It finds what the page shows as you type, misspelt fields and
    /// methods included. May be repeated.
    #[arg(long, value_name = "FILE")]
    check: Vec<PathBuf>,
    /// Replay every saved deployment and print what each one holds, then exit. Writes and sends
    /// nothing: run the old and the new version on a copy of the workspace and compare.
    #[arg(long)]
    replay_report: bool,
    /// Create the first account (the owner) with this name, reading its password from standard
    /// input, then exit. Use it on a server, so that no one else can create it first.
    #[arg(long, value_name = "NAME")]
    create_owner: Option<String>,
    /// Exit with status 0 if there is at least one account and 1 if there is none, then exit
    /// (for scripts; reads the database with --db-url).
    #[arg(long)]
    has_accounts: bool,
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

    /// AI connection the assistant uses, overriding the one chosen in Settings.
    /// Connections are set up in Settings under AI connections.
    #[arg(long = "assistant-connection")]
    assistant_connection: Option<String>,

    /// Model the assistant asks for, overriding Settings (empty there = the connection's own model)
    #[arg(long)]
    model: Option<String>,

    /// Reasoning effort for the assistant, overriding Settings; sent only to providers whose mapping names an effort setting
    #[arg(long)]
    effort: Option<String>,

    /// Address of the cluster's service manager (srvman), e.g. 127.0.0.1:2022, to deploy strategies to the server cluster
    #[arg(long)]
    srvman: Option<String>,

    /// Turn the AI features off even if an AI connection is set up
    #[arg(long)]
    no_ai: bool,

    /// Allow deployments to trade through brokerage connections that use real money (environment "live").
    /// Each such deployment additionally needs typed confirmation and order/position value limits.
    #[arg(long, conflicts_with = "paper_only")]
    allow_live: bool,

    /// Paper trading only: every deployment is a paper run, which trades only on the simulated
    /// account or through a sandbox (paper) connection, never through one whose hosts take real money,
    /// and saves its results in the database day by day (see docs/paper-trading.md).
    #[arg(long)]
    paper_only: bool,

    /// Import brokerage mappings and connections from a JSON file (`eztrading-config` format), or
    /// from every .json file in a folder, before starting: into the database with --db-url, into
    /// the workspace otherwise. They replace ones of the same name. Nothing is built in: see
    /// examples/brokers/ and docs/brokers.md. May be repeated.
    #[arg(long = "import", value_name = "PATH")]
    import: Vec<PathBuf>,

    /// Turn sign-in off: anyone who can reach the page uses the workspace. For scripts, or a
    /// machine only you use. By default each person signs in and has their own settings.
    #[arg(long)]
    no_login: bool,
}

fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.parse::<std::net::IpAddr>().map_or(false, |ip| ip.is_loopback())
}

/// Prints the problems of strategy files as `file:line:column: error: message`. True if none is an error.
fn check_files(files: &[PathBuf]) -> std::io::Result<bool> {
    let mut good = true;
    for file in files {
        let source = std::fs::read_to_string(file).map_err(|e| other(format!("{}: {e}", file.display())))?;
        let problems = match studio::model::parse(&source) {
            Ok(s) => studio::analyze::analyze(&s),
            Err(d) => vec![d],
        };
        for d in &problems {
            println!("{}:{}:{}: {}: {}", file.display(), d.line, d.col, format!("{:?}", d.severity).to_lowercase(), d.message);
        }
        let errors = problems.iter().any(|d| d.severity == studio::model::Severity::Error);
        if !errors {
            println!("{}: no errors", file.display());
        }
        good &= !errors;
    }
    Ok(good)
}

/// What this program makes of every account's saved deployments (see `live::replay_report`).
fn replay_report(dir: &std::path::Path) -> serde_json::Value {
    let env: studio::settings::EnvFn = Arc::new(|name: &str| std::env::var(name).ok());
    let mut out = serde_json::Map::new();
    out.insert("owner".into(), serde_json::json!(studio::live::replay_report(dir, env.clone())));
    let mut others: Vec<_> = std::fs::read_dir(dir.join(".users")).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    others.sort();
    for user in others {
        let name = user.file_name().unwrap_or_default().to_string_lossy().into_owned();
        // A removed account's folder starts with a dot: nothing of it runs.
        if !name.starts_with('.') {
            out.insert(name, serde_json::json!(studio::live::replay_report(&user, Arc::new(|_: &str| None))));
        }
    }
    out.into()
}

fn other(e: impl ToString) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, e.to_string())
}

/// The accounts: in the database with --db-url (moving any in the workspace's .auth folder there
/// the first time), otherwise in that folder.
fn open_accounts(args: &Args) -> std::io::Result<studio::accounts::Accounts> {
    match &args.db_url {
        Some(url) => {
            let cfg = com::db::DbConfig::from_url(url).and_then(|c| c.normalized()).map_err(other)?;
            let (accounts, moved) = studio::accounts::Accounts::open_in_database(&args.dir, &cfg).map_err(other)?;
            if moved > 0 {
                println!("Moved {moved} account(s) from {} into the database; the old files are kept as *.json.moved", args.dir.join(".auth").display());
            }
            Ok(accounts)
        }
        None => studio::accounts::Accounts::open(&args.dir).map_err(other),
    }
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let args = Args::parse();
    if !args.check.is_empty() {
        std::process::exit(if check_files(&args.check)? { 0 } else { 1 });
    }
    if args.replay_report {
        println!("{}", serde_json::to_string_pretty(&replay_report(&args.dir)).map_err(other)?);
        return Ok(());
    }
    if args.has_accounts {
        server::prepare_workspace(&args.dir)?;
        std::process::exit(if open_accounts(&args)?.is_empty() { 1 } else { 0 });
    }
    if let Some(name) = &args.create_owner {
        server::prepare_workspace(&args.dir)?;
        let mut password = String::new();
        std::io::stdin().read_line(&mut password)?;
        let accounts = open_accounts(&args)?;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        accounts.create_first(name, password.trim_end_matches(['\r', '\n']), now).map_err(other)?;
        println!("Created the owner account {name}.");
        return Ok(());
    }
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
    config::register(&settings);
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
    if let Some(c) = &args.assistant_connection {
        flag(config::ASSISTANT, "connection", json!(c));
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
    settings.set_write_policy(is_loopback(&host), token.clone());

    let stdlib = PathBuf::from(settings.opt_str(config::COMPILER, "stdlib").unwrap_or_else(|| config::DEFAULT_STDLIB.into()));
    let stdlib_text = std::fs::read_to_string(stdlib.join("std.sm")).unwrap_or_else(|e| {
        eprintln!("warning: cannot read {}: {e} (run from the repository root, or set the standard library folder in Settings or with --stdlib); the AI features need it", stdlib.join("std.sm").display());
        String::new()
    });
    let compiler = settings.opt_str(config::COMPILER, "compiler").map(PathBuf::from);
    let check_timeout = Duration::from_secs(settings.int(config::COMPILER, "check_timeout_secs").max(1) as u64);
    let checker = Arc::new(Checker::new(Checker::locate_compiler(compiler.as_deref()), stdlib.clone()).with_timeout(check_timeout));

    if let Err(e) = config::assistant_settings(&settings) {
        eprintln!("note: {e}");
    }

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
    let (inference, ai_db) = studio::inference_db::open_registry(&args.dir, db_cfg.as_ref(), env.clone()).map_err(other)?;
    let inference = Arc::new(inference);
    println!("AI connections are kept in {}", inference.storage());
    let ai_connections = inference.connections();
    if !ai_connections.is_empty() {
        println!("AI connections: {}", ai_connections.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", "));
    }
    let limits = config::live_limits(&settings);
    // Market-data providers are records in the database: the platform's with --db-url, otherwise
    // a SQLite database in the workspace. Nothing is built in.
    let data = Arc::new(match &args.db_url {
        Some(url) => {
            let db = com::db::DbConfig::from_url(url).and_then(|c| c.normalized()).map_err(other)?;
            studio::data_store::database(&db).map_err(other)?
        }
        None => studio::data_store::workspace(&args.dir).map_err(other)?,
    });
    println!("Market-data providers are kept in {}", data.config().describe());
    // Paper runs keep their results next to the providers: the platform database, or the workspace's own.
    let data_db = match &args.db_url {
        Some(url) => com::db::DbConfig::from_url(url).and_then(|c| c.normalized()).map_err(other)?,
        None => studio::data_store::workspace_db(&args.dir).map_err(other)?,
    };
    let results = Arc::new(studio::paper::PaperResults::open(&data_db).map_err(other)?);
    println!("Paper-trading results are kept in {}", results.describe());
    let live_manager = web::block(move || studio::live::Manager::open_full(&dir, brokers, inference, limits, data))
        .await
        .map_err(other)?
        .map_err(other)?;
    live_manager.set_results(results);
    if args.paper_only {
        live_manager.set_paper_only(true);
        println!("Paper trading only: every deployment trades on the simulated account or a sandbox connection.");
    }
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
        stdlib: stdlib_text,
        allowed_hosts: settings.list(config::SERVER, "allowed_hosts"),
        live: live_manager.clone(),
        cluster,
        settings: settings.clone(),
        ai_db,
        calendars: Default::default(),
    });
    state.runs().tidy(None);

    // With sign-in, the owner uses this workspace and everyone else gets one of their own.
    let auth = if args.no_login {
        None
    } else {
        let accounts = open_accounts(&args)?;
        println!("Accounts are kept in {}", accounts.storage());
        let shared = studio::workspace::Shared {
            checker: state.checker.clone(),
            stdlib: state.stdlib.clone(),
            allowed_hosts: state.allowed_hosts.clone(),
            settings_writable: is_loopback(&host),
            settings_token: token,
            no_ai: args.no_ai,
            cluster: state.cluster.clone(),
            db: db_cfg.clone(),
        };
        let auth = studio::auth::Auth::new(accounts, &args.dir, state.clone(), Box::new(move |name: &str, dir: &std::path::Path| studio::workspace::open(name, dir, &shared)));
        let a = auth.clone();
        for problem in web::block(move || a.open_all()).await.map_err(other)? {
            eprintln!("warning: {problem}");
        }
        Some(auth)
    };

    // `localhost` rather than 127.0.0.1: passkeys only work on a host name.
    let url = format!("http://{}:{}/", if host == "0.0.0.0" || host == "127.0.0.1" { "localhost" } else { &host }, port);
    println!("Strategy Studio is running at {url}");
    println!("Workspace: {}", args.dir.display());
    if !is_loopback(&host) {
        if auth.is_some() {
            eprintln!("warning: listening on {host} over plain HTTP: passwords can be read on the network. Put Studio behind an HTTPS proxy.");
        } else {
            eprintln!("warning: listening on {host} with --no-login; anyone who can reach it can use Studio and your API keys.");
        }
        if !settings.needs_token() {
            eprintln!("note: Settings are read-only from the page while Studio listens beyond loopback. Set EZT_SETTINGS_TOKEN to allow changes with that token.");
        }
    }
    match &auth {
        Some(a) if a.accounts.is_empty() => println!("Open it to create your account."),
        Some(_) => println!("Sign in with your account."),
        None => println!("Sign-in is off (--no-login)."),
    }
    // Trading calendars that follow a provider: looked at now, and then every hour.
    let (owner, accounts) = (state.clone(), auth.clone());
    actix_web::rt::spawn(async move {
        loop {
            let all = accounts.as_ref().map_or_else(|| vec![owner.clone()], |a| a.workspaces());
            let _ = web::block(move || all.iter().for_each(|s| studio::calendar_fill::refresh_due(s, studio::calendar_fill::now()))).await;
            actix_web::rt::time::sleep(std::time::Duration::from_secs(3_600)).await;
        }
    });

    let result = match auth.clone() {
        Some(auth) => {
            let auth = web::Data::new(auth);
            HttpServer::new(move || {
                App::new()
                    .wrap(from_fn(studio::auth::gate))
                    .app_data(auth.clone())
                    .configure(studio::auth::routes)
                    .configure(|c| server::configure(c, state.clone()))
            })
            .bind((host.as_str(), port))?
            .run()
            .await
        }
        None => HttpServer::new(move || App::new().configure(|c| server::configure(c, state.clone()))).bind((host.as_str(), port))?.run().await,
    };
    // Stop the deployment threads; their state is already on disk and they resume on the next start.
    live_manager.shutdown();
    if let Some(a) = auth {
        a.shutdown();
    }
    result
}
