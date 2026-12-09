//! `ezt-db`: set up EZTrading's database, import and export configuration as JSON, and manage
//! encrypted secrets. See docs/database.md.
//!
//! The database comes from `--db-url` (or `EZTRADING_DB_URL`), or from the `[database]` table of
//! the file given with `--config`. Secrets need a master key, read from `EZTRADING_MASTER_KEY`, or
//! from `master_key_file` / `master_key_command`.

use std::io::{IsTerminal, Read, Write};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use com::db::{self, Configs, DbArgs, DbConfig, ImportMode, MasterKey, Vault};
use com::status::Status;
use serde_json::Value as Json;

#[derive(Parser)]
#[command(name = "ezt-db", about = "Set up EZTrading's database, its configuration and its secrets")]
struct Cli {
    /// A TOML file with a [database] table (such as system.toml), used when --db-url isn't given
    #[arg(long, global = true)]
    config: Option<String>,

    /// A file holding the master key (instead of EZTRADING_MASTER_KEY)
    #[arg(long, global = true)]
    master_key_file: Option<String>,

    /// A command that prints the master key, for a system keychain, e.g.
    /// "security find-generic-password -s eztrading -w"
    #[arg(long, global = true)]
    master_key_command: Option<String>,

    #[command(flatten)]
    db: DbArgs,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Check that the database can be reached
    Test,
    /// Apply any database migrations not yet applied
    Migrate,
    /// Load configuration (and secrets) from a JSON file; "-" reads standard input
    Import {
        file: String,
        /// Leave records that already exist as they are
        #[arg(long)]
        keep: bool,
        /// Only say what would change
        #[arg(long)]
        dry_run: bool,
    },
    /// Write configuration as JSON. Secrets are listed by name only, never their values
    Export {
        /// Only this kind of record
        #[arg(long)]
        kind: Option<String>,
        /// Write to this file instead of standard output
        #[arg(short, long)]
        output: Option<String>,
    },
    /// List configuration records
    List {
        /// Only this kind of record
        kind: Option<String>,
    },
    /// Print one record's body
    Get {
        kind: String,
        name: String,
        /// Fill in the secrets it refers to (needs the master key)
        #[arg(long)]
        resolve: bool,
    },
    /// Save one record; the body is JSON, from a file or standard input ("-")
    Put { kind: String, name: String, file: String },
    /// Delete one record
    Delete { kind: String, name: String },
    /// List the kinds of record the servers know about
    Kinds,
    /// Encrypted secrets
    #[command(subcommand)]
    Secret(SecretCmd),
    /// Master keys
    #[command(subcommand, name = "master-key")]
    MasterKey(KeyCmd),
}

#[derive(Subcommand)]
enum SecretCmd {
    /// Save a secret. The value is read from standard input, so it doesn't land in shell history
    Set { name: String },
    /// List secrets (names, key ids and versions; never values)
    List,
    /// Delete a secret
    Delete { name: String },
    /// Re-encrypt every secret with the current master key. Put the old key(s) in
    /// EZTRADING_MASTER_KEY_PREVIOUS (comma-separated) first
    Rotate,
}

#[derive(Subcommand)]
enum KeyCmd {
    /// Print a new random master key (base64)
    New,
    /// Print the id of the master key that is set (not the key)
    Id,
}

fn main() -> ExitCode {
    // Kinds owned by other parts of the platform, so their records are checked here too.
    com::db::data_config::register_kinds();
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ezt-db: {e}");
            ExitCode::FAILURE
        }
    }
}

fn msg(s: Status) -> String {
    match s {
        Status::Failed(e) => e.what().to_owned(),
        other => other.to_string(),
    }
}

fn db_config(cli: &Cli) -> Result<DbConfig, String> {
    let mut cfg = match (&cli.db.db_url, &cli.config) {
        (None, Some(path)) => {
            #[derive(serde::Deserialize)]
            struct File {
                database: Option<DbConfig>,
            }
            let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            let f: File = toml::from_str(&text).map_err(|e| format!("{path}: {e}"))?;
            let mut c = f.database.ok_or_else(|| format!("{path} has no [database] table"))?;
            if let Some(p) = &cli.db.db_password {
                c.password = Some(p.clone());
            }
            if let Some(p) = &cli.db.db_password_file {
                c.password_file = Some(p.clone());
            }
            c.normalized().map_err(msg)?
        }
        _ => cli.db.config().map_err(msg)?,
    };
    if let Some(f) = &cli.master_key_file {
        cfg.master_key_file = Some(f.clone());
    }
    if let Some(c) = &cli.master_key_command {
        cfg.master_key_command = Some(c.clone());
    }
    Ok(cfg)
}

fn read_input(path: &str) -> Result<String, String> {
    if path == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).map_err(|e| e.to_string())?;
        Ok(s)
    } else {
        std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
    }
}

fn read_json(path: &str) -> Result<Json, String> {
    serde_json::from_str(&read_input(path)?).map_err(|e| format!("{path}: {e}"))
}

fn print_json(v: &Json) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

fn run(cli: Cli) -> Result<(), String> {
    // Commands that need no database.
    if let Cmd::MasterKey(KeyCmd::New) = &cli.cmd {
        println!("{}", MasterKey::generate());
        eprintln!("Keep it out of the repository and the database: put it in EZTRADING_MASTER_KEY, a file only you can read, or your keychain.");
        return Ok(());
    }
    if let Cmd::Kinds = &cli.cmd {
        print_json(&serde_json::to_value(db::configs::kinds()).map_err(|e| e.to_string())?);
        return Ok(());
    }

    let cfg = db_config(&cli)?;
    if let Cmd::MasterKey(KeyCmd::Id) = &cli.cmd {
        let key = MasterKey::load(&cfg).map_err(msg)?.ok_or_else(|| db::vault::no_key_help(&cfg))?;
        println!("{}", key.id());
        return Ok(());
    }
    if let Cmd::Test = &cli.cmd {
        println!("{}", db::test_connection(&cfg).map_err(msg)?);
        return Ok(());
    }

    let mut store = db::open(&cfg).map_err(msg)?;
    // A vault when a key is set; commands that need one say so through Configs' errors.
    let vault = || Vault::for_config(&cfg).map_err(msg);
    let optional_vault = MasterKey::load(&cfg).map_err(msg)?.map(|_| Vault::for_config(&cfg)).transpose().map_err(msg)?;
    let mut configs = match optional_vault {
        Some(v) => Configs::with_vault(store.as_mut(), v),
        None => Configs::new(store.as_mut()),
    };

    match cli.cmd {
        Cmd::Migrate => {
            let applied = configs.store().migrate().map_err(msg)?;
            if applied.is_empty() {
                println!("Nothing to do: every migration is applied.");
            }
            for m in applied {
                println!("Applied {m}");
            }
        }
        Cmd::Import { file, keep, dry_run } => {
            let doc = read_json(&file)?;
            let mode = if keep { ImportMode::Keep } else { ImportMode::Replace };
            let r = configs.import(&doc, mode, dry_run).map_err(msg)?;
            let say = |what: &str, list: &[String]| {
                if !list.is_empty() {
                    println!("{what}: {}", list.join(", "));
                }
            };
            if dry_run {
                println!("Dry run, nothing saved.");
            }
            say("Created", &r.created);
            say("Updated", &r.updated);
            say("Unchanged", &r.unchanged);
            say("Kept as they were", &r.kept);
            say("Secrets saved", &r.secrets);
            if !r.missing_secrets.is_empty() {
                println!(
                    "Not stored yet, so the records that use them won't work: {} (add them with `ezt-db secret set NAME`)",
                    r.missing_secrets.join(", ")
                );
            }
        }
        Cmd::Export { kind, output } => {
            let doc = configs.export(kind.as_deref()).map_err(msg)?;
            let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n";
            match output {
                Some(path) => std::fs::write(&path, text).map_err(|e| format!("{path}: {e}"))?,
                None => print!("{text}"),
            }
        }
        Cmd::List { kind } => {
            for r in configs.list(kind.as_deref()).map_err(msg)? {
                let when = r.updated_at.map(|t| t.to_string()).unwrap_or_default();
                println!("{}/{}  v{}  {}", r.kind, r.name, r.version, when);
            }
        }
        Cmd::Get { kind, name, resolve } => {
            let body = if resolve {
                configs.resolved(&kind, &name).map_err(msg)?
            } else {
                configs.get(&kind, &name).map_err(msg)?.map(|r| r.body)
            };
            print_json(&body.ok_or_else(|| format!("no record {kind}/{name}"))?);
        }
        Cmd::Put { kind, name, file } => {
            let body = read_json(&file)?;
            let r = configs.put(&kind, &name, &body, None).map_err(msg)?;
            println!("Saved {}/{} (version {})", r.kind, r.name, r.version);
        }
        Cmd::Delete { kind, name } => {
            if !configs.delete(&kind, &name).map_err(msg)? {
                return Err(format!("no record {kind}/{name}"));
            }
            println!("Deleted {kind}/{name}");
        }
        Cmd::Secret(SecretCmd::Set { name }) => {
            vault()?;
            if std::io::stdin().is_terminal() {
                eprint!("Value for {name} (then Enter): ");
                std::io::stderr().flush().ok();
            }
            let mut value = String::new();
            std::io::stdin().read_line(&mut value).map_err(|e| e.to_string())?;
            let value = value.trim_end_matches(['\r', '\n']);
            if value.is_empty() {
                return Err("no value given".into());
            }
            let v = configs.set_secret(&name, value).map_err(msg)?;
            println!("Saved secret {name} (version {v})");
        }
        Cmd::Secret(SecretCmd::List) => {
            for s in configs.secrets().map_err(msg)? {
                println!("{}  v{}  key {}", s.name, s.version, s.key_id);
            }
        }
        Cmd::Secret(SecretCmd::Delete { name }) => {
            if !configs.delete_secret(&name).map_err(msg)? {
                return Err(format!("no secret {name}"));
            }
            println!("Deleted secret {name}");
        }
        Cmd::Secret(SecretCmd::Rotate) => {
            let v = vault()?;
            let done = v.rotate(configs.store()).map_err(msg)?;
            println!("Re-encrypted {} secret(s) with master key {}", done.len(), v.key_id());
        }
        Cmd::Test | Cmd::Kinds | Cmd::MasterKey(_) => unreachable!(),
    }
    Ok(())
}
