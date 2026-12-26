//! Studio as a client of the server cluster: it talks to `srvman` (the service manager) to put a
//! strategy on the cluster (upload, compile, load, launch) and to list and stop bots.
//!
//! The wire protocol is the one the CLI uses (`servers/com`). Requests are answered at once with a
//! job id, and the result of a job (a compile, a launch) arrives later as a pushed packet, which a
//! receiver thread stores so that a request can wait for it.

use com::net::{
    BotInfo, CodeSrvRep, ConnectionInternal, Handshake, JobSrvRep, Packet, SrvManListReq, SrvManRep, SrvManReq, Upload,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How Studio talks to srvman. Defaults below; each can be changed in Settings (section `cluster`).
#[derive(Debug, Clone, PartialEq)]
pub struct ClusterOptions {
    /// `host:port` of srvman; `None` turns the cluster features off.
    pub addr: Option<String>,
    /// The cluster's Studio token, needed to keep records on the cluster.
    pub token: Option<String>,
    pub request_timeout: Duration,
    /// Compiling a plugin takes a while (a C++ build).
    pub build_timeout: Duration,
    /// Finished deploy tasks kept for the UI.
    pub max_tasks: usize,
    /// How long a strategy deployed from Studio is subscribed for.
    pub subscription_days: i64,
}

impl Default for ClusterOptions {
    fn default() -> Self {
        Self { addr: None, token: None, request_timeout: Duration::from_secs(20), build_timeout: Duration::from_secs(300), max_tasks: 50, subscription_days: 365 }
    }
}

type Jobs = Arc<(Mutex<HashMap<u64, SrvManRep>>, Condvar)>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

struct Link {
    conn: ConnectionInternal,
    alive: Arc<AtomicBool>,
    _threads: Vec<std::thread::JoinHandle<com::status::Status>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.conn.disconnect();
        self.alive.store(false, Ordering::Relaxed);
    }
}

pub struct Cluster {
    opts: Mutex<ClusterOptions>,
    link: Mutex<Option<Link>>,
    jobs: Jobs,
    tasks: Mutex<BTreeMap<u64, Arc<Mutex<Task>>>>,
    next_task: AtomicU64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub label: String,
    /// `running`, `ok` or `failed`
    pub status: &'static str,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Task {
    pub id: u64,
    pub name: String,
    /// The cluster user it deploys as.
    pub user: u32,
    pub steps: Vec<Step>,
    pub done: bool,
    pub error: Option<String>,
    pub bot: Option<u32>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct DeployRequest {
    pub user: u32,
    pub name: String,
    pub source: String,
    /// The machine to launch (as named in the strategy, e.g. `Threshold`)
    pub machine: String,
    /// Parameter id -> text value
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    /// The bot's bar size in seconds (none: the engine's default)
    #[serde(default)]
    pub bar_seconds: Option<f64>,
    /// Start the bot with its AI calls stopped (every call uses its fallback)
    #[serde(default)]
    pub ai_stopped: bool,
    /// The money the bot's account starts with (none: 100,000)
    #[serde(default)]
    pub capital: Option<f64>,
    /// The order server's account the bot places real orders on (none: a simulated account)
    #[serde(default)]
    pub broker: Option<String>,
    /// Replace a running bot with a new one instead of having it carry on with what it holds
    #[serde(default)]
    pub fresh: bool,
    /// The trading calendar behind `session`, by its name in Settings (none: the one for the symbols
    /// among the parameters, or the default one).
    #[serde(default)]
    pub calendar: Option<String>,
    /// That calendar, filled in from Settings.
    #[serde(skip)]
    pub hours: Option<ezt_data::Calendar>,
}

impl DeployRequest {
    /// Fills in the trading calendar.
    pub fn choose_calendar(&mut self, calendars: &crate::session::Calendars) -> Result<(), String> {
        let reads = crate::model::parse(&self.source).is_ok_and(|s| crate::session::used_by(&s, Some(&self.machine)));
        if reads || self.calendar.is_some() {
            let symbols = self.params.values().flat_map(|v| v.split(',')).map(str::trim);
            self.hours = calendars.choose_for(self.calendar.as_deref(), symbols)?;
        }
        if reads && self.hours.is_none() {
            return crate::session::Sessions::Unset.ready();
        }
        Ok(())
    }

    fn options(&self) -> com::net::BotOptions {
        com::net::BotOptions { bar_seconds: self.bar_seconds, ai_stopped: self.ai_stopped, capital: self.capital, broker: self.broker.clone().filter(|b| !b.trim().is_empty()), calendar: self.hours.as_ref().and_then(|c| serde_json::to_string(c).ok()) }
    }
}

impl Cluster {
    pub fn new(addr: Option<String>) -> Arc<Cluster> {
        Self::with_options(ClusterOptions { addr, ..Default::default() })
    }

    pub fn with_options(opts: ClusterOptions) -> Arc<Cluster> {
        Arc::new(Cluster { opts: Mutex::new(opts), link: Mutex::new(None), jobs: Default::default(), tasks: Mutex::new(BTreeMap::new()), next_task: AtomicU64::new(1) })
    }

    pub fn options(&self) -> ClusterOptions {
        lock(&self.opts).clone()
    }

    /// Applies new options; a new address drops the current link (the next request reconnects).
    pub fn set_options(&self, opts: ClusterOptions) {
        let moved = {
            let mut cur = lock(&self.opts);
            let moved = cur.addr != opts.addr;
            *cur = opts;
            moved
        };
        if moved {
            lock(&self.link).take();
        }
    }

    pub fn configured(&self) -> bool {
        lock(&self.opts).addr.is_some()
    }

    pub fn addr(&self) -> Option<String> {
        lock(&self.opts).addr.clone()
    }

    fn connect(&self) -> Result<Link, String> {
        let addr = self.addr().ok_or("no srvman address is configured (set it in Settings, or start Studio with --srvman HOST:PORT)")?;
        let alive = Arc::new(AtomicBool::new(true));
        let (mut threads, conn) = ConnectionInternal::connect(&addr, None, alive.clone(), None).map_err(|e| format!("cannot reach srvman at {addr}: {e}"))?;
        // The server introduces itself first; answer as a client (the same handshake the CLI does).
        let hs = Handshake::from(conn.recv().map_err(|e| format!("no handshake from {addr}: {e}"))?);
        if !matches!(hs, Handshake::SrvMan(_)) {
            return Err(format!("{addr} is not a srvman (it says it is {hs:?})"));
        }
        conn.send(Handshake::CLI(hs.secret())).map_err(|e| format!("handshake with {addr} failed: {e}"))?;
        let jobs = self.jobs.clone();
        threads.push(conn.start_async_recv(move |p: Packet, _| {
            let rep = SrvManRep::from(p);
            let id = match &rep {
                SrvManRep::CodeSrv(id, _) | SrvManRep::JobSrv(id, _) => Some(*id),
                _ => None,
            };
            if let Some(id) = id {
                lock(&jobs.0).insert(id, rep);
                jobs.1.notify_all();
            }
        }));
        Ok(Link { conn, alive, _threads: threads })
    }

    /// One request/answer exchange. The protocol has no request ids, so an answer of the wrong
    /// kind (a stray or late reply to an earlier request) is skipped rather than believed.
    /// Reconnects once if the link has gone away.
    fn request(&self, req: SrvManReq) -> Result<SrvManRep, String> {
        let kind: fn(&SrvManRep) -> bool = match &req {
            SrvManReq::List(SrvManListReq::Clients) => |r| matches!(r, SrvManRep::Clients(_)),
            SrvManReq::List(SrvManListReq::Users) => |r| matches!(r, SrvManRep::Users(_)),
            SrvManReq::List(SrvManListReq::Bots) => |r| matches!(r, SrvManRep::Bots(_)),
            SrvManReq::List(SrvManListReq::Plugins) => |r| matches!(r, SrvManRep::JobSrv(_, JobSrvRep::AllPlugins(_))),
            SrvManReq::Upload(_) | SrvManReq::Build(..) | SrvManReq::LoadPlugin(..) | SrvManReq::Launch(..) | SrvManReq::LaunchWith(..) => |r| matches!(r, SrvManRep::Submitted(_)),
            SrvManReq::Stop(_) | SrvManReq::Change(..) | SrvManReq::SetAiStopped(..) | SrvManReq::BotLog(_) => |r| matches!(r, SrvManRep::JobSrv(..)),
            SrvManReq::EnsureUser(..) => |r| matches!(r, SrvManRep::UserId(_)),
            SrvManReq::Subscribe(..) | SrvManReq::Unsubscribe(..) => |r| matches!(r, SrvManRep::Successful),
            _ => |_| true,
        };
        let expect: Box<dyn Fn(&SrvManRep) -> bool> = match &req {
            // by its id: a late answer to an earlier request is not this one's
            SrvManReq::Providers(r) => {
                let id = r.id;
                Box::new(move |rep| matches!(rep, SrvManRep::Providers(got, _) if *got == id))
            }
            _ => Box::new(kind),
        };
        let request_timeout = self.options().request_timeout;
        let mut guard = lock(&self.link);
        for attempt in 0..2 {
            if guard.as_ref().map_or(true, |l| !l.conn.connected()) {
                *guard = Some(self.connect()?);
            }
            let link = guard.as_ref().unwrap();
            // the reply queue has no timeout of its own: give up through a watchdog
            let done = Arc::new(AtomicBool::new(false));
            let (d2, alive) = (done.clone(), link.alive.clone());
            std::thread::spawn(move || {
                let start = Instant::now();
                while !d2.load(Ordering::Relaxed) {
                    if start.elapsed() > request_timeout {
                        alive.store(false, Ordering::Relaxed);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
            let outcome = (|| -> Result<SrvManRep, Option<String>> {
                link.conn.send(req.clone()).map_err(|_| None)?;
                loop {
                    let rep = SrvManRep::from(link.conn.recv().map_err(|_| None)?);
                    match rep {
                        SrvManRep::Error(e) => return Err(Some(e.to_string())),
                        rep if expect(&rep) => return Ok(rep),
                        _ => continue, // not the answer to this request
                    }
                }
            })();
            done.store(true, Ordering::Relaxed);
            match outcome {
                Ok(rep) => return Ok(rep),
                Err(Some(message)) => return Err(message),
                Err(None) if attempt == 0 => *guard = None, // a stale link: reconnect and try once more
                Err(None) => return Err("srvman did not answer".into()),
            }
        }
        Err("srvman did not answer".into())
    }

    fn wait_job(&self, id: u64, timeout: Duration) -> Result<SrvManRep, String> {
        let start = Instant::now();
        let mut jobs = lock(&self.jobs.0);
        loop {
            if let Some(rep) = jobs.remove(&id) {
                return Ok(rep);
            }
            let left = timeout.checked_sub(start.elapsed()).ok_or_else(|| format!("job {id} did not finish in time"))?;
            jobs = self.jobs.1.wait_timeout(jobs, left.min(Duration::from_millis(500))).unwrap_or_else(|p| p.into_inner()).0;
        }
    }

    fn submit(&self, req: SrvManReq) -> Result<Vec<u64>, String> {
        match self.request(req)? {
            SrvManRep::Submitted(ids) => Ok(ids),
            other => Err(format!("unexpected answer from srvman: {other:?}")),
        }
    }

    // ---- reading -------------------------------------------------------------------

    pub fn status(&self) -> Value {
        if !self.configured() {
            return json!({ "configured": false });
        }
        let servers = match self.request(SrvManReq::List(SrvManListReq::Clients)) {
            Ok(SrvManRep::Clients(c)) => c,
            Ok(_) => vec![],
            Err(e) => return json!({ "configured": true, "connected": false, "addr": self.addr(), "error": e }),
        };
        let mut problems: Vec<String> = vec![];
        let users = match self.request(SrvManReq::List(SrvManListReq::Users)) {
            Ok(SrvManRep::Users(u)) => serde_json::to_value(u).unwrap_or(Value::Null),
            Ok(other) => {
                problems.push(format!("users: unexpected answer {other:?}"));
                json!([])
            }
            Err(e) => {
                problems.push(format!("users: {e}"));
                json!([])
            }
        };
        let plugins = match self.request(SrvManReq::List(SrvManListReq::Plugins)) {
            Ok(SrvManRep::JobSrv(_, JobSrvRep::AllPlugins(p))) => {
                let mut list: Vec<_> = p.into_iter().collect();
                list.sort_by_key(|(id, _)| *id);
                list.into_iter().map(|(id, p)| plugin_view(id, &p)).collect::<Vec<_>>()
            }
            Ok(other) => {
                problems.push(format!("plugins: unexpected answer {other:?}"));
                vec![]
            }
            Err(e) => {
                problems.push(format!("plugins: {e}"));
                vec![]
            }
        };
        let bots: Vec<BotInfo> = match self.request(SrvManReq::List(SrvManListReq::Bots)) {
            Ok(SrvManRep::Bots(b)) => b,
            Ok(other) => {
                problems.push(format!("bots: unexpected answer {other:?}"));
                vec![]
            }
            Err(e) => {
                problems.push(format!("bots: {e}"));
                vec![]
            }
        };
        json!({ "configured": true, "connected": true, "addr": self.addr(), "servers": servers, "users": users, "plugins": plugins, "bots": bots, "problems": problems })
    }

    /// Turns a running bot's AI kill switch on (`true`: every AI call uses its fallback) or off.
    pub fn set_bot_ai(&self, id: u32, stopped: bool) -> Result<(), String> {
        match self.request(SrvManReq::SetAiStopped(id, stopped))? {
            SrvManRep::JobSrv(_, JobSrvRep::Successful) => Ok(()),
            SrvManRep::JobSrv(_, JobSrvRep::Error(e)) => Err(e.to_string()),
            other => Err(format!("unexpected answer from srvman: {other:?}")),
        }
    }

    pub fn stop_bot(&self, id: u32) -> Result<(), String> {
        match self.request(SrvManReq::Stop(id))? {
            SrvManRep::JobSrv(_, JobSrvRep::Successful) => Ok(()),
            SrvManRep::JobSrv(_, JobSrvRep::Error(e)) => Err(e.to_string()),
            other => Err(format!("unexpected answer from srvman: {other:?}")),
        }
    }

    fn bots(&self) -> Result<Vec<BotInfo>, String> {
        match self.request(SrvManReq::List(SrvManListReq::Bots))? {
            SrvManRep::Bots(b) => Ok(b),
            other => Err(format!("unexpected answer from srvman: {other:?}")),
        }
    }

    /// The cluster user a bot belongs to (`None`: there is no such bot).
    pub fn bot_owner(&self, id: u32) -> Result<Option<u32>, String> {
        Ok(self.bots()?.into_iter().find(|b| b.id == id).map(|b| b.user_id))
    }

    /// What a bot printed lately, oldest first.
    pub fn bot_log(&self, id: u32) -> Result<Vec<String>, String> {
        match self.request(SrvManReq::BotLog(id))? {
            SrvManRep::JobSrv(_, JobSrvRep::BotLog(lines)) => Ok(lines),
            SrvManRep::JobSrv(_, JobSrvRep::Error(e)) => Err(e.to_string()),
            other => Err(format!("unexpected answer from srvman: {other:?}")),
        }
    }

    /// Every recorded run of a bot, newest first: running ones and finished ones.
    pub fn perf_list(&self) -> Result<Vec<com::perf::Summary>, String> {
        match self.request(SrvManReq::PerfList)? {
            SrvManRep::PerfList(l) => Ok(l),
            other => Err(format!("unexpected answer from srvman: {other:?}")),
        }
    }

    /// The latest recorded run of a bot, in full.
    pub fn perf_run(&self, id: u32, started: Option<i64>) -> Result<Option<com::perf::Perf>, String> {
        match self.request(SrvManReq::PerfRun(id, started)) {
            Ok(SrvManRep::Perf(p)) => Ok(Some(*p)),
            Ok(other) => Err(format!("unexpected answer from srvman: {other:?}")),
            Err(e) if e.contains("No performance is recorded") => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Carries out `op` on the providers the cluster keeps for `owner` (0: the admin).
    pub fn providers(&self, owner: u32, op: &ezt_data::remote::ProviderOp) -> Result<serde_json::Value, String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let token = self.options().token.ok_or("enter the cluster token in Settings > Server cluster first")?;
        let op = serde_json::to_string(op).map_err(|e| e.to_string())?;
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        match self.request(SrvManReq::Providers(com::net::RecordsReq { id, token, owner, op }))? {
            SrvManRep::Providers(_, result) => serde_json::from_str(&result?).map_err(|e| format!("the cluster's answer is not understood: {e}")),
            other => Err(format!("unexpected answer from srvman: {other:?}")),
        }
    }

    /// The cluster user of a Studio account, created the first time.
    pub fn account_user(&self, account: &str) -> Result<u32, String> {
        match self.request(SrvManReq::EnsureUser(account.to_owned(), crate::cluster_access::email_of(account)))? {
            SrvManRep::UserId(id) => Ok(id),
            other => Err(format!("unexpected answer from srvman: {other:?}")),
        }
    }

    /// Stops every bot of a Studio account (when the account is removed).
    pub fn stop_account_bots(&self, account: &str) -> Result<(), String> {
        let user = self.account_user(account)?;
        for b in self.bots()?.into_iter().filter(|b| b.user_id == user) {
            self.stop_bot(b.id)?;
        }
        Ok(())
    }

    // ---- deploying -------------------------------------------------------------------

    pub fn tasks(&self) -> Vec<Task> {
        lock(&self.tasks).values().rev().map(|t| lock(t).clone()).collect()
    }

    pub fn task(&self, id: u64) -> Option<Task> {
        lock(&self.tasks).get(&id).map(|t| lock(t).clone())
    }

    /// Starts the pipeline in the background and returns the task to poll.
    pub fn deploy(self: &Arc<Self>, req: DeployRequest) -> Result<u64, String> {
        if !self.configured() {
            return Err("no srvman address is configured".into());
        }
        let name = req.name.trim().to_owned();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') || name.len() > 60 {
            return Err("the plugin name needs letters, digits, `-` or `_` (up to 60)".into());
        }
        if req.source.len() > 256 * 1024 {
            return Err("the strategy is too large".into());
        }
        // Inline C++ is compiled and run natively on the cluster, so no Studio user may send it.
        if req.source.contains("{%") {
            return Err("strategies with inline C++ ({% ... %}) are not accepted from Studio: they would run as native code on the cluster. Upload them with the CLI if you trust them".into());
        }
        req.options().check()?;
        let id = self.next_task.fetch_add(1, Ordering::SeqCst);
        let task = Arc::new(Mutex::new(Task { id, name: name.clone(), user: req.user, steps: vec![], done: false, error: None, bot: None }));
        {
            let mut tasks = lock(&self.tasks);
            tasks.insert(id, task.clone());
            while tasks.len() > self.options().max_tasks {
                let first = *tasks.keys().next().unwrap();
                tasks.remove(&first);
            }
        }
        let me = self.clone();
        std::thread::Builder::new()
            .name(format!("cluster-deploy-{id}"))
            .spawn(move || {
                let r = me.run_deploy(&task, DeployRequest { name, ..req });
                let mut t = lock(&task);
                t.done = true;
                if let Err(e) = r {
                    if let Some(last) = t.steps.last_mut() {
                        if last.status == "running" {
                            last.status = "failed";
                            last.detail = e.clone();
                        }
                    }
                    t.error = Some(e);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(id)
    }

    fn run_deploy(&self, task: &Arc<Mutex<Task>>, req: DeployRequest) -> Result<(), String> {
        let step = |label: &str| {
            lock(task).steps.push(Step { label: label.to_owned(), status: "running", detail: String::new() });
        };
        let ok = |detail: String| {
            if let Some(s) = lock(task).steps.last_mut() {
                s.status = "ok";
                s.detail = detail;
            }
        };

        step("Checking the cluster");
        let existing: Option<u32> = match self.request(SrvManReq::List(SrvManListReq::Plugins))? {
            SrvManRep::JobSrv(_, JobSrvRep::AllPlugins(p)) => p.iter().find(|(_, e)| e.name == req.name && e.owner_id == req.user).map(|(id, _)| *id),
            _ => None,
        };
        let mut running: Vec<(u32, String)> = match self.request(SrvManReq::List(SrvManListReq::Bots))? {
            SrvManRep::Bots(b) => b.into_iter().filter(|b| Some(b.plugin_id) == existing && b.user_id == req.user).map(|b| (b.id, b.machine)).collect(),
            _ => vec![],
        };
        // The newest bot of this machine carries on with what it holds; any other is stopped.
        let keep = running.iter().filter(|(_, m)| !req.fresh && short_name(m) == req.machine).map(|(id, _)| *id).max();
        running.retain(|(id, _)| Some(*id) != keep);
        ok(match existing {
            Some(id) => match keep {
                Some(bot) => format!("plugin {id} exists; bot {bot} carries on with the new version"),
                None => format!("plugin {id} exists; {} running bot(s) of yours will be replaced", running.len()),
            },
            None => "a new plugin".into(),
        });

        step("Uploading the source");
        let ids = self.submit(SrvManReq::Upload(Upload { id: existing, user: Some(req.user), name: Some(req.name.clone()), source: Some(req.source.clone()), version: Some("1.0.0".into()), price: None }))?;
        let plugin_id = match self.wait_job(ids[0], self.options().request_timeout)? {
            SrvManRep::CodeSrv(_, CodeSrvRep::Successful(id, _, _)) => id,
            SrvManRep::CodeSrv(_, CodeSrvRep::Error(e)) => return Err(e.to_string()),
            other => return Err(format!("unexpected answer: {other:?}")),
        };
        ok(format!("plugin {plugin_id}"));

        step("Compiling on a code server (this takes a minute)");
        let ids = self.submit(SrvManReq::Build(plugin_id, false, None))?;
        let machines = match self.wait_job(ids[0], self.options().build_timeout)? {
            SrvManRep::CodeSrv(_, CodeSrvRep::Successful(_, _, m)) => m,
            SrvManRep::CodeSrv(_, CodeSrvRep::Error(e)) => return Err(e.to_string()),
            other => return Err(format!("unexpected answer: {other:?}")),
        };
        ok(format!("{} machine(s): {}", machines.len(), machines.iter().map(|m| short_name(&m.name)).collect::<Vec<_>>().join(", ")));

        let mut machine = machines
            .into_iter()
            .find(|m| short_name(&m.name) == req.machine)
            .ok_or_else(|| format!("the strategy has no machine named `{}`", req.machine))?;
        for (k, v) in &req.params {
            match machine.params.iter_mut().find(|p| &p.id == k) {
                Some(p) => p.set_value(v).map_err(|e| format!("parameter `{k}`: {e}"))?,
                None => return Err(format!("the machine has no parameter `{k}`")),
            }
        }

        if !running.is_empty() {
            step("Stopping the previous version");
            for (id, _) in &running {
                self.stop_bot(*id)?;
            }
            ok(format!("stopped {} bot(s)", running.len()));
        }

        step("Allowing the user to run it");
        let expire = com::chrono::Utc::now().naive_utc().date() + com::chrono::Duration::days(self.options().subscription_days);
        // a subscription that already exists is fine
        let _ = self.request(SrvManReq::Subscribe(req.user, plugin_id, false, expire));
        ok("subscribed".into());

        if let Some(bot) = keep {
            step("Updating the running bot's settings");
            match self.request(SrvManReq::Change(bot, machine.clone(), req.options()))? {
                SrvManRep::JobSrv(_, JobSrvRep::Successful) => {}
                SrvManRep::JobSrv(_, JobSrvRep::Error(e)) => return Err(format!("{}. To drop what it holds and start a new bot, choose to start over", e.to_string())),
                other => return Err(format!("unexpected answer: {other:?}")),
            }
            ok(format!("bot {bot}"));
        }

        step("Loading it on the job servers");
        let ids = self.submit(SrvManReq::LoadPlugin(plugin_id, true))?;
        let mut loaded = 0;
        for id in &ids {
            match self.wait_job(*id, self.options().build_timeout)? {
                SrvManRep::JobSrv(_, JobSrvRep::Plugin(..)) => loaded += 1,
                SrvManRep::JobSrv(_, JobSrvRep::Error(e)) => return Err(e.to_string()),
                other => return Err(format!("unexpected answer: {other:?}")),
            }
        }
        ok(format!("loaded on {loaded} server(s)"));

        if let Some(bot) = keep {
            lock(task).bot = Some(bot);
            return Ok(());
        }

        step("Starting the bot");
        let options = req.options();
        let ids = self.submit(if options == com::net::BotOptions::default() {
            SrvManReq::Launch(req.user, machine)
        } else {
            SrvManReq::LaunchWith(req.user, machine, options)
        })?;
        match self.wait_job(ids[0], self.options().request_timeout)? {
            SrvManRep::JobSrv(_, JobSrvRep::Successful) => {}
            SrvManRep::JobSrv(_, JobSrvRep::Error(e)) => return Err(e.to_string()),
            other => return Err(format!("unexpected answer: {other:?}")),
        }
        let bot = match self.request(SrvManReq::List(SrvManListReq::Bots))? {
            SrvManRep::Bots(b) => b.into_iter().filter(|b| b.plugin_id == plugin_id && b.user_id == req.user).map(|b| b.id).max(),
            _ => None,
        };
        lock(task).bot = bot;
        ok(match bot {
            Some(b) => format!("bot {b} is running"),
            None => "started".into(),
        });
        Ok(())
    }
}

fn short_name(machine: &str) -> String {
    machine.rsplit("::").next().unwrap_or(machine).to_owned()
}

fn plugin_view(id: u32, p: &com::net::PluginDBEntry) -> Value {
    let machines: Vec<Value> = p
        .machines
        .iter()
        .flatten()
        .map(|m| {
            let params: Vec<Value> = m
                .params
                .iter()
                .map(|q| {
                    let text = q.value_text();
                    json!({ "id": q.id, "name": q.name, "type": q.r#type, "value": text, "editable": text.is_some() })
                })
                .collect();
            json!({ "name": short_name(&m.name), "params": params })
        })
        .collect();
    json!({ "id": id, "name": p.name, "owner_id": p.owner_id, "owner": p.owner_name, "version": p.version, "published": p.published, "machines": machines })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_sent_when_no_cluster_is_configured() {
        let c = Cluster::new(None);
        assert!(!c.configured());
        assert_eq!(c.status()["configured"], false);
        let req = |source: &str| DeployRequest { user: 1, name: "x".into(), source: source.into(), machine: "M".into(), params: Default::default(), bar_seconds: None, ai_stopped: false, capital: None, broker: None, fresh: false, calendar: None, hours: None };
        assert!(c.deploy(req("machine M {}")).unwrap_err().contains("srvman"));
    }

    #[test]
    fn a_bot_takes_the_calendar_of_its_symbols_along() {
        let s = crate::settings::Settings::in_memory(std::sync::Arc::new(|_| None));
        crate::session::register(&s);
        let req = |source: &str| DeployRequest { user: 1, name: "x".into(), source: source.into(), machine: "M".into(), params: Default::default(), bar_seconds: None, ai_stopped: false, capital: None, broker: None, fresh: false, calendar: None, hours: None };
        let calendars = || crate::session::Calendars::read(&s);
        let reads = "machine M { param sym: Symbol = \"AAA\"; init { launch (p, A); } process p { listen Tickers[sym]; state A: goto B on session.is_open; state B; } }";
        assert!(req(reads).choose_calendar(&calendars()).unwrap_err().contains("Trading calendars"));
        s.import(&serde_json::from_str(include_str!("../../../examples/calendars/us-stocks.json")).unwrap()).unwrap();
        let mut r = req(reads);
        r.choose_calendar(&calendars()).unwrap();
        let options = r.options();
        assert!(options.check().is_ok() && options.schedule().unwrap().is_some());
        // a strategy that does not read it takes none
        let mut r = req("machine M { init { launch (p, A); } process p { state A; } }");
        r.choose_calendar(&calendars()).unwrap();
        assert!(r.options().calendar.is_none());
    }

    #[test]
    fn names_and_inline_cpp_are_checked_before_anything_is_sent() {
        let c = Cluster::new(Some("127.0.0.1:1".into()));
        let req = |name: &str, source: &str| DeployRequest { user: 1, name: name.into(), source: source.into(), machine: "M".into(), params: Default::default(), bar_seconds: None, ai_stopped: false, capital: None, broker: None, fresh: false, calendar: None, hours: None };
        assert!(c.deploy(req("bad name!", "machine M {}")).unwrap_err().contains("letters, digits"));
        assert!(c.deploy(req("ok", "machine M { {% system(\"x\"); %} }")).unwrap_err().contains("inline C++"));
        assert!(c.deploy(req("ok", &"x".repeat(300_000))).unwrap_err().contains("too large"));
        let bars = |s: f64| DeployRequest { bar_seconds: Some(s), ..req("ok", "machine M {}") };
        assert!(c.deploy(bars(0.0)).unwrap_err().contains("bar size"));
        assert!(c.deploy(bars(1e9)).unwrap_err().contains("bar size"));
        // the AI switch of a bot goes to srvman, so it fails cleanly when srvman is not there
        assert!(c.set_bot_ai(3, true).is_err());
        assert!(Cluster::new(None).set_bot_ai(3, true).unwrap_err().contains("srvman"));
        // an unreachable srvman is reported by the task, not by a hang
        let id = c.deploy(req("ok", "machine M {}")).unwrap();
        for _ in 0..100 {
            if c.task(id).map_or(false, |t| t.done) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let t = c.task(id).unwrap();
        assert!(t.done && t.error.as_deref().unwrap_or("").contains("cannot reach srvman"), "{t:?}");
    }
}
