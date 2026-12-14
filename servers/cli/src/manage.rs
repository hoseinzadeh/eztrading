//! One-shot commands for the cluster's settings, e.g. `cli provider list`. They ask srvman, with
//! the cluster's Studio token, and print the answer.

use clap::{Args, Subcommand};
use com::net::{ConnectionInternal, Handshake, Packet, RecordsReq, SrvManRep, SrvManReq};
use ezt_data::remote::ProviderOp;
use ezt_data::KeySource;
use serde_json::Value;
use std::io::{BufRead, IsTerminal, Write};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

#[derive(Args, Debug)]
pub struct Access {
    /// The file holding the cluster's Studio token (or set EZT_CLUSTER_TOKEN to the token)
    #[arg(long, global = true, env = "EZT_CLUSTER_TOKEN_FILE")]
    token_file: Option<String>,
    /// Manage this user's providers instead of the admin's
    #[arg(long, global = true, default_value_t = 0)]
    user: u32,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Market-data providers kept on the cluster
    #[command(subcommand)]
    Provider(Provider),
    /// Where the cluster's bots get their prices
    #[command(subcommand)]
    Dataserver(Dataserver),
}

#[derive(Subcommand, Debug)]
pub enum Provider {
    /// The providers and whether each is ready
    List,
    /// One provider's mapping
    Show { name: String },
    /// Add or replace providers from a mapping or an import file
    Import { file: String },
    /// Remove a provider and its saved key
    Remove { name: String },
    /// Save a key: it is asked for (not shown), or read from the input when piped
    SetKey {
        name: String,
        key: String,
        /// Read it from this variable on the server instead (admin)
        #[arg(long, conflicts_with = "file")]
        env: Option<String>,
        /// Read it from this file on the server instead (admin)
        #[arg(long)]
        file: Option<String>,
    },
    /// Forget a saved key
    ClearKey { name: String, key: String },
    /// Ask the provider for one price
    Test { name: String, symbol: String },
    /// Let every user use it, without seeing its key
    Share { name: String },
    /// Stop sharing it
    Unshare { name: String },
}

#[derive(Subcommand, Debug)]
pub enum Dataserver {
    /// What was chosen here or in Studio
    Show,
    /// Use this provider and these symbols from the next cluster restart
    Use {
        provider: String,
        #[arg(long, required = true, value_delimiter = ',')]
        symbols: Vec<String>,
    },
    /// Go back to what system.toml says
    Reset,
}

/// A line from the input, without showing it when typed at a terminal.
fn read_key(name: &str) -> Result<String, String> {
    let typed = std::io::stdin().is_terminal();
    let echo = |on: bool| {
        let _ = std::process::Command::new("stty").arg(if on { "echo" } else { "-echo" }).status();
    };
    if typed {
        eprint!("{name}: ");
        let _ = std::io::stderr().flush();
        echo(false);
    }
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line);
    if typed {
        echo(true);
        eprintln!();
    }
    read.map_err(|e| format!("cannot read the key: {e}"))?;
    match line.trim() {
        "" => Err("no key was given".into()),
        key => Ok(key.to_owned()),
    }
}

fn op(command: &Command) -> Result<ProviderOp, String> {
    Ok(match command {
        Command::Provider(Provider::List) => ProviderOp::List,
        Command::Provider(Provider::Show { name }) => ProviderOp::Get { name: name.clone() },
        Command::Provider(Provider::Import { file }) => {
            let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?;
            ProviderOp::Import { document: Value::String(text) }
        }
        Command::Provider(Provider::Remove { name }) => ProviderOp::Remove { name: name.clone() },
        Command::Provider(Provider::SetKey { name, key, env, file }) => {
            let source = match (env, file) {
                (Some(v), _) => KeySource::Env(v.clone()),
                (_, Some(p)) => KeySource::File(p.clone()),
                _ => KeySource::Store(read_key(key)?),
            };
            ProviderOp::SetKey { name: name.clone(), key: key.clone(), source }
        }
        Command::Provider(Provider::ClearKey { name, key }) => ProviderOp::ClearKey { name: name.clone(), key: key.clone() },
        Command::Provider(Provider::Test { name, symbol }) => ProviderOp::Test { name: name.clone(), symbol: symbol.clone() },
        Command::Provider(Provider::Share { name }) => ProviderOp::Share { name: name.clone(), shared: true },
        Command::Provider(Provider::Unshare { name }) => ProviderOp::Share { name: name.clone(), shared: false },
        Command::Dataserver(Dataserver::Show) => ProviderOp::ShowForBots,
        Command::Dataserver(Dataserver::Use { provider, symbols }) => ProviderOp::UseForBots { name: provider.clone(), symbols: symbols.clone() },
        Command::Dataserver(Dataserver::Reset) => ProviderOp::ResetForBots,
    })
}

fn token(access: &Access) -> Result<String, String> {
    let token = match &access.token_file {
        Some(file) => std::fs::read_to_string(file).map_err(|e| format!("cannot read the token file {file}: {e}"))?,
        None => std::env::var("EZT_CLUSTER_TOKEN").map_err(|_| "give the cluster's token: --token-file FILE (or EZT_CLUSTER_TOKEN_FILE, or EZT_CLUSTER_TOKEN)")?,
    };
    Ok(token.trim().to_owned())
}

/// Sends one request and waits for its answer.
fn ask(server: &str, request: RecordsReq) -> Result<Value, String> {
    let alive = Arc::new(AtomicBool::new(true));
    let (_threads, conn) = ConnectionInternal::connect(server, None, alive, None).map_err(|e| format!("cannot reach srvman at {server}: {e}"))?;
    let hello = Handshake::from(conn.recv().map_err(|e| format!("no handshake from {server}: {e}"))?);
    if !matches!(hello, Handshake::SrvMan(_)) {
        return Err(format!("{server} is not a srvman"));
    }
    conn.send(Handshake::CLI(hello.secret())).map_err(|e| e.to_string())?;
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(90));
        eprintln!("srvman did not answer");
        std::process::exit(1);
    });
    let id = request.id;
    conn.send(SrvManReq::Providers(request)).map_err(|e| e.to_string())?;
    loop {
        let packet: Packet = conn.recv().map_err(|e| format!("srvman closed the connection: {e}"))?;
        match SrvManRep::from(packet) {
            SrvManRep::Providers(got, result) if got == id => return serde_json::from_str(&result?).map_err(|e| e.to_string()),
            SrvManRep::Error(e) => return Err(e.to_string()),
            _ => continue,
        }
    }
}

fn print(command: &Command, answer: &Value) {
    match command {
        Command::Provider(Provider::List) => {
            for p in answer["providers"].as_array().into_iter().flatten() {
                let ready = if p["ready"] == true { "ready" } else { "not ready" };
                let shared = if p["shared"] == true { "shared" } else { "" };
                let why = p["error"].as_str().unwrap_or_default();
                println!("{:<20} {ready:<10} {shared:<7} {why}", p["name"].as_str().unwrap_or_default());
            }
        }
        _ => println!("{}", serde_json::to_string_pretty(answer).unwrap_or_default()),
    }
}

/// Runs the command; false if it did not do what was asked.
pub fn run(server: Option<&str>, access: &Access, command: &Command) -> bool {
    let result = (|| {
        let server = server.ok_or("give srvman's address: -s HOST:PORT (or EZT_SERVER)")?;
        let token = token(access)?;
        let op = serde_json::to_string(&op(command)?).map_err(|e| e.to_string())?;
        ask(server, RecordsReq { id: 1, token, owner: access.user, op })
    })();
    match result {
        Ok(answer) => {
            print(command, &answer);
            // A test that fails is an answer, not an error.
            answer["ok"] != false
        }
        Err(e) => {
            eprintln!("{e}");
            false
        }
    }
}
