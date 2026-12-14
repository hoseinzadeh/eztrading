use clap::Parser;
use com::libc;
use std::sync::atomic::{AtomicBool, Ordering};
use com::{net::Server, status::Status};

mod jobsrv;

/// The Job Server (JobSrv) for managing schedulers and state machines
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// The address of DataSrv (e.g., "10.1.1.5:2020")
    #[arg(short('s'), long)]
    datasrv: String,

    #[command(flatten)]
    db: com::db::DbArgs,

    /// Number of threads that run the bots (0: one for each core)
    #[arg(short, long, default_value_t = 0)]
    capacity: usize,

    /// The workspace directory
    #[arg(short, long, default_value_t = String::from("/tmp/eztrading"))]
    workspace: String,

    /// Path to scheduler.dylib
    #[arg(long, default_value_t = String::from("package/common/scheduler.dylib"))]
    sch_lib: String,

    /// How long one wake-up of a strategy process may run before the scheduler stops it,
    /// in milliseconds (0: no limit). Timed wake-ups and price events are not delayed by this.
    #[arg(long, default_value_t = 5000)]
    job_deadline_ms: u64,

    /// The order server, for bots that trade on a brokerage account (e.g., "10.1.1.5:2040")
    #[arg(long, requires = "order_token_file")]
    ordersrv: Option<String>,

    /// A file holding the order server's token
    #[arg(long)]
    order_token_file: Option<std::path::PathBuf>,

    /// The IP address of the SrvMan (e.g., "127.0.0.1:2030")
    #[arg(long)]
    srvman: Option<String>,

    /// An id assigned by the SrvMan (required when using `srvman`)
    #[arg(long)]
    id: Option<usize>,
}

fn main() -> Result<(), Status> {
    let args = Args::parse();
    save_state_on_stop();
    let mut jobsrv = jobsrv::JobSrv::new(
        args.sch_lib,
        &args.datasrv,
        args.db.config()?,
        args.workspace,
        args.srvman.map(|a| (a, args.id.expect("id is required"))),
    )?;
    if let (Some(addr), Some(file)) = (&args.ordersrv, &args.order_token_file) {
        let token = std::fs::read_to_string(file).map_err(|e| com::failed!(format!("{}: {e}", file.display())))?;
        jobsrv::orders::connect(addr, token.trim());
    }
    jobsrv.setup(args.capacity, args.job_deadline_ms);
    jobsrv.restore();
    // jobsrv.load_plugin("tests/example.dylib\0".to_owned()).unwrap();
    jobsrv.start();

    Ok(())
}

/// On `SIGTERM` or `SIGINT` (a stop or an upgrade): write every bot's state, then exit.
fn save_state_on_stop() {
    static STOP: AtomicBool = AtomicBool::new(false);
    extern "C" fn ask_to_stop(_: libc::c_int) {
        STOP.store(true, Ordering::SeqCst);
    }
    for signal in [libc::SIGTERM, libc::SIGINT] {
        unsafe { libc::signal(signal, ask_to_stop as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }
    std::thread::spawn(move || {
        while !STOP.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        jobsrv::state::flush(true);
        std::process::exit(0);
    });
}
