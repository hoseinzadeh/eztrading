use com::{colored::*, net::{Connection, Server, ServerConnection, Handshake, Packet}};
use crossbeam_channel::Sender;
use std::{
    collections::HashMap,
    io::Read,
    sync::{
        atomic::AtomicBool,
        atomic::Ordering::{self, Acquire, Release},
        Arc, Mutex, RwLock,
    },
    thread::{self},
    time::{Duration, Instant},
    {io, io::Write, process::{Command, Stdio}}, net::SocketAddr
};

use com::{
    convert, failed,
    status::Status,
};

use crate::srvman::SrvMan;

/// How srvman reaches and starts the servers (all from `[system]` in system.toml).
#[derive(Debug, Clone)]
pub struct RemoteOptions {
    /// The ssh program (default `ssh`).
    pub ssh: String,
    /// Extra ssh arguments, e.g. `["-o", "BatchMode=yes", "-i", "/path/key"]`.
    pub ssh_options: Vec<String>,
    /// Folder on each server machine for logs and pid files (default `~/.eztrading`).
    pub log_dir: String,
    /// Time a newly started server gets before missing heartbeats count (default 300 s).
    pub startup_grace: Duration,
    /// Time a server restarted after a timeout gets before it can be restarted again (default 30 s).
    pub restart_grace: Duration,
}

impl Default for RemoteOptions {
    fn default() -> Self {
        Self {
            ssh: "ssh".into(),
            ssh_options: vec![],
            log_dir: "~/.eztrading".into(),
            startup_grace: Duration::from_secs(300),
            restart_grace: Duration::from_secs(30),
        }
    }
}

/// A folder name that is safe to put in the remote shell commands unquoted (so `~` still expands).
pub fn valid_log_dir(dir: &str) -> bool {
    !dir.is_empty()
        && dir.chars().all(|c| c.is_ascii_alphanumeric() || "~/._-".contains(c))
        && !dir.split('/').any(|part| part == "..")
}

/// Environment variables sent to a server over ssh's standard input, so that secrets do not
/// appear on any command line (`ps`, shell history, ssh logs). One `NAME=value` per line,
/// ended by an empty line.
pub fn env_payload(env: &[(String, String)]) -> Result<String, String> {
    let mut out = String::new();
    for (k, v) in env {
        let name_ok = k.chars().next().map_or(false, |c| c.is_ascii_alphabetic() || c == '_')
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !name_ok {
            return Err(format!("`{k}` is not a valid environment variable name"));
        }
        if v.contains('\n') || v.contains('\r') || v.contains('\0') {
            return Err(format!("the value of {k} must be on one line"));
        }
        out.push_str(&format!("{k}={v}\n"));
    }
    out.push('\n');
    Ok(out)
}

/// The remote shell command that starts a server in the background and prints its pid.
pub fn launch_command(cmd: &str, hb_addr: &str, idx: usize, log_dir: &str, exec: &str, with_env: bool) -> String {
    // Reads NAME=value lines until an empty one and exports them; "$l" is not evaluated again.
    let env = if with_env { "while IFS= read -r l && [ -n \"$l\" ]; do export \"$l\"; done; " } else { "" };
    format!("{env}nohup {cmd} --srvman {hb_addr} --id {idx} < /dev/null 2> {log_dir}/{exec}.err > {log_dir}/{exec}.out & echo $!")
}

#[derive(Debug)]
/// SSHCommand structure
pub struct RemoteServer {
    user: String,
    ip: String,
    exec: String,
    cmd: Vec<String>,
    /// Environment for the server, secrets included; sent over ssh's stdin, never logged.
    env: Vec<(String, String)>,
    conn: Arc<Mutex<Option<Connection>>>
}

impl RemoteServer {
    pub fn new(
        exec: &str,
        user: String,
        ip: String,
        cmd: Vec<String>,
        env: Vec<(String, String)>,
        conn: Arc<Mutex<Option<Connection>>>
    ) -> Self {
        Self {
            user,
            ip,
            cmd,
            env,
            exec: exec.to_owned(),
            conn
        }
    }
}

#[derive(Debug)]
/// HeartBeat signal monitoring system
pub struct ServiceManager {
    /// The timestamp of the last received heartbeat
    last_beats: Vec<Mutex<Instant>>,

    /// Maximum amount time to call a client dead
    timeout: Duration,

    /// Sampling frequency intervals
    interval: Duration,

    /// PID of the remote process
    pids: Vec<Mutex<u32>>,

    /// Remote servers
    pub servers: Vec<RemoteServer>,

    /// Map receiving socket address to ids to be able to restart client when disconnected
    id_map: RwLock<HashMap<String, usize>>,

    /// Working flag
    working: Arc<AtomicBool>,

    /// ssh program, its options, the remote log folder and the start-up grace times
    opts: RemoteOptions,
}

impl ServiceManager {
    pub fn new(interval: Duration, timeout: Duration, opts: RemoteOptions) -> Self {
        Self {
            timeout,
            interval,
            opts,
            servers: vec![],
            last_beats: vec![],
            pids: vec![],
            id_map: RwLock::new(HashMap::new()),
            working: Arc::new(AtomicBool::new(true)),
        }
    }

    /// `ssh [options] user@ip`
    fn ssh(&self, user: &str, ip: &str) -> Command {
        let mut c = Command::new(&self.opts.ssh);
        c.args(&self.opts.ssh_options).arg(format!("{user}@{ip}"));
        c
    }

    pub fn add(&mut self, cmd: RemoteServer) {
        // Use a large number to prevent resurrection
        self.last_beats
            .push(Mutex::new(Instant::now() + Duration::from_secs(30000000)));
        self.servers.push(cmd);
        self.pids.push(Mutex::new(0));
    }

    /// Start the server and executes the commands on each client
    pub fn start(
        self,
        addr: String,
        ready_signal: Arc<AtomicBool>,
        tx: Sender<(Packet, Option<Sender<Packet>>, SocketAddr)>
    ) -> Result<(Arc<Self>, Vec<thread::JoinHandle<()>>), Status> {
        let mut threads = vec![];
        let working = self.working.clone();
        let working_clone = working.clone();
        convert!(ctrlc::set_handler(move || {
            working_clone.store(false, Ordering::Relaxed);
            if let Err(e) = SrvMan::send_shutdown_signal(&tx) {
                eprintln!("Service Manager: Shutdown Error ({e})");
                std::process::exit(1);
            }
        }))?;

        let system = Arc::new(self);
        let listener = com::listen!(&addr)?;

        let sys = system.clone();
        // Listener thread
        let builder = thread::Builder::new().name("acceptor".to_owned());
        let addr_clone = addr.clone();
        let _ = builder.spawn(move || loop {
            match listener.accept() {
                Ok((mut socket, addr)) => {
                    println!(
                        "{}",
                        format!("HealthMonitor: new heartbeat from {addr}").blue()
                    );

                    let addr_clone = addr_clone.clone();
                    let sys = sys.clone();
                    // Receiving vital signals thread
                    let builder = thread::Builder::new().name(format!("listener-{addr}"));
                    let _ = builder.spawn(move || loop {
                        let mut buf = [0; 8];
                        match socket.read_exact(&mut buf) {
                            Ok(_) => {
                                let id = usize::from_be_bytes(buf);
                                let mut id_map = sys.id_map.write().unwrap();
                                id_map.insert(addr.to_string(), id);
                                if let Some(client) = sys.last_beats.get(id) {
                                    let mut last = client.lock().unwrap();
                                    *last = Instant::now();
                                } else {
                                    eprintln!(
                                        "{}",
                                        format!("{addr}: Id {id} is not registered").red()
                                    );
                                }
                            }
                            Err(_) => {
                                let mut id = None;
                                {
                                    // Finding the index of the disconnected client
                                    let id_map = sys.id_map.read().unwrap();
                                    if let Some(val) = id_map.get(&addr.to_string()) {
                                        id = Some(val.clone());
                                    }
                                }
                                if let Some(id) = id {
                                    // Restart the disconnected client
                                    sys.kill(id);
                                    let hist_dir = format!("{:?}", com::chrono::Utc::now());
                                    if let Err(e) = sys.execute(&addr_clone, id, &hist_dir) {
                                        eprintln!("SSH Error: {e}");
                                        // TODO: If the server is disconnected, use a backup server
                                    }
                                }
                                break;
                            }
                        }
                    });
                }
                Err(e) => {
                    eprintln!("{}", format!("HealthMonitor: {e}").red());
                    break;
                }
            }
        });

        let sys = system.clone();
        let addr_clone = addr.clone();
        // Monitoring thread
        let builder = thread::Builder::new().name("vital-monitor".to_owned());
        threads.push(
            builder
                .spawn(move || {
                    while sys.working.load(Acquire) {
                        let now = Instant::now();
                        for i in 0..sys.last_beats.len() {
                            let mut timeout = false;
                            if !sys.working.load(Acquire) {
                                break;
                            } else {
                                let mut last_beat = sys.last_beats[i].lock().unwrap();
                                if now > *last_beat + sys.timeout {
                                    eprintln!(
                                        "{}",
                                        format!(
                                            "HealthMonitor: No HB signal received \
                                            from client {i} for {} seconds (restarting)",
                                            sys.timeout.as_secs()
                                        )
                                        .red()
                                    );

                                    // Timed-out
                                    timeout = true;

                                    // Allow time to start up to prevent double resurrecting
                                    *last_beat = now + sys.opts.restart_grace;
                                }
                            }

                            if timeout {
                                sys.kill(i);
                                let hist_dir = format!("{:?}", com::chrono::Utc::now());
                                if let Err(e) = sys.execute(&addr_clone, i, &hist_dir) {
                                    eprintln!("SSH Error: {e}");
                                    // TODO: If the server is disconnected, use a backup server
                                }
                            }
                        }
                        thread::park_timeout(sys.interval);
                    }
                })
                .unwrap(),
        );

        let sys = system.clone();
        // Cluster stackup thread
        let builder = thread::Builder::new().name("stackup".to_owned());
        threads.push(
            builder
                .spawn(move || {
                    ready_signal.store(false, Ordering::Relaxed);
                    let hist_dir = format!("{:?}", com::chrono::Utc::now());
                    for idx in 0..sys.servers.len() {
                        if !working.load(Ordering::Relaxed) {
                            break;
                        }
                        println!(
                            "Executing {} on {}",
                            sys.servers[idx].cmd[0], sys.servers[idx].ip
                        );
                        if let Err(e) = sys.execute(&addr, idx, &hist_dir) {
                            eprintln!("SSH Error: {e}");
                        }
                    }
                    ready_signal.store(true, Ordering::Relaxed);
                })
                .unwrap(),
        );

        Ok((system, threads))
    }

    fn kill(&self, idx: usize) {
        let cmd = &self.servers[idx];
        let mut pid = self.pids[idx].lock().unwrap();
        if *pid != 0 {
            let output = self
                .ssh(&cmd.user, &cmd.ip)
                .arg(format!("kill {pid}"))
                .output()
                .expect("failed to execute process");

            if output.status.success() {
                println!(
                    "{}",
                    format!("{}@{}: Process {pid} has stopped", cmd.user, cmd.ip).green()
                );
            } else {
                println!(
                    "{}",
                    format!("{}@{}: Failed to stop process {pid}", cmd.user, cmd.ip).red()
                );
            }
            *pid = 0;

            eprint!(
                "{}",
                String::from_utf8(output.stderr)
                    .unwrap()
                    .truecolor(128, 128, 128)
            );
        }
        if let Some(conn) = &*cmd.conn.lock().unwrap() {
            if let Err(e) = conn.disconnect() {
                eprintln!("{e}")
            }
        }
    }

    fn mkdir(&self, user: &str, ip: &str, exec: &str, hist_dir: &str) -> io::Result<()> {
        // In the log folder (`log_dir`, default ~/.eztrading):
        // * create it
        // * make a backup of old output files if exists
        // * put the pid on <log_dir>/<exec>.pid
        // * kill the pid of the previous run
        // * redirect the output to <log_dir>/<exec>.out and <log_dir>/<exec>.err

        let ts = format!("log-history/{hist_dir}");
        let d = &self.opts.log_dir;
        let cmds = vec![
            format!("mkdir -p {d}"),
            format!("[[ -f {d}/{exec}.out ]] && mkdir -p {d}/{ts} || :"),
            format!("[[ -f {d}/{exec}.out ]] && mv {d}/{exec}.out {d}/{ts}/{exec}.out || :"),
            format!("[[ -f {d}/{exec}.err ]] && mv {d}/{exec}.err {d}/{ts}/{exec}.err || :"),
            format!("[[ -f {d}/{exec}.pid ]] && pkill -F {d}/{exec}.pid || :"),
            format!("rm -f {d}/{exec}.pid"),
        ];

        for cmd in cmds {
            let output = self
                .ssh(user, ip)
                .arg(&cmd)
                .output()?;

            print!("{}", String::from_utf8(output.stdout).unwrap().yellow());
            if !output.status.success() {
                println!(
                    "{}",
                    format!("{user}@{ip}: Unable to run {exec} remotely").red()
                );
                eprint!(
                    "{}",
                    String::from_utf8(output.stderr)
                        .unwrap()
                        .truecolor(128, 128, 128)
                );
            }
        }
        Ok(())
    }

    fn execute(&self, hb_addr: &str, idx: usize, hist_dir: &str) -> Result<(), Status> {
        if !self.working.load(Ordering::Relaxed) { return Ok(()) }

        let cmd = &self.servers[idx];
        let ssh_cmd = cmd.cmd.join(" ");
        let exec = &cmd.exec;
        let user = &cmd.user;
        let ip = &cmd.ip;
        let log_dir = &self.opts.log_dir;
        convert!(self.mkdir(user, ip, exec, hist_dir))?;

        let env = match env_payload(&cmd.env) {
            Ok(e) => e,
            Err(e) => return Err(failed!(format!("{exec}: {e}"))),
        };
        let mut ssh = self.ssh(user, ip);
        ssh.arg(launch_command(&ssh_cmd, hb_addr, idx, log_dir, exec, !cmd.env.is_empty()))
            .stdin(if cmd.env.is_empty() { Stdio::null() } else { Stdio::piped() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = convert!(ssh.spawn())?;
        if let Some(mut stdin) = child.stdin.take() {
            // The secrets go over the encrypted ssh channel, not the command line.
            convert!(stdin.write_all(env.as_bytes()))?;
        }
        let output = convert!(child.wait_with_output())?;

        *self.last_beats[idx].lock().unwrap() = Instant::now() + self.opts.startup_grace;

        if output.status.success() {
            let mut pid = self.pids[idx].lock().unwrap();
            let out = String::from_utf8(output.stdout).unwrap();
            *pid = out.trim().parse().unwrap();

            thread::sleep(Duration::from_millis(100));

            let output = convert!(self
                .ssh(user, ip)
                .arg(format!("kill -0 {pid}"))
                .output())?;

            if output.status.success() {
                println!(
                    "{}",
                    format!("{user}@{ip}: Process {exec} ({pid}) has started").green()
                );
                convert!(self
                    .ssh(user, ip)
                    .arg(format!("echo {pid} > {log_dir}/{exec}.pid"))
                    .output())?;
                while Instant::now() < *self.last_beats[idx].lock().unwrap() {
                    thread::sleep(Duration::from_millis(300));
                }
                // IPv4 (1.2.3.4:5) or IPv6 ([::1]:5)
                let re = com::regex::Regex::new(r"Local Address: (\S+:\d+)").unwrap();
                let output = convert!(self
                    .ssh(user, ip)
                    .arg(format!("cat {log_dir}/{exec}.out"))
                    .output())?;
                let out = String::from_utf8(output.stdout).unwrap();
                if let Some(caps) = re.captures(out.as_str()) {
                    let server_addr = &caps[1];
                    println!(
                        "{} command interface address {}",
                        cmd.exec,
                        server_addr.yellow()
                    );
                    *cmd.conn.lock().unwrap() = Some(SrvMan::connect(
                        ServerConnection::AsClient(server_addr.into()),
                        Handshake::SrvMan(0),
                    )?);
                } else {
                    return Err(failed!(format!("Unable to start {} remotely", cmd.exec)));
                }
            } else {
                println!(
                    "{}",
                    format!("{user}@{ip}: Unable to run {exec} remotely").red()
                );
                let output = convert!(self
                    .ssh(user, ip)
                    .arg(format!("cat {log_dir}/{exec}.err"))
                    .output())?;
                eprint!(
                    "{}",
                    String::from_utf8(output.stdout)
                        .unwrap()
                        .truecolor(128, 128, 128)
                );
                *pid = 0;
            }
            Ok(())
        } else {
            println!("{}", format!("{user}@{ip}: Failed").red());
            let output = convert!(self
                .ssh(user, ip)
                .arg(format!("cat {log_dir}/{exec}.err"))
                .output())?;
            eprint!(
                "{}",
                String::from_utf8(output.stdout)
                    .unwrap()
                    .truecolor(128, 128, 128)
            );
            Ok(())
        }
    }

    pub fn shutdown(&self) {
        println!("Terminating system manager ...");
        self.working.store(false, Release);
        for i in (0..self.pids.len()).rev() {
            self.kill(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_go_over_stdin_not_the_command_line() {
        let env = vec![("EZTRADING_DB_PASSWORD".to_owned(), "p@ss $(rm -rf /) word".to_owned())];
        let payload = env_payload(&env).unwrap();
        assert_eq!(payload, "EZTRADING_DB_PASSWORD=p@ss $(rm -rf /) word\n\n");
        let cmd = launch_command("/opt/ezt/jobsrv --db 10.0.0.2:3306", "10.0.0.1:2023", 3, "~/.eztrading", "jobsrv-1", true);
        assert!(!cmd.contains("p@ss"));
        assert!(cmd.starts_with("while IFS= read -r l"));
        assert!(cmd.contains("< /dev/null"), "the server must not keep ssh's stdin open");
        assert!(cmd.ends_with("nohup /opt/ezt/jobsrv --db 10.0.0.2:3306 --srvman 10.0.0.1:2023 --id 3 < /dev/null 2> ~/.eztrading/jobsrv-1.err > ~/.eztrading/jobsrv-1.out & echo $!"));
        let plain = launch_command("/opt/ezt/datasrv", "h:1", 0, "/var/log/ezt", "datasrv", false);
        assert!(plain.starts_with("nohup /opt/ezt/datasrv"));
    }

    #[test]
    fn the_exported_environment_reaches_the_server() {
        // Run the generated command in a local shell, as ssh would on the server.
        let env = vec![("EZT_T1".to_owned(), "a b $(echo nope) ;x".to_owned()), ("EZT_T2".to_owned(), "2".to_owned())];
        let dir = std::env::temp_dir().join(format!("srvman-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cmd = launch_command("sh -c 'echo \"$EZT_T1|$EZT_T2\"'", "x:1", 0, dir.to_str().unwrap(), "t", true);
        let mut child = Command::new("bash").arg("-c").arg(&cmd).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(env_payload(&env).unwrap().as_bytes()).unwrap();
        child.wait_with_output().unwrap();
        let mut out = String::new();
        for _ in 0..50 {
            out = std::fs::read_to_string(dir.join("t.out")).unwrap_or_default();
            if !out.is_empty() { break; }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.trim(), "a b $(echo nope) ;x|2");
    }

    #[test]
    fn env_names_and_values_are_checked() {
        assert!(env_payload(&[("1BAD".into(), "x".into())]).is_err());
        assert!(env_payload(&[("BAD-NAME".into(), "x".into())]).is_err());
        assert!(env_payload(&[("OK".into(), "two\nlines".into())]).is_err());
        assert_eq!(env_payload(&[]).unwrap(), "\n");
    }

    #[test]
    fn log_dirs_are_restricted() {
        for ok in ["~/.eztrading", "/var/log/ezt", "logs/ezt_1"] {
            assert!(valid_log_dir(ok), "{ok}");
        }
        for bad in ["", "~/x y", "/tmp/$(id)", "a;b", "../up", "/a/../b"] {
            assert!(!valid_log_dir(bad), "{bad}");
        }
    }
}
