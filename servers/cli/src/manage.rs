//! The commands for the cluster's settings, e.g. `provider test` (and `list providers`). They ask srvman, with the
//! cluster's Studio token, and print the answer.

use clap::{Args, CommandFactory, Parser, Subcommand};
use com::net::{ConnectionInternal, Handshake, Packet, RecordsReq, SrvManRep, SrvManReq};
use ezt_data::remote::ProviderOp;
use ezt_data::KeySource;
use serde_json::Value;
use std::io::{BufRead, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[derive(Args, Clone, Debug)]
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

/// The same commands typed in the interactive shell.
#[derive(Parser, Debug)]
#[command(no_binary_name = true)]
struct Line {
    #[command(flatten)]
    access: Access,
    #[command(subcommand)]
    command: Command,
}

/// The options the program was started with, used unless a command says otherwise.
static STARTED: OnceLock<Access> = OnceLock::new();

pub fn start_with(access: Access) {
    let _ = STARTED.set(access);
}

/// Whether `word` starts one of these commands.
pub fn is_command(word: &str) -> bool {
    Line::command().get_subcommands().any(|c| c.get_name() == word)
}

/// Each command with what it does and its actions, for `help`: (name, about, actions).
pub fn listing() -> Vec<(String, String, Vec<String>)> {
    Line::command()
        .get_subcommands()
        .map(|c| {
            let about = c.get_about().map(ToString::to_string).unwrap_or_default();
            (c.get_name().to_owned(), format!("{about} (`{} help`)", c.get_name()), c.get_subcommands().map(|a| a.get_name().to_owned()).collect())
        })
        .collect()
}

/// Runs such a command against srvman.
pub fn run_words(server: &str, words: &[String]) {
    match Line::try_parse_from(words) {
        Ok(mut l) => {
            if let Some(started) = STARTED.get() {
                l.access.token_file = l.access.token_file.or_else(|| started.token_file.clone());
                if l.access.user == 0 {
                    l.access.user = started.user;
                }
            }
            if !run(server, &l.access, &l.command) {
                crate::outcome::fail();
            }
        }
        // Also how `provider help` is answered.
        Err(e) => {
            if e.use_stderr() {
                crate::outcome::fail();
            }
            let _ = e.print();
        }
    }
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
    let (_threads, mut conn) = ConnectionInternal::connect(server, None, alive.clone(), None).map_err(|e| format!("cannot reach srvman at {server}: {e}"))?;
    let hello = Handshake::from(conn.recv().map_err(|e| format!("no handshake from {server}: {e}"))?);
    if !matches!(hello, Handshake::SrvMan(_)) {
        return Err(format!("{server} is not a srvman"));
    }
    conn.send(Handshake::CLI(hello.secret())).map_err(|e| e.to_string())?;
    // Waiting has no limit of its own: this ends it, without ending the shell it may run in.
    let done = Arc::new(AtomicBool::new(false));
    let (answered, open) = (done.clone(), alive.clone());
    std::thread::spawn(move || {
        let start = Instant::now();
        while !answered.load(Ordering::Relaxed) {
            if start.elapsed() > Duration::from_secs(90) {
                open.store(false, Ordering::Relaxed);
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let id = request.id;
    conn.send(SrvManReq::Providers(request)).map_err(|e| e.to_string())?;
    let answer = loop {
        let packet: Packet = match conn.recv() {
            Ok(p) => p,
            Err(e) => break Err(format!("srvman did not answer: {e}")),
        };
        match SrvManRep::from(packet) {
            SrvManRep::Providers(got, result) if got == id => break result.and_then(|r| serde_json::from_str(&r).map_err(|e| e.to_string())),
            SrvManRep::Error(e) => break Err(e.to_string()),
            _ => continue,
        }
    };
    done.store(true, Ordering::Relaxed);
    let _ = conn.disconnect();
    answer
}

fn print(answer: &Value) {
    println!("{}", serde_json::to_string_pretty(answer).unwrap_or_default());
}

fn send(server: &str, access: &Access, op: &ProviderOp) -> Result<Value, String> {
    let token = token(access)?;
    let op = serde_json::to_string(op).map_err(|e| e.to_string())?;
    ask(server, RecordsReq { id: 1, token, owner: access.user, op })
}

/// `list providers`: the providers and whether each is ready. `user`: whose (else as started).
pub fn list_providers(server: &str, user: Option<u32>) -> Result<(), String> {
    let mut access = STARTED.get().cloned().ok_or("not started from the command line")?;
    access.user = user.unwrap_or(access.user);
    let answer = send(server, &access, &ProviderOp::List)?;
    for p in answer["providers"].as_array().into_iter().flatten() {
        let ready = if p["ready"] == true { "ready" } else { "not ready" };
        let shared = if p["shared"] == true { "shared" } else { "" };
        let why = p["error"].as_str().unwrap_or_default();
        println!("{:<20} {ready:<10} {shared:<7} {why}", p["name"].as_str().unwrap_or_default());
    }
    Ok(())
}

/// Runs the command; false if it did not do what was asked.
fn run(server: &str, access: &Access, command: &Command) -> bool {
    let result = op(command).and_then(|op| send(server, access, &op));
    match result {
        Ok(answer) => {
            print(&answer);
            // A test that fails is an answer, not an error.
            answer["ok"] != false
        }
        Err(e) => {
            eprintln!("{e}");
            false
        }
    }
}
