use ci::{JobSrvCI, CommandInterface};
use clap::Parser;
use com::status::Status;
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::{Editor, Result};
mod ci;
mod manage;
mod outcome;
mod terminal;
use terminal::Terminal;

/// A Command-Line Interface to manage servers
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// The IP address of the server (e.g., "10.1.1.5:2020"); or set EZT_SERVER
    #[arg(short, long, env = "EZT_SERVER")]
    sever_ip: Option<String>,
    #[command(flatten)]
    access: manage::Access,
    /// A command to run and exit, written as in the shell (`help` lists them). Without one the
    /// interactive shell starts
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
    //    /// Database connection (format: "ip:port,dbname,user,pass")
    //    #[arg(short, long)]
    //    database: String,
}

/// The arguments as the shell would have split the same words: `name=value` is two, except where
/// the value is itself a list of them.
fn words(args: &[String]) -> Vec<String> {
    if manage::is_command(&args[0]) {
        return args.to_vec();
    }
    let mut out: Vec<String> = vec![];
    for a in args {
        let whole = matches!(out.last().map(String::as_str), Some("--set" | "--broker")) || a.contains(char::is_whitespace);
        match a.split_once('=').filter(|_| !whole) {
            Some((name, value)) => out.extend([name, value].into_iter().filter(|s| !s.is_empty()).map(str::to_owned)),
            None => out.push(a.clone()),
        }
    }
    out
}

/// Connects, runs one command the way the shell would, and waits for what it started.
fn run_once(server: Option<&str>, command: &[String]) -> bool {
    let term = Terminal::new();
    term.intake_commands(JobSrvCI::default_commands()).expect("the built-in commands");
    let report = |result: std::result::Result<i32, Status>| {
        if let Err(Status::Failed(e)) = result {
            errprintln!("{}", e.what());
        }
    };
    if let Some(server) = server {
        report(terminal::execute(&format!("connect {server}"), &term));
        if outcome::failed() {
            return false;
        }
    }
    report(terminal::execute_words(words(command).into(), &term));
    if outcome::waiting() {
        // A job that could not be run is answered without its number, outside the job reports.
        let waiter = term.clone_link();
        std::thread::spawn(move || loop {
            match waiter() {
                Ok(Some(error)) => errprintln!("{error}"),
                Ok(None) => continue,
                Err(()) => return,
            }
        });
        let start = std::time::Instant::now();
        while outcome::waiting() && !outcome::failed() {
            if start.elapsed() > std::time::Duration::from_secs(600) {
                errprintln!("no result after 10 minutes; the job may still be running");
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    !outcome::failed()
}

fn main() -> Result<()> {
    let args = Args::parse();
    manage::start_with(args.access.clone());
    if !args.command.is_empty() {
        std::process::exit(if run_once(args.sever_ip.as_deref(), &args.command) { 0 } else { 1 });
    }

    // EZT_HOME holds the command history (default ~/.eztrading).
    let dir = match std::env::var("EZT_HOME").ok().filter(|d| !d.trim().is_empty()) {
        Some(d) => d,
        None => {
            let home = home::home_dir().expect("Could not find the home directory");
            format!("{}/.eztrading", home.to_str().unwrap())
        }
    };
    let hist_file = format!("{dir}/cli-history");
    std::fs::create_dir_all(&dir).unwrap();

    let mut rl = Editor::<(), DefaultHistory>::new()?;
    if let Err(e) = rl.load_history(hist_file.as_str()) {
        println!("No previous history: {e}");
    }

    let term = Terminal::new();
    
    term.intake_commands(JobSrvCI::default_commands()).unwrap();

    if let Some(server_ip) = &args.sever_ip {
        match terminal::execute(format!("connect {}", server_ip).as_str(), &term) {
            Ok(_) => (),
            Err(Status::Failed(e)) => errprintln!("{}", e.what()),
            Err(_) => ()
        }
    }

    loop {
        let readline = rl.readline(&term.prompt.to_string());
        match readline {
            Ok(line) => {
                let _=rl.add_history_entry(line.as_str());
                match terminal::execute(&line, &term) {
                    Ok(s) => {
                        if s == -1 {
                            break;
                        }
                    }
                    Err(Status::Failed(e)) => errprintln!("{}", e.what()),
                    Err(_) => ()
                }
            }
            Err(ReadlineError::Interrupted) => {
                // use std::io::{Write, stdout};
                // if buf.is_empty() {
                //     if stdout().write("Exit CLI? [y/n]: ".as_bytes()).is_ok() {
                //         if stdout().flush().is_ok() {
                //             let mut ch = String::new();
                //             if std::io::stdin().read_line(&mut ch).is_ok() {
                //                 if ch.trim().to_lowercase() == "y" {
                //                     break;
                //                 }
                //             }
                //             continue;
                //         }
                //         break;
                //     }
                //     break;
                // } else {
                //     continue;
                // }
                continue;
            }
            Err(ReadlineError::Eof) => {
                if term.connected() {
                    let _=term.disconnect();
                } else {
                    break;
                }
            }
            Err(err) => {
                errprintln!("Error: {:?}", err);
                break;
            }
        }
    }
    term.prompt.0.write().unwrap().clear();
    rl.save_history(hist_file.as_str())
}