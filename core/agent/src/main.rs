//! `ezt-agent`: write, repair and explain SML trading strategies with an LLM
//! that is held to the real compiler. Works with any AI provider: a saved AI
//! connection, or a provider mapping named on the command line.

use clap::{Args, Parser, Subcommand};
use ezt_agent::agent::{self, Context, Task};
use ezt_agent::compiler::{Checker, Validator};
use ezt_agent::prompts::Prompts;
use ezt_agent::settings::{self, Settings};
use ezt_inference::{ChatModel, ConnectionConfig, Registry};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "ezt-agent", version, about, long_about = None)]
struct Cli {
    /// Path to the SML compiler (`compile`). Defaults to the one next to this binary, then PATH.
    #[arg(long, global = true, env = "EZT_COMPILER")]
    compiler: Option<PathBuf>,

    /// Directory with the SML standard library
    #[arg(long, global = true, env = "EZT_STDLIB", default_value = "package/libs")]
    stdlib: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct ModelOpts {
    /// Workspace whose AI connections and keys to use, when Studio keeps them as files there
    #[arg(long, env = "EZT_WORKSPACE", default_value = "strategies")]
    workspace: PathBuf,

    /// Use the AI connections and keys in the platform database (the ones Studio's Settings and
    /// the job server use) instead of the workspace's files: a URL without the password, e.g.
    /// mysql://ez@127.0.0.1:3306/eztrading. The password comes from EZTRADING_DB_PASSWORD; keys
    /// need EZTRADING_MASTER_KEY. See docs/database.md.
    #[arg(long, env = "EZTRADING_DB_URL")]
    db_url: Option<String>,

    /// The AI connection to use (as set up in Studio). Default: the
    /// default connection.
    #[arg(long, env = "EZT_AGENT_CONNECTION", conflicts_with = "provider")]
    connection: Option<String>,

    /// Use this provider mapping directly instead of a saved connection
    /// (one saved in the workspace's AI connections, for example imported from examples/inference-providers/)
    #[arg(long, env = "EZT_AGENT_PROVIDER")]
    provider: Option<String>,

    /// With --provider: another server for the same API (a proxy or a compatible server)
    #[arg(long, env = "EZT_AGENT_BASE_URL", requires = "provider")]
    base_url: Option<String>,

    /// With --provider: a file holding the API key. Without it, the mapping's
    /// environment variable is used, and only for the mapping's own server.
    #[arg(long, env = "EZT_AGENT_API_KEY_FILE", requires = "provider")]
    api_key_file: Option<PathBuf>,

    /// The provider's id of the model (required with --provider; otherwise it
    /// replaces the connection's model)
    #[arg(long, env = "EZT_AGENT_MODEL")]
    model: Option<String>,

    /// Reasoning effort, for providers whose mapping has an effort setting (e.g. low, medium, high)
    #[arg(long, env = "EZT_AGENT_EFFORT")]
    effort: Option<String>,

    /// Sampling temperature (omit for the model's own)
    #[arg(long, env = "EZT_AGENT_TEMPERATURE")]
    temperature: Option<f64>,

    /// Longest answer per turn, in tokens
    #[arg(long, env = "EZT_AGENT_MAX_TOKENS")]
    max_tokens: Option<u32>,

    /// Timeout of one request to the provider, in seconds
    #[arg(long, env = "EZT_AGENT_TIMEOUT_SECS")]
    timeout_secs: Option<u64>,

    /// Maximum model turns before giving up
    #[arg(long, env = "EZT_AGENT_MAX_TURNS")]
    max_turns: Option<usize>,

    /// The largest strategy, in bytes, the agent may accept
    #[arg(long, env = "EZT_AGENT_MAX_SOURCE_BYTES")]
    max_source_bytes: Option<usize>,

    /// A folder whose files replace the built-in prompts (system.md, generate.md, tools.json, ...)
    #[arg(long, env = "EZT_AGENT_PROMPTS")]
    prompts: Option<PathBuf>,

    /// Allow inline C++ ({% %}) in the result. Such strategies run as native code: review them.
    #[arg(long)]
    allow_cpp: bool,

    /// Show each tool call as it happens
    #[arg(short, long)]
    verbose: bool,
}

impl ModelOpts {
    /// The assistant's settings: this command line's values on the defaults.
    fn settings(&self) -> Result<Settings, String> {
        let mut o = serde_json::Map::new();
        let mut set = |k: &str, v: Option<serde_json::Value>| {
            if let Some(v) = v {
                o.insert(k.to_owned(), v);
            }
        };
        set("connection", self.connection.clone().map(Into::into));
        set("model", self.model.clone().map(Into::into));
        set("effort", self.effort.clone().map(Into::into));
        set("temperature", self.temperature.map(Into::into));
        set("max_tokens", self.max_tokens.map(Into::into));
        set("timeout_secs", self.timeout_secs.map(Into::into));
        set("max_turns", self.max_turns.map(Into::into));
        set("max_source_bytes", self.max_source_bytes.map(Into::into));
        // A folder given here is relative to where the command runs; a saved one is relative to the workspace.
        let prompts = match &self.prompts {
            Some(p) => Some(std::path::absolute(p).map_err(|e| format!("{}: {e}", p.display()))?),
            None => None,
        };
        set("prompts_dir", prompts.map(|p| p.display().to_string().into()));
        Settings::default().with(&serde_json::Value::Object(o))
    }

    /// The AI connections: in the database with --db-url, otherwise the workspace's files.
    fn registry(&self) -> Result<Registry, String> {
        let db = match &self.db_url {
            Some(url) => Some(com::db::DbConfig::from_url(url).and_then(|c| c.normalized()).map_err(|e| e.to_string())?),
            None => None,
        };
        ezt_inference::db::registry(&self.workspace, db.as_ref(), Arc::new(|n: &str| std::env::var(n).ok()))
    }

    fn model(&self, s: &Settings) -> Result<Arc<dyn ChatModel>, String> {
        let reg = self.registry()?;
        let Some(provider) = &self.provider else {
            return settings::model(&reg, s);
        };
        if s.model.trim().is_empty() {
            return Err("name the model to use with --model or EZT_AGENT_MODEL".into());
        }
        let key = match &self.api_key_file {
            Some(path) => {
                let k = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                let k = k.trim().to_owned();
                if k.is_empty() {
                    return Err(format!("{} is empty", path.display()));
                }
                Some(k)
            }
            None => None,
        };
        let c: ConnectionConfig = serde_json::from_value(serde_json::json!({
            "name": "command-line", "provider": provider, "model": s.model, "base_url": self.base_url,
            // The assistant's own turn limit bounds the calls; these only keep a runaway in check.
            "calls_per_minute": 60, "calls_per_day": 10_000,
        }))
        .map_err(|e| e.to_string())?;
        reg.chat_model_for(&c, key.as_deref(), &s.chat_options()).map_err(|e| e.to_string())
    }
}

#[derive(Subcommand)]
enum Command {
    /// Write a new strategy from a plain-language description
    Generate {
        /// What the strategy should do, e.g. "buy AAPL after two down days, sell at +10%"
        description: String,
        /// Where to write the strategy
        #[arg(short, long, default_value = "strategy.sm")]
        output: PathBuf,
        /// Overwrite the output file if it exists
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        model: ModelOpts,
    },
    /// Repair a strategy that does not compile
    Fix {
        file: PathBuf,
        /// Write the result here instead of <file>.fixed.sm
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Overwrite the input file
        #[arg(long, conflicts_with = "output")]
        in_place: bool,
        #[command(flatten)]
        model: ModelOpts,
    },
    /// Explain what a strategy does and where it is risky (read-only)
    Explain {
        file: PathBuf,
        #[command(flatten)]
        model: ModelOpts,
    },
    /// Compile a strategy and run the lints (no AI provider needed)
    Check { file: PathBuf },
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

fn real_main() -> Result<ExitCode, String> {
    let cli = Cli::parse();
    let compiler = Checker::locate_compiler(cli.compiler.as_deref());
    let checker = Checker::new(compiler, cli.stdlib.clone());

    match cli.command {
        Command::Check { file } => {
            let report = checker.check(&read(&file)?);
            println!("{}", report.render());
            Ok(if report.ok { ExitCode::SUCCESS } else { ExitCode::from(1) })
        }
        Command::Generate { description, output, force, model } => {
            guard_output(&output, force)?;
            let limit = model.settings()?.max_request_chars;
            if description.chars().count() > limit {
                return Err(format!("the description is longer than {limit} characters"));
            }
            let outcome = run_agent(&cli.stdlib, &checker, &model, Task::Generate(&description))?;
            finish(outcome, Some(&output))
        }
        Command::Fix { file, output, in_place, model } => {
            let source = read(&file)?;
            let first = checker.check(&source);
            if first.ok {
                println!("{} already passes all checks; nothing to fix.", file.display());
                return Ok(ExitCode::SUCCESS);
            }
            let target = if in_place {
                file.clone()
            } else {
                output.unwrap_or_else(|| file.with_extension("fixed.sm"))
            };
            guard_output(&target, in_place)?;
            let diagnostics = first.render();
            let outcome = run_agent(&cli.stdlib, &checker, &model, Task::Fix { source: &source, diagnostics: &diagnostics })?;
            finish(outcome, Some(&target))
        }
        Command::Explain { file, model } => {
            let outcome = run_agent(&cli.stdlib, &checker, &model, Task::Explain(&read(&file)?))?;
            println!("{}", outcome.summary);
            report_usage(&outcome);
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn run_agent(stdlib: &Path, checker: &Checker, opts: &ModelOpts, task: Task) -> Result<agent::Outcome, String> {
    let std_sm = read(&stdlib.join("std.sm"))?;
    let s = opts.settings()?;
    let prompts = Prompts::load(s.prompts_path(&opts.workspace).as_deref())?;
    let llm = opts.model(&s)?;
    if opts.verbose {
        eprintln!("[model: {}]", llm.describe());
    }
    let cfg = s.config(opts.allow_cpp, opts.verbose);
    let ctx = Context { llm: &*llm, validator: checker, stdlib: &std_sm, prompts: &prompts, on_text: None };
    agent::run(&ctx, task, &cfg)
}

fn finish(outcome: agent::Outcome, output: Option<&Path>) -> Result<ExitCode, String> {
    match (&outcome.source, output) {
        (Some(source), Some(path)) => {
            std::fs::write(path, source).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
            println!("Wrote {} (passed the compiler and lints).\n\n{}", path.display(), outcome.summary);
            println!("\nReview the strategy before running it; paper-trade first. This is not financial advice.");
            report_usage(&outcome);
            Ok(ExitCode::SUCCESS)
        }
        _ => {
            println!("No strategy was produced.\n\n{}", outcome.summary);
            report_usage(&outcome);
            Ok(ExitCode::from(2))
        }
    }
}

fn report_usage(o: &agent::Outcome) {
    eprintln!(
        "[{} turns, {} compiler checks, {} input / {} output tokens]",
        o.turns, o.checks, o.input_tokens, o.output_tokens
    );
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

fn guard_output(path: &Path, allow_overwrite: bool) -> Result<(), String> {
    if path.exists() && !allow_overwrite {
        return Err(format!("{} already exists (use --force to overwrite)", path.display()));
    }
    Ok(())
}
