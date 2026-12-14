use com::chrono::NaiveDate;
use com::db::{DbConfig, Store, Subscription};
use com::net::{BotInfo,
    CodeSrvRep, CodeSrvReq, Connection, Handshake, JobId, JobSrvListReq, JobSrvRep, JobSrvReq,
    Packet, PluginId, Server, ServerConnection, SrvManError, SrvManListReq, SrvManRep, SrvManReq,
    UserId,
};
use com::status::Status;
use com::{convert, failed};
use crossbeam_channel::Sender;
use serde::Deserialize;
use server::{RemoteOptions, RemoteServer, ServiceManager};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};
use std::{process, thread};

mod records;
mod server;

#[derive(Deserialize, Debug)]
pub struct SrvMan {
    pub name: Option<String>,
    pub system: System,
    pub database: DbConfig,
    pub servers: Servers,
    /// Environment variables for every server (see `Servers` for per-server ones). A value of
    /// `${NAME}` is copied from srvman's own environment. Sent over ssh's stdin, not the command line.
    #[serde(default)]
    pub env: HashMap<String, String>,

    #[serde(skip)]
    srvman: Option<Arc<ServiceManager>>,

    #[serde(skip)]
    threads: Arc<Mutex<Vec<JoinHandle<()>>>>,

    #[serde(skip)]
    conn: Option<Connection>,

    #[serde(skip)]
    pub ready: Arc<AtomicBool>,

    #[serde(skip)]
    tasks: TaskManager,

    #[serde(skip)]
    db: Option<Box<dyn Store>>,

    /// The index a job server got when it was added (it is what the server reports as its `--id`)
    /// and its name in `system.toml`. Sorted by name, so it is the same after a restart.
    #[serde(skip)]
    jobsrv_by_index: HashMap<u32, String>,
}

#[derive(Deserialize, Debug)]
pub struct System {
    pub host: String,
    pub port: u16,
    pub hb_port: u16,
    pub http_port: u16,
    pub interval: u64,
    pub timeout: u64,
    /// Folder on each server machine for logs and pid files (default `~/.eztrading`)
    pub log_dir: Option<String>,
    /// Seconds a newly started server gets to send its first heartbeat (default 300)
    pub startup_grace: Option<u64>,
    /// Seconds a server restarted after a timeout gets before it can be restarted again (default 30)
    pub restart_grace: Option<u64>,
    /// The ssh program (default `ssh`) and extra arguments for it, e.g. ["-i", "/path/key"]
    pub ssh: Option<String>,
    #[serde(default)]
    pub ssh_options: Vec<String>,
    /// TLS certificate and key of the HTTPS API (default secret/cert.pem and secret/key.pem)
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    /// A file holding the token a Studio must send to read or change users' records (at least 16
    /// characters). Without it the cluster takes no such requests.
    pub studio_token_file: Option<String>,
}

impl System {
    pub fn remote_options(&self) -> Result<RemoteOptions, String> {
        let d = RemoteOptions::default();
        let log_dir = self.log_dir.clone().unwrap_or(d.log_dir);
        if !server::valid_log_dir(&log_dir) {
            return Err(format!("system.log_dir `{log_dir}` may only use letters, digits, ~ / . _ and -"));
        }
        Ok(RemoteOptions {
            ssh: self.ssh.clone().filter(|s| !s.trim().is_empty()).unwrap_or(d.ssh),
            ssh_options: self.ssh_options.clone(),
            log_dir,
            startup_grace: self.startup_grace.map(Duration::from_secs).unwrap_or(d.startup_grace),
            restart_grace: self.restart_grace.map(Duration::from_secs).unwrap_or(d.restart_grace),
        })
    }

    pub fn tls_files(&self) -> (String, String) {
        (
            self.tls_cert.clone().unwrap_or_else(|| "secret/cert.pem".into()),
            self.tls_key.clone().unwrap_or_else(|| "secret/key.pem".into()),
        )
    }
}

/// Where srvman reads its configuration: the first argument, else `EZT_SYSTEM_CONFIG`, else
/// `system.toml` in the current directory.
pub fn config_path(arg: Option<String>, env: Option<String>) -> String {
    arg.or(env).filter(|p| !p.trim().is_empty()).unwrap_or_else(|| "system.toml".into())
}

/// A value from system.toml: `${NAME}` reads srvman's own environment variable NAME.
fn expand(value: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    match value.strip_prefix("${").and_then(|v| v.strip_suffix('}')) {
        Some(name) => env(name).ok_or_else(|| format!("the environment variable {name} is not set")),
        None => Ok(value.to_owned()),
    }
}

/// The environment for one server: the shared `env`, then its own, then the secrets.
fn server_env(
    shared: &HashMap<String, String>,
    own: &HashMap<String, String>,
    secrets: &[(&str, Option<String>)],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = vec![];
    let mut set = |k: &str, v: String| {
        out.retain(|(n, _)| n != k);
        out.push((k.to_owned(), v));
    };
    let mut keys: Vec<_> = shared.iter().collect();
    keys.sort();
    for (k, v) in keys {
        set(k, expand(v, env)?);
    }
    let mut keys: Vec<_> = own.iter().collect();
    keys.sort();
    for (k, v) in keys {
        set(k, expand(v, env)?);
    }
    for (k, v) in secrets {
        if let Some(v) = v {
            set(k, v.clone());
        }
    }
    Ok(out)
}

#[derive(Deserialize, Debug)]
pub struct Servers {
    pub datasrv: DataServer,
    pub jobsrv: HashMap<String, JobServer>,
    pub codesrv: HashMap<String, CodeServer>,
}

/// Where the data server finds one API key.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum KeyRef {
    /// A file on the data server's machine.
    File { file: String },
    /// An environment variable on the data server's machine.
    Env { env: String },
    /// The value itself (passed in the data server's environment).
    Value(String),
}

#[derive(Deserialize, Debug)]
pub struct DataServer {
    pub host: String,
    pub exec: String,
    pub port: u16,
    pub user: String,
    /// Replaced by `keys`; kept only to explain the change.
    pub apikey: Option<String>,
    pub workspace: Option<String>,
    /// Symbols streamed in real time (required)
    pub symbols: Option<Vec<String>>,
    /// Market-data provider: the name of one set up in the database (required;
    /// nothing is built in)
    pub provider: Option<String>,
    /// Import files (or mapping files) on the data server's machine to load into the database at start
    #[serde(default)]
    pub import: Vec<String>,
    /// API keys the provider needs, by the names its mapping declares: where the data server
    /// reads each one (`{ file = "/path" }` or `{ env = "VARIABLE" }` on its machine), or the
    /// value itself.
    #[serde(default)]
    pub keys: std::collections::BTreeMap<String, KeyRef>,
    /// Bar sizes to keep (default: every size the provider serves)
    pub bar_sizes: Option<Vec<String>>,
    /// Bars kept per symbol and bar size
    pub history_bars: Option<usize>,
    /// Seconds between price polls for providers without a stream
    pub poll_secs: Option<u64>,
    /// Address the data server's own websocket listens on (default 127.0.0.1:9231)
    pub ws_addr: Option<String>,
    /// Seconds to wait before reconnecting after the provider's live feed fails (default 5)
    pub reconnect_secs: Option<u64>,
    pub cert: Option<String>,
    pub key: Option<String>,
    /// Environment variables for this server only
    #[serde(default)]
    pub env: HashMap<String, String>,

    #[serde(skip)]
    conn: Arc<Mutex<Option<Connection>>>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct CodeServer {
    pub host: String,
    pub exec: String,
    pub port: u16,
    pub user: String,
    pub workspace: String,
    pub template: String,
    pub build_script: String,
    #[serde(default)]
    pub env: HashMap<String, String>,

    #[serde(skip)]
    conn: Arc<Mutex<Option<Connection>>>,
}

#[derive(Deserialize, Debug)]
pub struct JobServer {
    pub host: String,
    pub exec: String,
    pub user: String,
    pub cap: Option<u32>,
    pub workspace: Option<String>,
    pub schlib: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// How long one wake-up of a strategy process may run, in milliseconds (0: no limit).
    pub job_deadline_ms: Option<u64>,
    /// The order server, for bots with a brokerage account (`host:port`), and the file on this
    /// job server's machine holding its token.
    pub ordersrv: Option<String>,
    pub order_token_file: Option<String>,

    #[serde(skip)]
    conn: Arc<Mutex<Option<Connection>>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum ServiceType {
    Compilation,
    Deployment,
}

#[derive(Clone, Debug, Default)]
pub struct TaskManager {
    last_job_id: u64,
    servers: HashMap<ServiceType, HashMap<String, ServiceProvider>>,
}

#[derive(Clone, Debug)]
pub struct ServiceProvider {
    conn: Arc<Mutex<Option<Connection>>>,
    last_access: Arc<Mutex<Instant>>,
    job_queue: Arc<(Mutex<VecDeque<(JobId, SrvManReq, Sender<Packet>)>>, Condvar)>,
}

impl ServiceProvider {
    fn new(conn: Arc<Mutex<Option<Connection>>>) -> Self {
        Self {
            conn,
            last_access: Arc::new(Mutex::new(Instant::now())),
            job_queue: Default::default(),
        }
    }
}

impl SrvMan {
    pub fn new() -> Result<Self, Status> {
        let path = config_path(std::env::args().nth(1), std::env::var("EZT_SYSTEM_CONFIG").ok());
        let mut this: Self = convert!(toml::from_str(
            convert!(std::fs::read_to_string(&path))?.as_str()
        ))?;
        let env = |n: &str| std::env::var(n).ok();
        this.database = std::mem::take(&mut this.database).normalized()?;
        this.db = Some(com::db::open(&this.database)?);
        println!("Database: {}", this.database);
        let listener = com::listen!(&format!("{}:{}", this.system.host, this.system.port))?;
        this.ready.store(false, Ordering::Relaxed);
        this.conn = Some(Self::connect(
            ServerConnection::AsServer(listener),
            Handshake::SrvMan(0),
        )?);

        if let Some(name) = &this.name {
            println!("Starting up {}", name);
        }

        let remote = this.system.remote_options().map_err(|e| failed!(format!("{path}: {e}")))?;
        let mut srvman = ServiceManager::new(
            Duration::from_secs(this.system.interval),
            Duration::from_secs(this.system.timeout),
            remote,
        );

        // The servers get the database as a URL without the password. Secrets reach them as
        // environment variables over ssh's input, never as arguments: the database password if it
        // is written in system.toml, and the master key that encrypts stored secrets if srvman has
        // one in its own environment. Otherwise each server reads them from its own environment or
        // from the files named in [database].
        let db = format!("--db-url {}", shell_quote(&this.database.to_url()));
        let db_secret = (com::db::config::DEFAULT_PASSWORD_ENV, this.database.password.clone());
        let key_env = this.database.master_key_env.clone().unwrap_or_else(|| com::db::vault::DEFAULT_MASTER_KEY_ENV.to_owned());
        let key_secret = (key_env.as_str(), env(&key_env));
        if this.database.password.is_none() && this.database.password_file.is_none() {
            eprintln!(
                "Note: the database password is not in system.toml, so each server reads it from its own {} \
                 environment variable (set `password_file` in [database] to read it from a file instead)",
                this.database.password_env.as_deref().unwrap_or(com::db::config::DEFAULT_PASSWORD_ENV)
            );
        }
        let bad_env = |name: &str, e: String| failed!(format!("{path}: environment for {name}: {e}"));

        let datasrv = &this.servers.datasrv;
        let datasrv_addr = format!("{}:{}", datasrv.host, datasrv.port);
        if datasrv.apikey.is_some() {
            return Err(failed!("system.toml: `apikey` under [servers.datasrv] was replaced by a keys table. Write where the data server reads the key, e.g.\n[servers.datasrv.keys]\nMY_API_KEY = { file = \"/etc/eztrading/my-api-key\" }\n(see docs/data-providers.md)"));
        }
        if datasrv.provider.as_deref().map(str::trim).unwrap_or_default().is_empty() {
            return Err(failed!("system.toml: [servers.datasrv] needs `provider`, the name of a market-data provider you set up (nothing is built in; see docs/data-providers.md)"));
        }
        if datasrv.symbols.as_ref().map(|s| s.iter().all(|x| x.trim().is_empty())).unwrap_or(true) {
            return Err(failed!("system.toml: [servers.datasrv] needs `symbols`, e.g. symbols = [\"AAPL\", \"MSFT\"]"));
        }
        let quote = |v: &str| format!("'{}'", v.replace('\'', "'\\''"));
        let (mut key_values, mut key_args): (Vec<(String, String)>, Vec<String>) = (vec![], vec![]);
        for (name, r) in &datasrv.keys {
            if !ezt_data::spec::valid_key_name(name) {
                return Err(failed!(format!("system.toml: `{name}` under [servers.datasrv.keys] must be upper-case letters, digits and _")));
            }
            match r {
                KeyRef::File { file } => key_args.push(format!("--key-file {}", quote(&format!("{name}={file}")))),
                KeyRef::Env { env: var } => {
                    if !ezt_data::spec::valid_key_name(var) {
                        return Err(failed!(format!("system.toml: [servers.datasrv.keys] {name}: `{var}` is not an environment variable name")));
                    }
                    key_args.push(format!("--key-env {name}={var}"));
                }
                KeyRef::Value(value) => key_values.push((name.clone(), expand(value, &env).map_err(|e| bad_env("datasrv", e))?)),
            }
        }
        // Key values written in system.toml travel like the other secrets, over ssh's input. The
        // user listed these keys for the data server, so its provider may read them.
        let mut secrets: Vec<(&str, Option<String>)> = vec![db_secret.clone(), key_secret.clone()];
        let allowed = key_values.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(",");
        if !key_values.is_empty() {
            secrets.push(("EZT_DATA_KEYS", Some(allowed)));
        }
        for (n, v) in &key_values {
            secrets.push((n.as_str(), Some(v.clone())));
        }
        let datasrv_env = server_env(&this.env, &datasrv.env, &secrets, &env).map_err(|e| bad_env("datasrv", e))?;
        let workspace = datasrv
            .workspace
            .as_ref()
            .map(|t| format!("--workspace {t}"))
            .unwrap_or("".to_owned());
        srvman.add(RemoteServer::new(
            "datasrv",
            datasrv.user.clone(),
            datasrv.host.clone(),
            vec![
                datasrv.exec.clone(),
                "--ip".to_owned(),
                datasrv_addr.clone(),
                db.clone(),
                workspace,
                datasrv.symbols.as_ref().map(|s| format!("--symbols {}", quote(&s.join(",")))).unwrap_or_default(),
                datasrv.provider.as_ref().map(|s| format!("--provider {}", quote(s))).unwrap_or_default(),
                datasrv.import.iter().map(|f| format!("--import {}", quote(f))).collect::<Vec<_>>().join(" "),
                datasrv.bar_sizes.as_ref().map(|s| format!("--bar-sizes {}", quote(&s.join(",")))).unwrap_or_default(),
                datasrv.history_bars.map(|n| format!("--history-bars {n}")).unwrap_or_default(),
                datasrv.poll_secs.map(|n| format!("--poll-secs {n}")).unwrap_or_default(),
                datasrv.ws_addr.as_ref().map(|s| format!("--ws-addr {}", quote(s))).unwrap_or_default(),
                datasrv.reconnect_secs.map(|n| format!("--reconnect-secs {n}")).unwrap_or_default(),
                key_args.join(" "),
                datasrv.cert.as_ref().map(|s| format!("--cert {s}")).unwrap_or_default(),
                datasrv.key.as_ref().map(|s| format!("--key {s}")).unwrap_or_default(),
            ],
            datasrv_env,
            datasrv.conn.clone(),
        ));

        let mut next_index = 1u32; // datasrv is 0
        let mut codesrvs: Vec<_> = this.servers.codesrv.iter().collect();
        codesrvs.sort_by(|a, b| a.0.cmp(b.0));
        for (id, codesrv) in codesrvs {
            next_index += 1;
            let codesrv_addr = format!("{}:{}", codesrv.host, codesrv.port);
            srvman.add(RemoteServer::new(
                &format!("codesrv-{id}"),
                codesrv.user.clone(),
                codesrv.host.clone(),
                vec![
                    codesrv.exec.clone(),
                    "--ip".into(),
                    codesrv_addr,
                    db.clone(),
                    "--workspace".into(),
                    codesrv.workspace.clone(),
                    "--template".into(),
                    codesrv.template.clone(),
                    "--build-script".into(),
                    codesrv.build_script.clone(),
                ],
                server_env(&this.env, &codesrv.env, &[db_secret.clone(), key_secret.clone()], &env).map_err(|e| bad_env(&format!("codesrv.{id}"), e))?,
                codesrv.conn.clone(),
            ));
        }

        let mut jobsrvs: Vec<_> = this.servers.jobsrv.iter().collect();
        jobsrvs.sort_by(|a, b| a.0.cmp(b.0));
        let mut by_index = HashMap::new();
        for (id, jobsrv) in jobsrvs {
            by_index.insert(next_index, id.clone());
            next_index += 1;
            let mut args = vec![
                jobsrv.exec.clone(),
                "--datasrv".to_owned(),
                datasrv_addr.clone(),
                db.clone(),
            ];
            if let Some(cap) = &jobsrv.cap {
                args.push(format!("-c {cap}"));
            }
            if let Some(ws) = &jobsrv.workspace {
                args.push(format!("-w {ws}"));
            }
            if let Some(sch) = &jobsrv.schlib {
                args.push(format!("--sch-lib {sch}"));
            }
            if let Some(ms) = jobsrv.job_deadline_ms {
                args.push(format!("--job-deadline-ms {ms}"));
            }
            if let Some(addr) = &jobsrv.ordersrv {
                args.push(format!("--ordersrv {addr}"));
            }
            if let Some(file) = &jobsrv.order_token_file {
                args.push(format!("--order-token-file {file}"));
            }
            srvman.add(RemoteServer::new(
                &format!("jobsrv-{id}"),
                jobsrv.user.clone(),
                jobsrv.host.clone(),
                args,
                server_env(&this.env, &jobsrv.env, &[db_secret.clone(), key_secret.clone()], &env).map_err(|e| bad_env(&format!("jobsrv.{id}"), e))?,
                jobsrv.conn.clone(),
            ));
        }

        this.jobsrv_by_index = by_index;
        let (sys, threads) = srvman.start(
            format!("{}:{}", this.system.host, this.system.hb_port),
            this.ready.clone(),
            this.tx_channel(),
        )?;

        this.tasks
            .servers
            .insert(ServiceType::Compilation, Default::default());
        for (name, codesrv) in &this.servers.codesrv {
            this.tasks
                .servers
                .get_mut(&ServiceType::Compilation)
                .unwrap()
                .insert(name.clone(), ServiceProvider::new(codesrv.conn.clone()));
        }

        this.tasks
            .servers
            .insert(ServiceType::Deployment, Default::default());
        for (name, jobsrv) in &this.servers.jobsrv {
            this.tasks
                .servers
                .get_mut(&ServiceType::Deployment)
                .unwrap()
                .insert(name.clone(), ServiceProvider::new(jobsrv.conn.clone()));
        }

        this.srvman = Some(sys.clone());
        this.threads = Arc::new(Mutex::new(threads));
        this.start_request_management_thread();

        Ok(this)
    }

    fn start_request_management_thread(&mut self) {
        for (_, list) in &self.tasks.servers {
            for (id, srv) in list {
                let mut conn = srv.conn.clone();
                let job_queue = srv.job_queue.clone();
                let builder = thread::Builder::new().name(format!("{id}-request-management"));
                let _ = builder.spawn(move || {
                    let (queue, cvar) = &*job_queue;
                    loop {
                        let first = {
                            let mut queue = queue.lock().unwrap();
                            if let Some(val) = queue.pop_front() {
                                Some(val)
                            } else {
                                drop(cvar.wait(queue));
                                None
                            }
                        };
                        if let Some((job_id, req, ch)) = first {
                            let reply = match &req {
                                SrvManReq::Upload(upload) => Self::codesrv_request(
                                    &mut conn,
                                    job_id,
                                    CodeSrvReq::Upload(upload.clone()),
                                ),
                                SrvManReq::Build(plugin_id, publish, price) => {
                                    Self::codesrv_request(
                                        &mut conn,
                                        job_id,
                                        CodeSrvReq::Build(
                                            *plugin_id,
                                            *publish,
                                            price.clone(),
                                            job_id,
                                        ),
                                    )
                                }
                                SrvManReq::LoadPlugin(plugin_id, force_download) => {
                                    Self::jobsrv_request(
                                        &mut conn,
                                        job_id,
                                        JobSrvReq::LoadPlugin(*plugin_id, *force_download),
                                    )
                                }
                                SrvManReq::Launch(user_id, machine) => Self::jobsrv_request(
                                    &mut conn,
                                    job_id,
                                    JobSrvReq::Launch(*user_id, machine.clone()),
                                ),
                                SrvManReq::LaunchWith(user_id, machine, options) => Self::jobsrv_request(
                                    &mut conn,
                                    job_id,
                                    JobSrvReq::LaunchWith(*user_id, machine.clone(), options.clone()),
                                ),
                                _ => todo!(),
                            };

                            // Sending the reply back to the requester
                            match reply {
                                Ok(rep) => {
                                    let p = Packet::from(rep).async_process();
                                    let _ = ch.send(p);
                                }
                                Err(e) => {
                                    eprintln!("Error: {}", e.to_string());
                                    let _ = ch.send(Packet::from(SrvManRep::from(e)));
                                }
                            }
                        }
                    }
                });
            }
        }
    }

    pub fn tx_channel(&self) -> Sender<(Packet, Option<Sender<Packet>>, SocketAddr)> {
        self.conn.as_ref().unwrap().tx.clone()
    }

    pub fn send_shutdown_signal(
        tx: &Sender<(Packet, Option<Sender<Packet>>, SocketAddr)>,
    ) -> Result<(), Status> {
        convert!(tx.send((
            Packet::from(SrvManReq::Shutdown),
            None,
            SocketAddr::from(([127, 0, 0, 1], 1000))
        )))
    }

    fn codesrv_request(
        conn: &mut Arc<Mutex<Option<Connection>>>,
        job_id: u64,
        req: CodeSrvReq,
    ) -> Result<SrvManRep, SrvManError> {
        if let Some(conn) = &*conn.lock().unwrap() {
            match conn.request::<CodeSrvReq, CodeSrvRep>(req) {
                Err(e) => Err(SrvManError::Err(e)),
                Ok(rep) => Ok(SrvManRep::CodeSrv(job_id, rep)),
            }
        } else {
            Ok(SrvManRep::Error(SrvManError::ConnectionLost))
        }
    }

    fn jobsrv_request(
        conn: &mut Arc<Mutex<Option<Connection>>>,
        job_id: u64,
        req: JobSrvReq,
    ) -> Result<SrvManRep, SrvManError> {
        if let Some(conn) = &*conn.lock().unwrap() {
            match conn.request::<JobSrvReq, JobSrvRep>(req) {
                Err(e) => Err(SrvManError::Err(e)),
                Ok(rep) => Ok(SrvManRep::JobSrv(job_id, rep)),
            }
        } else {
            Ok(SrvManRep::Error(SrvManError::ConnectionLost))
        }
    }

    fn round_robin(services: &mut HashMap<String, ServiceProvider>) -> Option<String> {
        let mut id = None;
        let mut min = Instant::now();
        for (my_id, codesrv) in services.iter() {
            let last_access = codesrv.last_access.lock().unwrap();
            if *last_access < min {
                min = *last_access;
                id = Some(my_id.clone());
            }
        }
        id
    }

    /// Only for JobSrvs
    fn idle_first(services: &mut HashMap<String, ServiceProvider>) -> Option<String> {
        let mut id = None;
        let mut min = usize::MAX;
        for (my_id, jobsrv) in services.iter() {
            if let Ok(conn) = jobsrv.conn.lock() {
                if let Some(conn) = &*conn {
                    if let Ok(JobSrvRep::RunningJobs(n)) = conn.request(JobSrvReq::RunningJobs) {
                        if n < min {
                            min = n;
                            id = Some(my_id.clone());
                        }
                    }
                }
            }
        }
        id
    }

    /// Submit a request to a service provider of the given type who was accessed earlier
    fn submit<F>(
        &mut self,
        ty: ServiceType,
        req: SrvManReq,
        reply_ch: Option<Sender<Packet>>,
        f: F,
    ) -> Result<SrvManRep, SrvManError>
    where
        F: Fn(&mut HashMap<String, ServiceProvider>) -> Option<String>,
    {
        self.tasks.last_job_id += 1;
        let services = self.tasks.servers.get_mut(&ty).unwrap();
        let id = f(services).clone();
        if let Some(id) = id {
            if let Some(srv) = services.get_mut(&id) {
                self.tasks.last_job_id += 1;
                let job_id = self.tasks.last_job_id;
                Self::submit_one(job_id, srv, req, reply_ch)
            } else {
                Err(SrvManError::Err(failed!(format!(
                    "No {ty:?} service provider with id {id} is running"
                ))))
            }
        } else {
            Ok(SrvManRep::Error(SrvManError::Err(failed!(format!(
                "No {ty:?} service provider is running"
            )))))
        }
    }

    /// Submit a request to a service provider of the given type
    fn submit_one(
        job_id: u64,
        srv: &mut ServiceProvider,
        req: SrvManReq,
        reply_ch: Option<Sender<Packet>>,
    ) -> Result<SrvManRep, SrvManError> {
        if let Some(ch) = reply_ch {
            srv.job_queue.0.lock().unwrap().push_back((job_id, req, ch));
            *srv.last_access.lock().unwrap() = Instant::now();
            srv.job_queue.1.notify_one();
            Ok(SrvManRep::Submitted(vec![job_id]))
        } else {
            Err(SrvManError::Err(failed!("No reply channel")))
        }
    }

    /// Submit a request to all service providers of the given type
    fn submit_all(
        &mut self,
        ty: ServiceType,
        req: SrvManReq,
        reply_ch: Option<Sender<Packet>>,
    ) -> Result<SrvManRep, SrvManError> {
        let mut jobs = vec![];
        let mut services = self.tasks.servers.get_mut(&ty).unwrap().clone();
        for (_, srv) in services.iter_mut() {
            self.tasks.last_job_id += 1;
            let job_id = self.tasks.last_job_id;
            if let Ok(SrvManRep::Submitted(mut v)) =
                Self::submit_one(job_id, srv, req.clone(), reply_ch.clone())
            {
                jobs.append(&mut v);
            }
        }
        Ok(SrvManRep::Submitted(jobs))
    }

    fn subscribe(
        &mut self,
        user_id: UserId,
        plugin_id: PluginId,
        renew: bool,
        expire: NaiveDate,
    ) -> Result<SrvManRep, SrvManError> {
        self.store()?
            .subscribe(&Subscription { user_id, plugin_id, renew, expire })
            .map_err(SrvManError::Err)?;
        Ok(SrvManRep::Successful)
    }

    /// Every recorded run (bots write them while they run and when they stop).
    fn perf_records(&mut self) -> Result<Vec<com::perf::Perf>, SrvManError> {
        let rows = self.store()?.config_list(Some(com::perf::KIND)).map_err(SrvManError::Err)?;
        Ok(rows.into_iter().filter_map(|r| serde_json::from_value(r.body).ok()).collect())
    }

    fn ensure_user(&mut self, name: &str, email: &str) -> Result<SrvManRep, SrvManError> {
        let users = com::db::User::download_all(self.store()?).map_err(SrvManError::Err)?;
        if let Some(u) = users.values().find(|u| u.email() == email) {
            return Ok(SrvManRep::UserId(u.id()));
        }
        let user = com::db::User::new(name.to_owned(), None, email.to_owned(), String::new(), None).upload(self.store()?).map_err(SrvManError::Err)?;
        Ok(SrvManRep::UserId(user.id()))
    }

    fn unsubscribe(
        &mut self,
        user_id: UserId,
        plugin_id: PluginId,
    ) -> Result<SrvManRep, SrvManError> {
        self.store()?.unsubscribe(user_id, plugin_id).map_err(SrvManError::Err)?;
        Ok(SrvManRep::Successful)
    }

    fn store(&mut self) -> Result<&mut dyn Store, SrvManError> {
        match self.db.as_mut() {
            Some(db) => Ok(db.as_mut()),
            None => Err(SrvManError::Err(failed!("No DB Connection"))),
        }
    }

    /// The connection to the job server a stored bot runs on.
    fn bot_server(&mut self, run_id: com::net::RunId) -> Result<&mut Arc<Mutex<Option<Connection>>>, SrvManError> {
        let bot = self.store()?.bot(run_id).map_err(SrvManError::Err)?;
        let Some(server) = bot.map(|b| b.server_id.and_then(|s| u32::try_from(s).ok())) else {
            return Err(SrvManError::Err(failed!(format!("No bot {run_id} is running"))));
        };
        let target = match server {
            Some(id) => match self.jobsrv_by_index.get(&id).cloned() {
                Some(name) => self.servers.jobsrv.get_mut(&name).map(|j| &mut j.conn),
                None => None,
            },
            None => None,
        };
        target.ok_or_else(|| SrvManError::Err(failed!(format!("The server of bot {run_id} is not known to this srvman"))))
    }
}

/// Quote a value for the remote shell that runs a server's command line.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}


impl SrvMan {
    /// The connection of any job server that is up (they all load the same plugins).
    fn any_jobsrv(&mut self) -> Result<&mut Arc<Mutex<Option<Connection>>>, SrvManError> {
        self.servers
            .jobsrv
            .values_mut()
            .map(|j| &mut j.conn)
            .find(|c| c.lock().map(|g| g.is_some()).unwrap_or(false))
            .ok_or_else(|| SrvManError::Err(failed!("No JobSrv is running")))
    }

    fn list(&mut self, req: &SrvManListReq) -> Result<SrvManRep, SrvManError> {
        use com::db::User;
        match req {
            SrvManListReq::Users => {
                let mut users: Vec<User> = User::download_all(self.store()?).map_err(SrvManError::Err)?.into_values().collect();
                users.sort_by_key(|u| u.id());
                Ok(SrvManRep::Users(users))
            }
            SrvManListReq::Clients => {
                let mut out = vec![];
                let up = |c: &Arc<Mutex<Option<Connection>>>| if c.lock().map(|g| g.is_some()).unwrap_or(false) { "connected" } else { "down" };
                out.push(format!("datasrv {}:{} {}", self.servers.datasrv.host, self.servers.datasrv.port, up(&self.servers.datasrv.conn)));
                let mut cs: Vec<_> = self.servers.codesrv.iter().collect();
                cs.sort_by(|a, b| a.0.cmp(b.0));
                for (id, c) in cs {
                    out.push(format!("codesrv-{id} {}:{} {}", c.host, c.port, up(&c.conn)));
                }
                let mut js: Vec<_> = self.servers.jobsrv.iter().collect();
                js.sort_by(|a, b| a.0.cmp(b.0));
                for (id, j) in js {
                    let cap = j.cap.filter(|c| *c > 0).map_or("one per core".to_owned(), |c| c.to_string());
                    out.push(format!("jobsrv-{id} {} threads {cap} {}", j.host, up(&j.conn)));
                }
                Ok(SrvManRep::Clients(out))
            }
            SrvManListReq::Bots => {
                let store = self.store()?;
                let bots = store.bots().map_err(SrvManError::Err)?;
                let options: Vec<com::net::BotOptions> = bots
                    .iter()
                    .map(|b| com::net::BotOptions::load(&mut *store, b.id).unwrap_or_default())
                    .collect();
                Ok(SrvManRep::Bots(
                    bots.into_iter()
                        .zip(options)
                        .map(|(b, o)| BotInfo {
                            id: b.id,
                            user_id: b.user_id,
                            plugin_id: b.plugin_id,
                            plugin_name: b.plugin_name.unwrap_or_default(),
                            machine: serde_json::from_str::<com::data::Machine>(&b.machine).map(|m| m.name).unwrap_or_default(),
                            server: b.server_id.and_then(|s| u32::try_from(s).ok()),
                            bar_seconds: o.bar_seconds,
                            ai_stopped: o.ai_stopped,
                        })
                        .collect(),
                ))
            }
            SrvManListReq::Plugins => {
                let conn = self.any_jobsrv()?;
                Self::jobsrv_request(conn, 0, JobSrvReq::List(JobSrvListReq::AllPlugins))
            }
            SrvManListReq::Machines => {
                let conn = self.any_jobsrv()?;
                Self::jobsrv_request(conn, 0, JobSrvReq::List(JobSrvListReq::Machines))
            }
            SrvManListReq::PluginMachines(plugin) => {
                let id: PluginId = plugin.parse().map_err(|_| SrvManError::Err(failed!("give the plugin id (see `list plugins`)")))?;
                let conn = self.any_jobsrv()?;
                Self::jobsrv_request(conn, 0, JobSrvReq::List(JobSrvListReq::PluginMachines(id)))
            }
            SrvManListReq::MachineParams(machine) => {
                let conn = self.any_jobsrv()?;
                Self::jobsrv_request(conn, 0, JobSrvReq::List(JobSrvListReq::MachineParams(machine.clone())))
            }
        }
    }
}

impl Server for SrvMan {
    type Error = SrvManError;
    type Reply = SrvManRep;
    type Request = SrvManReq;

    fn process(
        &mut self,
        req: Self::Request,
        addr: std::net::SocketAddr,
        req_ch: &Option<Sender<Packet>>,
    ) -> Result<Self::Reply, Self::Error> {
        use ServiceType::*;
        match &req {
            SrvManReq::Log(msg) => {
                println!("{}: {}", addr, msg);
                Ok(SrvManRep::Successful)
            }
            SrvManReq::Providers(records_req) => {
                // Testing a provider calls it, so the answer is sent from a thread of its own;
                // the reply returned here is one Studio skips.
                let (db, token_file, req, ch) = (self.database.clone(), self.system.studio_token_file.clone(), records_req.clone(), req_ch.clone());
                thread::spawn(move || {
                    let result = records::answer(&db, token_file.as_deref(), &req);
                    if let Some(ch) = ch {
                        let _ = ch.send(Packet::from(SrvManRep::Providers(req.id, result)));
                    }
                });
                Ok(SrvManRep::Successful)
            }
            SrvManReq::Upload(_) => {
                self.submit(Compilation, req, req_ch.clone(), Self::round_robin)
            }
            SrvManReq::Build(_, _, _) => {
                self.submit(Compilation, req, req_ch.clone(), Self::round_robin)
            }
            SrvManReq::LoadPlugin(_, _) => self.submit_all(Deployment, req, req_ch.clone()),
            SrvManReq::Launch(_, _) => {
                self.submit(Deployment, req, req_ch.clone(), Self::idle_first)
            }
            SrvManReq::LaunchWith(_, _, options) => {
                options.check().map_err(|e| SrvManError::Err(failed!(e)))?;
                self.submit(Deployment, req, req_ch.clone(), Self::idle_first)
            }
            SrvManReq::SetAiStopped(run_id, stopped) => {
                let conn = self.bot_server(*run_id)?;
                Self::jobsrv_request(conn, 0, JobSrvReq::SetAiStopped(*run_id, *stopped))
            }
            SrvManReq::List(list) => self.list(list),
            SrvManReq::BotLog(run_id) => {
                let conn = self.bot_server(*run_id)?;
                Self::jobsrv_request(conn, 0, JobSrvReq::BotLog(*run_id))
            }
            SrvManReq::EnsureUser(name, email) => self.ensure_user(name, email),
            SrvManReq::PerfList => {
                let mut runs = self.perf_records()?;
                runs.sort_by(|a, b| b.started.cmp(&a.started).then(b.run.cmp(&a.run)));
                Ok(SrvManRep::PerfList(runs.iter().map(|p| p.summary()).collect()))
            }
            SrvManReq::PerfRun(run_id, started) => {
                let latest = self
                    .perf_records()?
                    .into_iter()
                    .filter(|p| p.run == *run_id && started.map_or(true, |s| p.started == s))
                    .max_by_key(|p| p.started);
                match latest {
                    Some(p) => Ok(SrvManRep::Perf(Box::new(p))),
                    None => Err(SrvManError::Err(failed!(format!("No performance is recorded for bot {run_id}")))),
                }
            }
            SrvManReq::Stop(run_id) => {
                let conn = self.bot_server(*run_id)?;
                Self::jobsrv_request(conn, 0, JobSrvReq::Stop(*run_id))
            }
            SrvManReq::Change(run_id, machine, options) => {
                options.check().map_err(|e| SrvManError::Err(failed!(e)))?;
                let conn = self.bot_server(*run_id)?;
                Self::jobsrv_request(conn, 0, JobSrvReq::Change(*run_id, machine.clone(), options.clone()))
            }
            SrvManReq::Shutdown => Err(SrvManError::Shutdown),
            SrvManReq::Subscribe(user_id, plugin_id, renew, expire) => {
                self.subscribe(*user_id, *plugin_id, *renew, *expire)
            }
            SrvManReq::Unsubscribe(user_id, plugin_id) => self.unsubscribe(*user_id, *plugin_id),
        }
    }

    fn shutdown(&mut self) {
        if let Some(c) = &self.conn {
            if let Err(e) = c.disconnect() {
                eprintln!("{e}")
            }
        }

        self.srvman.as_ref().unwrap().shutdown();
        let t_handles: Vec<Thread> = self
            .threads
            .lock()
            .unwrap()
            .iter()
            .map(|t| t.thread().clone())
            .collect();

        for t in &t_handles {
            let _ = t.unpark();
        }

        while let Some(t) = self.threads.lock().unwrap().pop() {
            let _ = t.join();
        }

        println!("Service Manager: Clean Shutdown");
        process::exit(0);
    }

    fn shutdown_signal() -> Self::Error {
        SrvManError::Shutdown
    }

    fn shutdown_request() -> Self::Request {
        SrvManReq::Shutdown
    }

    fn beat(&self) -> Result<(), com::status::Status> {
        Ok(())
    }

    fn conn(&self) -> &com::net::Connection {
        self.conn.as_ref().unwrap()
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    const MIN: &str = r#"
[system]
host = "127.0.0.1"
port = 2022
hb_port = 2023
http_port = 8080
interval = 30
timeout = 300

[database]
host = "127.0.0.1"
port = 3306
user = "root"
pswd = ""

[servers.datasrv]
host = "127.0.0.1"
port = 2021
user = "u"
exec = "/bin/datasrv"

[servers.jobsrv.1]
host = "127.0.0.1"
user = "u"
exec = "/bin/jobsrv"

[servers.codesrv]
"#;

    #[test]
    fn old_files_keep_working_with_the_old_defaults() {
        let s: SrvMan = toml::from_str(MIN).unwrap();
        let r = s.system.remote_options().unwrap();
        assert_eq!((r.ssh.as_str(), r.log_dir.as_str()), ("ssh", "~/.eztrading"));
        assert_eq!((r.startup_grace.as_secs(), r.restart_grace.as_secs()), (300, 30));
        assert_eq!(s.system.tls_files(), ("secret/cert.pem".to_owned(), "secret/key.pem".to_owned()));
        assert_eq!(config_path(None, None), "system.toml");
        assert_eq!(config_path(None, Some("/etc/ezt.toml".into())), "/etc/ezt.toml");
        assert_eq!(config_path(Some("a.toml".into()), Some("b.toml".into())), "a.toml");
    }

    #[test]
    fn options_env_and_secret_references() {
        let text = MIN.replace("timeout = 300", "timeout = 300\nlog_dir = \"/var/log/ezt\"\nssh_options = [\"-i\", \"/k\"]\nstartup_grace = 60")
            + "\n[env]\nEZT_LISTEN_BACKLOG = \"256\"\nSHARED = \"a\"\n";
        let s: SrvMan = toml::from_str(&text).unwrap();
        let r = s.system.remote_options().unwrap();
        assert_eq!((r.log_dir.as_str(), r.ssh_options.len(), r.startup_grace.as_secs()), ("/var/log/ezt", 2, 60));
        let env = |n: &str| (n == "DBPW").then(|| "pw".to_owned());

        let mut own = HashMap::new();
        own.insert("SHARED".to_owned(), "b".to_owned());
        let e = server_env(&s.env, &own, &[("EZTRADING_DB_PASSWORD", Some("pw".into())), ("TWELVEDATA_API_KEY", None)], &env).unwrap();
        assert_eq!(e, vec![("EZT_LISTEN_BACKLOG".to_owned(), "256".to_owned()), ("SHARED".to_owned(), "b".to_owned()), ("EZTRADING_DB_PASSWORD".to_owned(), "pw".to_owned())]);

        let bad = MIN.replace("timeout = 300", "timeout = 300\nlog_dir = \"/tmp/$(id)\"");
        let s: SrvMan = toml::from_str(&bad).unwrap();
        assert!(s.system.remote_options().is_err());
    }
}
