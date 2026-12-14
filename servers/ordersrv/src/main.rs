use clap::Parser;
use ordersrv::{serve, Config, Service};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;

/// The order server: places bots' orders on brokerage accounts, and is the only program that
/// needs their credentials.
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// The accounts bots may trade on (see docs/orders.md)
    #[arg(long)]
    accounts: PathBuf,

    /// Where to listen. Requests carry a token but are not encrypted: keep this on a private
    /// network.
    #[arg(long, default_value = "127.0.0.1:2040")]
    listen: String,

    /// A file holding the token job servers must send (at least 16 characters)
    #[arg(long)]
    token_file: PathBuf,

    /// While this file exists nothing is bought (selling still works)
    #[arg(long)]
    halt_file: Option<PathBuf>,

    /// Permit connections that trade real money
    #[arg(long)]
    allow_live: bool,

    #[command(flatten)]
    db: com::db::DbArgs,
}

fn run(args: Args) -> Result<(), String> {
    let token = std::fs::read_to_string(&args.token_file).map_err(|e| format!("{}: {e}", args.token_file.display()))?.trim().to_owned();
    if token.len() < serve::MIN_TOKEN {
        return Err(format!("the token must be at least {} characters", serve::MIN_TOKEN));
    }
    let text = std::fs::read_to_string(&args.accounts).map_err(|e| format!("{}: {e}", args.accounts.display()))?;
    let config = Config::parse(&text, args.allow_live)?;
    for line in config.describe() {
        println!("account {line}");
    }
    let db = com::db::open(&args.db.config().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let env = |name: &str| std::env::var(name).ok();
    let resolve: ordersrv::Resolve = Arc::new(move |r| ezt_broker::env_only(&env)(r));
    let service = Arc::new(Service::open(config, db, resolve, args.halt_file.as_deref())?);
    let listener = TcpListener::bind(&args.listen).map_err(|e| format!("{}: {e}", args.listen))?;
    println!("order server on {}", args.listen);
    serve::serve(service, listener, token);
    Ok(())
}

fn main() {
    if let Err(e) = run(Args::parse()) {
        eprintln!("ordersrv: {e}");
        std::process::exit(1);
    }
}
