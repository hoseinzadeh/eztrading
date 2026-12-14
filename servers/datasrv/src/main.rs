mod datasrv;
mod providers;
use clap::Parser;
use com::data::provider::HISTORY_SIZE;
use com::data::search::Interval;
use com::{failed, net::Server, status::Status};
use ezt_data::Registry;
use providers::generic::Generic;
use std::sync::Arc;

/// The Data Server (DataSrv) for managing data
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// The IP address of DataSrv (e.g., "127.0.0.1:2020")
    #[arg(long, default_value_t = String::from("127.0.0.1:2020"))]
    ip: String,

    #[command(flatten)]
    db: com::db::DbArgs,

    /// The workspace directory
    #[arg(short, long, default_value_t = String::from("/tmp/eztrading"))]
    workspace: String,

    /// The market-data provider: the name of one saved in the database (imported or added in
    /// Studio's settings). There is no default.
    #[arg(long, env = "EZT_DATA_PROVIDER")]
    provider: String,

    /// Import a file into the database before starting (repeatable): an import file
    /// (`"format": "eztrading-config"`) or a JSON file with one mapping or a list. It replaces a
    /// provider of the same name. Import files can't name environment variables or files.
    #[arg(long = "import", value_name = "FILE")]
    import: Vec<String>,

    /// Bar sizes to keep, comma-separated (e.g. "1min,5min,1h,1day"). Default: every
    /// size the provider serves.
    #[arg(long)]
    bar_sizes: Option<String>,

    /// Bars kept per symbol and bar size
    #[arg(long, default_value_t = HISTORY_SIZE)]
    history_bars: usize,

    /// Seconds between price polls, for providers without a stream (default: the mapping's)
    #[arg(long)]
    poll_secs: Option<u64>,

    /// Read an API key from a file on this machine: NAME=/absolute/path (repeatable)
    #[arg(long = "key-file", value_name = "NAME=PATH")]
    key_file: Vec<String>,

    /// Read an API key from another environment variable: NAME=VARIABLE (repeatable)
    #[arg(long = "key-env", value_name = "NAME=VARIABLE")]
    key_env: Vec<String>,

    /// No longer used: API keys are not passed on the command line
    #[arg(long, short('k'), hide = true)]
    apikey: Option<String>,

    /// Symbols to stream in real time (comma-separated, e.g. "AAPL,MSFT"). Required.
    #[arg(long, env = "EZT_DATA_SYMBOLS", default_value_t = String::new())]
    symbols: String,

    /// Address the data server's own websocket listens on (clients get live prices there).
    /// Use 0.0.0.0:PORT to accept connections from other machines.
    #[arg(long, env = "EZT_DATASRV_WS_ADDR", default_value_t = String::from("127.0.0.1:9231"))]
    ws_addr: String,

    /// Seconds to wait before reconnecting after the provider's live feed fails
    #[arg(long, env = "EZT_DATASRV_RECONNECT_SECS", default_value_t = 5)]
    reconnect_secs: u64,

    /// TLS certificate for the data server's own websocket
    #[arg(long, default_value_t = String::from("secret/cert.pem"))]
    cert: String,

    /// TLS key for the data server's own websocket
    #[arg(long, default_value_t = String::from("secret/key.rsa"))]
    key: String,

    /// The IP address of SrvMan (e.g., "127.0.0.1:2030")
    #[arg(long)]
    srvman: Option<String>,

    /// An id assigned by the SrvMan (required when using `srvman`)
    #[arg(long)]
    id: Option<usize>,
}

fn main() -> Result<(), Status> {
    let args = Args::parse();
    if args.apikey.is_some() {
        return Err(failed!("--apikey was removed. Use --key-file NAME=/path or --key-env NAME=VARIABLE, or set where the key comes from in Studio's settings; see docs/data-providers.md"));
    }
    // Provider mappings and key settings live in the platform database; saved key values are
    // encrypted there with the master key (EZTRADING_MASTER_KEY or its file or command).
    let config: ezt_data::Config = com::db::DataConfig::open(&args.db.config()?)?;
    let mut keys = ezt_data::Keys::from_process_env().with_store(ezt_data::SecretStore::new(config.clone()));
    // Keys the operator pointed at explicitly (names, paths and variable names only; never values).
    for (arg, from_file) in args.key_file.iter().map(|a| (a, true)).chain(args.key_env.iter().map(|a| (a, false))) {
        let (name, at) = arg.split_once('=').filter(|(n, a)| ezt_data::spec::valid_key_name(n) && !a.is_empty()).ok_or_else(|| {
            failed!(format!("`{arg}`: write {} as NAME={}", if from_file { "--key-file" } else { "--key-env" }, if from_file { "/absolute/path" } else { "VARIABLE" }))
        })?;
        let value = if from_file {
            ezt_data::keys::read_secret_file(at).ok_or_else(|| failed!(format!("cannot read the key file for {name} (it must be an absolute path to a readable file of at most 16 KiB)")))?
        } else {
            std::env::var(at).ok().filter(|v| !v.trim().is_empty()).ok_or_else(|| failed!(format!("the environment variable {at} (for {name}) is not set")))?
        };
        keys = keys.with_explicit(name, value.trim());
    }
    let registry = Registry::new(config, keys);
    for file in &args.import {
        let names = registry.import_file(std::path::Path::new(file)).map_err(|e| failed!(e))?;
        println!("Imported data provider(s): {}", names.join(", "));
    }
    // What was chosen from Studio or the command line, over what this server was started with.
    let chosen = registry.config().get(ezt_data::config::DATA_SERVER, ezt_data::config::DATA_SERVER_NAME).map_err(|e| failed!(e))?;
    let (provider, symbols) = match &chosen {
        Some(c) => {
            let provider = c["provider"].as_str().unwrap_or_default().to_owned();
            let symbols = c["symbols"].as_array().into_iter().flatten().filter_map(|s| s.as_str()).collect::<Vec<_>>().join(",");
            println!("Using the chosen provider `{provider}` for {symbols} (`cli dataserver reset` goes back to system.toml)");
            (provider, symbols)
        }
        None => (args.provider.clone(), args.symbols.clone()),
    };
    let spec = registry.spec(&provider).map_err(|e| failed!(e))?;
    let sizes: Vec<Interval> = match &args.bar_sizes {
        Some(list) => list
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Interval::parse(s).ok_or_else(|| failed!(format!("`{s}` is not a bar size (examples: 1min, 1h, 1day)"))))
            .collect::<Result<_, _>>()?,
        None => spec.native_sizes(),
    };
    if symbols.split(',').all(|s| s.trim().is_empty()) {
        return Err(failed!("--symbols is required: the symbols to stream, e.g. --symbols AAPL,MSFT"));
    }
    if args.history_bars == 0 {
        return Err(failed!("--history-bars must be at least 1"));
    }
    if !(1..=3600).contains(&args.reconnect_secs) {
        return Err(failed!("--reconnect-secs must be between 1 and 3600"));
    }
    let ws_addr: std::net::SocketAddr = args
        .ws_addr
        .parse()
        .map_err(|_| failed!(format!("--ws-addr `{}` is not an address like 127.0.0.1:9231", args.ws_addr)))?;
    let reconnect = std::time::Duration::from_secs(args.reconnect_secs);
    let workspace = format!("{}/{}", args.workspace, provider);
    let (history, poll) = (args.history_bars, args.poll_secs);
    let name = provider.clone();
    let make: datasrv::MakeProvider<Generic> = Arc::new(move || {
        let source = registry.open(&name).map_err(|e| failed!(e.message))?;
        Ok(Generic::new(workspace.clone(), Arc::new(source), sizes.clone(), history, poll, reconnect))
    });
    let socket = com::listen!(&args.ip).expect("Listener failed to bind");
    let mut datasrv = datasrv::DataSrv::<Generic>::new(
        socket,
        args.srvman.map(|a| (a, args.id.expect("id is required"))),
        make,
        symbols.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect(),
        &args.cert, &args.key, ws_addr
    )?;

    datasrv.start();

    Ok(())
}
