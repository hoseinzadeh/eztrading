use ci::{JobSrvCI, CommandInterface};
use clap::Parser;
use com::status::Status;
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::{Editor, Result};
mod ci;
mod manage;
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
    /// Run one command and exit; without one, start the interactive shell
    #[command(subcommand)]
    command: Option<manage::Command>,
    //    /// Database connection (format: "ip:port,dbname,user,pass")
    //    #[arg(short, long)]
    //    database: String,
}

fn main() -> Result<()> {
    let args = Args::parse();
    if let Some(command) = &args.command {
        std::process::exit(if manage::run(args.sever_ip.as_deref(), &args.access, command) { 0 } else { 1 });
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

    if let Some(server_ip) = args.sever_ip {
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