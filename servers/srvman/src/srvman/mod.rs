use com::chrono::NaiveDate;
use com::mysql::prelude::Queryable;
use com::mysql::{params, PooledConn};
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

mod server;

#[derive(Deserialize, Debug)]
pub struct SrvMan {
    pub name: Option<String>,
    pub system: System,
    pub database: Database,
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
    db_conn_str: String,

    #[serde(skip)]
    db: Option<PooledConn>,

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
pub struct Database {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pswd: String,
}

#[derive(Deserialize, Debug)]
pub struct Servers {
    pub datasrv: DataServer,
    pub jobsrv: HashMap<String, JobServer>,
    pub codesrv: HashMap<String, CodeServer>,
}

#[derive(Deserialize, Debug)]
pub struct DataServer {
    pub host: String,
    pub exec: String,
    pub port: u16,
    pub user: String,
    pub apikey: Option<String>,
    pub workspace: Option<String>,
    /// Symbols streamed in real time (default: AAPL, BTC/USD)
    pub symbols: Option<Vec<String>>,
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
        use com::db::Database;
        let path = config_path(std::env::args().nth(1), std::env::var("EZT_SYSTEM_CONFIG").ok());
        let mut this: Self = convert!(toml::from_str(
            convert!(std::fs::read_to_string(&path))?.as_str()
        ))?;
        let env = |n: &str| std::env::var(n).ok();
        let db_password = this.database.pswd.clone();
        this.db_conn_str = format!(
            "mysql://{}:{}@{}:{}/eztrading",
            this.database.user, db_password, this.database.host, this.database.port
        );
        this.db = Some(Self::new_pool(&this.db_conn_str)?);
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

        // Secrets reach the servers as environment variables over ssh's stdin, never as arguments.
        let dbsrv = &this.database;
        let db = format!("--db {}:{} --db-user {}", dbsrv.host, dbsrv.port, dbsrv.user);
        let db_secret = ("EZTRADING_DB_PASSWORD", Some(db_password.clone()));
        let bad_env = |name: &str, e: String| failed!(format!("{path}: environment for {name}: {e}"));

        let datasrv = &this.servers.datasrv;
        let datasrv_addr = format!("{}:{}", datasrv.host, datasrv.port);
        let apikey = match &datasrv.apikey {
            Some(k) => Some(expand(k, &env).map_err(|e| bad_env("datasrv", e))?),
            None => None,
        };
        let datasrv_env = server_env(&this.env, &datasrv.env, &[db_secret.clone(), ("TWELVEDATA_API_KEY", apikey)], &env)
            .map_err(|e| bad_env("datasrv", e))?;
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
                datasrv.symbols.as_ref().map(|s| format!("--symbols {}", s.join(","))).unwrap_or_default(),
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
                server_env(&this.env, &codesrv.env, &[db_secret.clone()], &env).map_err(|e| bad_env(&format!("codesrv.{id}"), e))?,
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
            srvman.add(RemoteServer::new(
                &format!("jobsrv-{id}"),
                jobsrv.user.clone(),
                jobsrv.host.clone(),
                args,
                server_env(&this.env, &jobsrv.env, &[db_secret.clone()], &env).map_err(|e| bad_env(&format!("jobsrv.{id}"), e))?,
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
        if let Some(db_conn) = &mut self.db {
            db_conn
                .exec_drop(
                    r"INSERT INTO subscriptions (user_id, plugin_id, renew, expire)
                VALUES (:user_id, :plugin_id, :renew, :expire)",
                    params! {
                        "user_id" => &user_id,
                        "plugin_id" => &plugin_id,
                        "renew" => &renew,
                        "expire" => &expire,
                    },
                )
                .map_err(|e| SrvManError::Err(failed!(e)))?;
            Ok(SrvManRep::Successful)
        } else {
            Err(SrvManError::Err(failed!("No DB Connection")))
        }
    }

    fn unsubscribe(
        &mut self,
        user_id: UserId,
        plugin_id: PluginId,
    ) -> Result<SrvManRep, SrvManError> {
        if let Some(db_conn) = &mut self.db {
            db_conn
                .exec_drop(
                    r"DELETE FROM subscriptions WHERE user_id=:user_id AND plugin_id=:plugin_id",
                    params! {
                        "user_id" => &user_id,
                        "plugin_id" => &plugin_id,
                    },
                )
                .map_err(|e| SrvManError::Err(failed!(e)))?;
            Ok(SrvManRep::Successful)
        } else {
            Err(SrvManError::Err(failed!("No DB Connection")))
        }
    }
}

impl com::db::Database for SrvMan {
    fn db_conn(&mut self) -> &mut Option<PooledConn> {
        &mut self.db
    }

    fn db_conn_str(&self) -> &str {
        &self.db_conn_str
    }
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
                let Some(conn) = self.db.as_mut() else {
                    return Err(SrvManError::Err(failed!("No DB Connection")));
                };
                let mut users: Vec<User> = User::download_all(conn).map_err(SrvManError::Err)?.into_values().collect();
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
                    out.push(format!("jobsrv-{id} {} capacity {} {}", j.host, j.cap.unwrap_or(1), up(&j.conn)));
                }
                Ok(SrvManRep::Clients(out))
            }
            SrvManListReq::Bots => {
                let Some(conn) = self.db.as_mut() else {
                    return Err(SrvManError::Err(failed!("No DB Connection")));
                };
                let rows: Vec<(u32, u32, u32, String, String, Option<u32>)> = conn
                    .query("SELECT bots.id, bots.user_id, bots.plugin_id, plugins.name, bots.machine, bots.server_id FROM bots INNER JOIN plugins ON plugins.id = bots.plugin_id ORDER BY bots.id")
                    .map_err(|e| SrvManError::Err(failed!(e)))?;
                Ok(SrvManRep::Bots(
                    rows.into_iter()
                        .map(|(id, user_id, plugin_id, plugin_name, json, server)| BotInfo {
                            id,
                            user_id,
                            plugin_id,
                            plugin_name,
                            machine: serde_json::from_str::<com::data::Machine>(&json).map(|m| m.name).unwrap_or_default(),
                            server,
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
            SrvManReq::List(list) => self.list(list),
            SrvManReq::Stop(run_id) => {
                let Some(conn) = self.db.as_mut() else {
                    return Err(SrvManError::Err(failed!("No DB Connection")));
                };
                let server: Option<Option<u32>> = conn
                    .exec_first("SELECT server_id FROM bots WHERE id = :id", params! { "id" => run_id })
                    .map_err(|e| SrvManError::Err(failed!(e)))?;
                let Some(server) = server else {
                    return Err(SrvManError::Err(failed!(format!("No bot {run_id} is running"))));
                };
                let target = match server {
                    Some(id) => match self.jobsrv_by_index.get(&id).cloned() {
                        Some(name) => self.servers.jobsrv.get_mut(&name).map(|j| &mut j.conn),
                        None => None,
                    },
                    None => None,
                };
                let Some(conn) = target else {
                    return Err(SrvManError::Err(failed!(format!("The server of bot {run_id} is not known to this srvman"))));
                };
                Self::jobsrv_request(conn, 0, JobSrvReq::Stop(*run_id))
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
