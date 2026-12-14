use chrono::{NaiveDate, Utc};
use com::{
    api::{PluginAPI, SchApi},
    convert,
    data::{Machine, Param, Ticker},
    db::{self, DbConfig, Store, StoredBot},
    dylib_file_extension, failed,
    net::{man::HeartBeat, *},
    status::{ErrorCode, Status},
};
use ai::{AiHost, EngineHooks, RunAi};
use crossbeam_channel::*;
use dlopen::wrapper::Container;
use sch::Scheduler;
use std::{collections::{HashMap, HashSet}, fs::OpenOptions, io::Write, net::SocketAddr, path::Path};

pub mod ai;
mod logs;
pub mod orders;
mod perf;
pub mod state;
pub mod sch;

pub struct Plugin {
    api: PluginAPI,
    name: String,
    active_users: HashSet<UserId>,
    /// The runtime's per-run hooks (AI chain, kill switch, bar size).
    hooks: EngineHooks,
}

/// How long a stop waits for a trade under way.
const HALT_WAIT_MS: std::ffi::c_uint = 10_000;

pub struct Run {
    user_id: u32,
    plugin_id: u32,
    machine_name: String,
    machine_json: String,
    /// Of the runtime this bot runs in (a reloaded plugin has another).
    halt: Option<ai::HaltFn>,
    sch_idx: usize,
    handle: *mut std::ffi::c_void,
    options: BotOptions,
    ai: RunAi,
}

/// How long until a bot that could not be started is tried again.
const RETRY_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

pub struct JobSrv {
    pub api: Container<SchApi>,
    schedulers: Vec<Scheduler>,
    runs: HashMap<RunId, Run>,
    plugins: HashMap<PluginId, Plugin>,
    datasrv_conn: Connection,
    hb: Option<HeartBeat>,
    sch_idx: usize,
    workspace: String,
    db: Box<dyn Store>,
    /// The id srvman gave this server (bots are stored with it so each server restores only its own)
    server_id: Option<usize>,
    /// The AI connections bots use, from the database.
    ai: AiHost,
    /// Where bot performance records are kept.
    db_config: DbConfig,
    /// Plugins with a bot that could not be started, and when to try again.
    waiting: HashSet<PluginId>,
    retried: std::time::Instant,
}

unsafe impl Send for JobSrv {}

impl JobSrv {
    pub fn new(
        mut scheduler_lib_path: String,
        datasrv_ip: &str,
        db_config: DbConfig,
        workspace: String,
        srvman: Option<(String, usize)>,
    ) -> Result<Self, Status> {
        let server_id = srvman.as_ref().map(|s| s.1);
        let datasrv_conn = Self::connect(ServerConnection::AsClient(datasrv_ip.into()), Handshake::JobSrv(0))?;
        // The data server pushes prices without being asked; feed them to our own request loop.
        {
            let tx = datasrv_conn.tx.clone();
            datasrv_conn.start_async_recv(move |p, addr| {
                let _ = tx.send((p, None, addr));
            });
        }
        let plugins_dir = format!("{}/plugins", workspace);
        if !Path::new(&plugins_dir).exists() {
            convert!(std::fs::create_dir_all(plugins_dir))?;
        }
        scheduler_lib_path += "\0";
        let db = db::open(&db_config)?;
        let perf_db = db_config.clone();
        let ai = AiHost::open(Path::new(&workspace), &db_config).map_err(|e| failed!(e, ErrorCode::Database))?;
        println!("{}", ai.describe());
        Ok(Self {
            api: SchApi::new(scheduler_lib_path)?,
            schedulers: vec![],
            runs: HashMap::new(),
            plugins: HashMap::new(),
            sch_idx: 0,
            workspace,
            hb: if let Some(sys) = srvman {
                Some(HeartBeat::new(sys.0.as_str(), sys.1)?)
            } else {
                None
            },
            datasrv_conn,
            db,
            server_id,
            ai,
            db_config: perf_db,
            waiting: HashSet::new(),
            retried: std::time::Instant::now(),
        })
    }

    fn plugin_subscribers(&mut self, plugin_id: u32) -> Result<Vec<(UserId, NaiveDate)>, Status> {
        self.db.subscribers(plugin_id)
    }

    fn download_dylib(
        &mut self,
        filename: &str,
        plugin_id: u32,
        force: bool,
    ) -> Result<PluginName, Status> {
        if force || !Path::new(&filename).exists() {
            match self.db.plugin_lib(plugin_id)? {
                Some((name, Some(data))) => {
                    // save to file
                    let mut file = convert!(OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .open(&filename))?;
                    // Write a slice of bytes to the file
                    convert!(file.write_all(data.as_slice()))?;
                    Ok(name)
                }
                Some((name, None)) => Err(failed!(
                    format!("Plugin '{name}' (id={plugin_id}) has not been compiled, yet."),
                    ErrorCode::Database
                )),
                None => Err(failed!(format!("No plugin with id {plugin_id}"), ErrorCode::Database)),
            }
        } else {
            self.db
                .plugin_name(plugin_id)?
                .ok_or_else(|| failed!(format!("No plugin with id {plugin_id}"), ErrorCode::Database))
        }
    }

    pub fn load_plugin(
        &mut self,
        plugin_id: u32,
        force_download: bool,
    ) -> Result<&mut Plugin, Status> {
        if !force_download && self.plugins.contains_key(&plugin_id) {
            return Ok(self.plugins.get_mut(&plugin_id).unwrap());
        }
        // Every load writes a new file: overwriting a library that is mapped into this process
        // crashes it (SIGBUS), and a rebuilt plugin has to replace the one that is loaded.
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let dir = format!("{}/plugins", self.workspace);
        let mut lib_path = format!("{dir}/plugin_{plugin_id}_{stamp}{}", dylib_file_extension());
        println!("Downloading plugin from {lib_path} ...");
        let name = self.download_dylib(&lib_path, plugin_id, true)?;
        lib_path += "\0";
        let mut api = PluginAPI::new();
        let hooks;
        unsafe {
            use com::libc;
            println!(">> loading plugin ...");
            let hdl = libc::dlopen(lib_path.as_bytes().as_ptr() as *const std::ffi::c_char, libc::RTLD_LAZY);
            hooks = EngineHooks::load(hdl);
            if !hooks.tracks_accounts() {
                eprintln!(
                    "Plugin {plugin_id} was built before bots had their own account: rebuild it to record how its bots perform."
                );
            }
            if !hooks.available() {
                eprintln!(
                    "Plugin {plugin_id} was built before bots had their own AI connection, kill switch and bar size: \
                     rebuild it; until then its AI calls use their fallbacks and its bars use the default size."
                );
            }
            if self.api.load(hdl, &mut api.handle) {
                api.cnt = self.api.get_contents(&api);
            } else {
                eprintln!("Plugin load failed");
                return Err(failed!(format!("Plugin {plugin_id} could not be loaded")));
            }
        }
        // Running bots move to the new version and keep their state. Nothing is touched unless
        // every one of them can.
        let running: Vec<u32> = self.runs.iter().filter(|(_, r)| r.plugin_id == plugin_id).map(|(id, _)| *id).collect();
        self.can_upgrade(&running, &api, &hooks)?;
        for run_id in running {
            println!("Upgrading bot {run_id} to the new version of plugin {plugin_id}");
            self.stop_running(run_id, false)?;
        }
        // the previous copy stays mapped (its machines are stopped), but its file is no longer needed
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let keep = lib_path.trim_end_matches('\0').rsplit('/').next().unwrap_or("").to_owned();
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with(&format!("plugin_{plugin_id}")) && n != keep {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        self.plugins.insert(plugin_id, Plugin { api, name, active_users: HashSet::new(), hooks });
        self.restore_bots(plugin_id);
        Ok(self.plugins.get_mut(&plugin_id).unwrap())
    }

    /// Whether each of these running bots can carry on with a newly built version.
    fn can_upgrade(&mut self, running: &[u32], api: &PluginAPI, hooks: &EngineHooks) -> Result<(), Status> {
        for &run_id in running {
            let stored = self.db.bot(run_id)?.ok_or_else(|| failed!(format!("Bot {run_id} is not stored")))?;
            let old: Machine = serde_json::from_str(&stored.machine).map_err(|e| failed!(format!("Bot {run_id}: {e}")))?;
            let refuse = |why: String| Err(failed!(format!("Bot {run_id} can't move to the new version: {why}. Nothing was changed")));
            let Some(new) = api.machines().iter().find(|m| m.name == old.name) else {
                return refuse(format!("it has no machine `{}`", old.name));
            };
            if let Some(p) = old.params.iter().find(|p| !new.params.iter().any(|n| n.id == p.id && n.r#type == p.r#type)) {
                return refuse(format!("the parameter `{}` is gone or has another type", p.id));
            }
            if hooks.state().is_none() || (self.runs[&run_id].options.broker.is_some() && hooks.orders().is_none()) {
                return refuse("it was built for an older runtime".into());
            }
        }
        Ok(())
    }

    /// Change what a running bot is started with next time.
    fn change(&mut self, run_id: u32, machine: &Machine, options: &BotOptions) -> Result<(), Status> {
        options.check().map_err(|e| failed!(e))?;
        let Some(run) = self.runs.get_mut(&run_id) else {
            return Err(failed!(format!("No bot {run_id} is running on this server")));
        };
        if options.broker != run.options.broker || options.capital() != run.options.capital() {
            return Err(failed!("A running bot's account and starting money can't be changed: stop it and start another"));
        }
        if run.machine_name.trim_end_matches('\0') != machine.name {
            return Err(failed!(format!("Bot {run_id} runs another machine")));
        }
        self.db.update_bot(run_id, &convert!(serde_json::to_string(machine))?)?;
        options.save(self.db.as_mut(), run_id)?;
        run.options = options.clone();
        Ok(())
    }

    /// After a restart: load the plugins of the bots stored for this server and start them again.
    pub fn restore(&mut self) {
        let server_id = self.server_id.map(|i| i as i64);
        let ids = match self.db.bot_plugins(server_id) {
            Ok(ids) => ids,
            Err(e) => {
                eprintln!("Could not read the stored bots: {e}");
                return;
            }
        };
        for id in ids {
            if let Err(e) = self.load_plugin(id, false) {
                eprintln!("Could not restore the bots of plugin {id}: {e}");
            }
        }
    }

    /// Start the bots stored for this plugin and server that are not running yet (after a restart).
    fn restore_bots(&mut self, plugin_id: u32) {
        if self.schedulers.is_empty() {
            return;
        }
        let server_id = self.server_id.map(|i| i as i64);
        let rows = match self.db.server_bots(plugin_id, server_id) {
            Ok(rows) => rows,
            Err(e) => {
                eprintln!("Could not read the stored bots of plugin {plugin_id}: {e}");
                return;
            }
        };
        for StoredBot { id: run_id, user_id, machine: json, .. } in rows {
            if self.runs.contains_key(&run_id) {
                continue;
            }
            let options = BotOptions::load(self.db.as_mut(), run_id).unwrap_or_else(|e| {
                eprintln!("Could not read the settings of bot {run_id} (using the defaults): {e}");
                BotOptions::default()
            });
            match serde_json::from_str::<Machine>(&json) {
                Ok(machine) => match self.relaunch(&machine, user_id, run_id, &options, false) {
                    Ok(_) => {
                        println!("Restored bot {run_id} ({}) for user {user_id}", machine.name);
                        self.listen_to(&machine);
                    }
                    Err(e) => {
                        eprintln!("Could not restore bot {run_id} (it will be tried again): {e}");
                        self.waiting.insert(plugin_id);
                    }
                },
                Err(e) => eprintln!("Could not read bot {run_id}: {e}"),
            }
        }
    }

    /// Ask the data server for the symbols a machine works with (its `Vec<Symbol>` parameters).
    fn listen_to(&mut self, machine: &Machine) {
        let mut symbols: Vec<String> = vec![];
        for p in &machine.params {
            if p.r#type.contains("Symbol") {
                let bytes: Vec<u8> = (0..p.value.data.len() / 2)
                    .filter_map(|i| u8::from_str_radix(&p.value.data[2 * i..2 * i + 2], 16).ok())
                    .take(p.value.size)
                    .collect();
                if let Ok(text) = String::from_utf8(bytes) {
                    symbols.extend(text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned));
                }
            }
        }
        symbols.sort();
        symbols.dedup();
        if !symbols.is_empty() {
            if let Err(e) = self.datasrv_conn.request::<DataSrvReq, DataSrvRep>(DataSrvReq::Listen(symbols.clone())) {
                eprintln!("Could not subscribe to {symbols:?}: {e}");
            } else {
                println!("Listening to {symbols:?}");
            }
        }
    }

    /// Hand a new price to every loaded plugin and wake the jobs that wait for it.
    fn push_ticker(&mut self, symbol: &str, t: &Ticker) {
        let Ok(sym) = std::ffi::CString::new(symbol) else { return };
        if std::env::var("EZT_TRACE_TICKS").is_ok() {
            println!("tick {symbol} {:.4} -> {} plugin(s)", t.close, self.plugins.len());
        }
        let handles: Vec<*mut std::ffi::c_void> = self.schedulers.iter().map(|s| s.handle()).collect();
        for plugin in self.plugins.values() {
            unsafe {
                self.api.update_ticker(
                    plugin.api.handle() as *const _,
                    sym.as_ptr(),
                    t.datetime,
                    t.open,
                    t.high,
                    t.low,
                    t.close,
                    t.volume as i32,
                    handles.as_ptr(),
                    handles.len(),
                );
            }
        }
    }

    pub fn get_plugin_id(&mut self, machine: &str) -> Result<PluginId, Status> {
        if self.schedulers.is_empty() {
            Err(failed!("No scheduler is running"))
        } else if let Some((_, plugin_id)) = self.machines().get(machine) {
            Ok(*plugin_id)
        } else {
            Err(failed!(format!(
                "No such machine name as '{}'",
                machine
            )))
        }
    }

    /// Launch a machine without saving it to the database (loading) and return the scheduler index
    pub fn relaunch(&mut self, machine: &Machine, user_id: u32, run_id: u32, options: &BotOptions, fresh: bool) -> Result<usize, Status> {
        if self.schedulers.is_empty() {
            Err(failed!("No scheduler is running"))
        } else if let Some((_, plugin_id)) = self.machines().get(&machine.name) {
            // `machine` keeps the parameters the user chose (not the plugin's defaults)
            self.sch_idx = (self.sch_idx + 1) % self.schedulers.len();
            let subscribers = self.plugin_subscribers(*plugin_id)?.clone();
            let subscribers: HashMap<UserId, NaiveDate> = subscribers.into_iter().collect();
            let plugin = self.plugins.get_mut(&plugin_id).unwrap();
            if let Some(exp) = subscribers.get(&user_id) {
                if exp >= &Utc::now().naive_utc().date() {
                    let sch = &mut self.schedulers[self.sch_idx];
                    let machine_name = format!("{}\0", machine.name);
                    let machine_json = format!("{}\0", serde_json::to_string(&machine).unwrap());
                    plugin.active_users.insert(user_id);
                    // The bot's own AI chain, kill switch and bar size go to the machine the
                    // plugin builds next on this thread.
                    let ai = self.ai.for_run(run_id, options);
                    plugin.hooks.prepare(&ai, options);
                    plugin.hooks.number(run_id);
                    plugin.hooks.capital(options.capital());
                    let saving = plugin.hooks.state();
                    let trading = match &options.broker {
                        Some(connection) => match (plugin.hooks.orders(), saving) {
                            (_, _) if !orders::available() => return Err(failed!("This job server has no order server, so it can't run a bot with a brokerage account")),
                            (Some(hooks), Some(_)) => Some((connection, hooks)),
                            _ => return Err(failed!("The strategy was built before bots could place real orders: build it again")),
                        },
                        None => None,
                    };
                    let restored = match saving {
                        Some(hooks) => match state::restore(&self.db_config, run_id, hooks) {
                            Ok(r) => Some((hooks, r)),
                            // Without knowing what it holds, a bot with real money must not start.
                            Err(e) => {
                                state::forget(run_id, false);
                                return Err(failed!(format!("Bot {run_id}: {e}"), ErrorCode::Database));
                            }
                        },
                        None => {
                            println!("Bot {run_id}: built before state was saved, so it starts fresh after a restart (deploy it again to change that)");
                            None
                        }
                    };
                    let saved_state = restored.as_ref().and_then(|(_, r)| r.state.as_deref());
                    if let Some((connection, hooks)) = trading {
                        let record = restored.as_ref().and_then(|(_, r)| r.orders.clone());
                        if let Err(e) = orders::attach(run_id, user_id, connection, fresh, record, hooks) {
                            state::forget(run_id, false);
                            return Err(failed!(format!("Bot {run_id}: {e}")));
                        }
                        unsafe { (hooks.next_brokered)(1) };
                    }
                    if let (Some(hooks), Some(state)) = (saving, saved_state) {
                        state::give(hooks, state);
                        println!("Bot {run_id} carries on from its saved state");
                    }
                    let handle = unsafe {
                        self.api.launch_machine(
                            plugin.api.handle,
                            user_id,
                            sch.handle(),
                            machine_name.as_ptr() as *mut std::ffi::c_char,
                            machine_json.as_ptr() as *mut std::ffi::c_char,
                        )
                    };
                    if let Err(e) = sch.add_machine(handle) {
                        state::forget(run_id, false);
                        orders::forget(run_id);
                        self.ai.retire(ai);
                        return Err(e);
                    }
                    if saving.is_some() {
                        state::watch(run_id, handle);
                    }
                    orders::watch(run_id, handle);
                    if let Some(book) = plugin.hooks.book().filter(|_| plugin.hooks.tracks_accounts()) {
                        perf::start(&self.db_config, run_id, user_id, &plugin.name, machine.name.as_str(), options.capital(), handle, book);
                    }
                    self.runs.insert(
                        run_id,
                        Run {
                            user_id,
                            plugin_id: *plugin_id,
                            halt: plugin.hooks.halt(),
                            machine_name,
                            machine_json,
                            sch_idx: self.sch_idx,
                            handle,
                            options: options.clone(),
                            ai,
                        },
                    );
                    Ok(self.sch_idx)
                } else {
                    Err(failed!(format!("User {user_id}'s subscription to plugin {plugin_id} has been expired")))
                }
            } else {
                Err(failed!(format!("User {user_id} does not subscribe to plugin {plugin_id}")))
            }
        } else {
            Err(failed!(format!(
                "No such machine name as '{}'",
                machine.name
            )))
        }
    }

    /// Launch a machine and save it to the database (the bot is only kept if it starts)
    pub fn launch(&mut self, machine: &Machine, user_id: u32, options: &BotOptions) -> Result<usize, Status> {
        options.check().map_err(|e| failed!(e))?;
        let plugin_id = self.get_plugin_id(&machine.name)?;
        let bot = StoredBot {
            id: 0,
            user_id,
            plugin_id,
            plugin_name: None,
            machine: convert!(serde_json::to_string(machine))?,
            server_id: self.server_id.map(|i| i as i64),
        };
        self.db.begin()?;
        let run_id = match self.db.add_bot(&bot) {
            Ok(id) => id,
            Err(e) => {
                let _ = self.db.rollback();
                return Err(e);
            }
        };
        if let Err(e) = options.save(self.db.as_mut(), run_id) {
            let _ = self.db.rollback();
            return Err(e);
        }
        // Stored before it starts, with no transaction held: the order server writes to the same
        // database while the bot is starting. A bot that can't start is removed again.
        self.db.commit()?;
        match self.relaunch(machine, user_id, run_id, options, true) {
            Ok(idx) => {
                self.listen_to(machine);
                Ok(idx)
            }
            Err(e) => {
                self.db.remove_bot(run_id)?;
                BotOptions::remove(self.db.as_mut(), run_id)?;
                Err(e)
            }
        }
    }

    pub fn stop(&mut self, run_id: u32) -> Result<(), Status> {
        if !self.runs.contains_key(&run_id) {
            return Err(failed!(format!("No bot {run_id} is running on this server")));
        }
        self.stop_running(run_id, true)?;
        state::forget(run_id, true);
        self.db.remove_bot(run_id)?;
        BotOptions::remove(self.db.as_mut(), run_id)
    }

    /// Turn a running bot's AI kill switch on or off, and keep it with the bot.
    pub fn set_ai_stopped(&mut self, run_id: u32, stopped: bool) -> Result<(), Status> {
        let Some(run) = self.runs.get_mut(&run_id) else {
            return Err(failed!(format!("No bot {run_id} is running on this server")));
        };
        let mut options = run.options.clone();
        options.ai_stopped = stopped;
        options.save(self.db.as_mut(), run_id)?;
        run.options = options;
        run.ai.set_stopped(stopped);
        if let Some(p) = self.plugins.get(&run.plugin_id) {
            // The runtime's own switch: a stopped bot's calls don't even reach this server.
            unsafe { p.hooks.set_stopped(run.handle, stopped) };
        }
        println!("Bot {run_id}: AI calls {}", if stopped { "stopped" } else { "allowed again" });
        Ok(())
    }

    /// Stop a running bot, leaving what is stored of it. `for_good`: it will not be started again,
    /// so its working orders are cancelled.
    fn stop_running(&mut self, run_id: u32, for_good: bool) -> Result<(), Status> {
        let Some(run) = self.runs.remove(&run_id) else {
            return Err(failed!(format!("No bot {run_id} is running on this server")));
        };
        // No more orders, and one under way is recorded before the record is closed.
        if let Some(halt) = run.halt {
            if unsafe { halt(run.handle, HALT_WAIT_MS) } == 0 {
                eprintln!("Bot {run_id} did not finish its trade in time; it may be missing from its history");
            }
        }
        if for_good {
            orders::close(run_id);
        } else {
            // What it holds now is what the next version starts with.
            state::flush(true);
        }
        state::forget(run_id, false);
        orders::forget(run_id);
        perf::finish(&self.db_config, run_id);
        println!("Stopping bot {run_id} for user {} (machine {} from plugin {})", run.user_id, run.machine_name.trim_end_matches('\0'), run.plugin_id);
        unsafe { self.api.stop_machine(run.handle) };
        if let Some(sch) = self.schedulers.get_mut(run.sch_idx) {
            sch.forget_machine(run.handle);
        }
        if !self.runs.values().any(|r| r.user_id == run.user_id && r.plugin_id == run.plugin_id) {
            if let Some(p) = self.plugins.get_mut(&run.plugin_id) {
                p.active_users.remove(&run.user_id);
            }
        }
        self.ai.retire(run.ai);
        logs::forget(run_id);
        Ok(())
    }

    /// Starts the scheduler with a pool of `threads` threads (0: one for each core). A wake-up
    /// that runs longer than `job_deadline_ms` stops its bot (0: no limit).
    pub fn setup(&mut self, threads: usize, job_deadline_ms: u64) {
        // One pool for every bot, so that no thread sits idle while another has work queued.
        self.schedulers
            .push(Scheduler::new(unsafe { self.api.new_scheduler_pool(job_deadline_ms, threads as u32) }));
    }

    pub fn plugins(&self) -> HashMap<PluginId, (PluginName, Vec<Machine>)> {
        let mut map = HashMap::new();
        for (id, plugin) in &self.plugins {
            map.insert(*id, (plugin.name.clone(), plugin.api.machines().clone()));
        }
        map
    }

    pub fn all_plugins(&mut self) -> JobSrvRep {
        let listings = match self.db.plugin_listings() {
            Ok(l) => l,
            Err(e) => return JobSrvRep::Error(JobSrvError::Err(e)),
        };
        let mut res = HashMap::new();
        for l in listings {
            let machines = match l.machines.as_deref().map(serde_json::from_str::<HashMap<String, Vec<Machine>>>) {
                None => None,
                Some(Ok(mut m)) => m.remove("machines"),
                Some(Err(e)) => {
                    return JobSrvRep::Error(JobSrvError::Err(failed!(
                        format!("plugin {} has invalid machines: {e}", l.id),
                        ErrorCode::Database
                    )))
                }
            };
            res.insert(
                l.id,
                PluginDBEntry {
                    name: l.name,
                    owner_id: l.owner_id,
                    owner_name: format!("{} {}", l.owner_name, l.owner_lastname.unwrap_or_default()),
                    owner_email: l.owner_email,
                    version: l.version,
                    price: l.price,
                    date: l.date,
                    published: l.published,
                    machines,
                },
            );
        }
        JobSrvRep::AllPlugins(res)
    }

    pub fn machines(&self) -> HashMap<MachineName, (Machine, PluginId)> {
        let mut map = HashMap::new();
        for (plugin_id, plugin) in &self.plugins {
            for m in plugin.api.machines() {
                map.insert(m.name.clone(), (m.clone(), *plugin_id));
            }
        }
        map
    }

    pub fn plugin_machines(&self, plugin_id: u32) -> Option<Vec<Machine>> {
        for (id, p) in &self.plugins {
            if *id == plugin_id {
                return Some(p.api.machines().clone());
            }
        }
        None
    }

    pub fn params(&self, machine_name: &str) -> Option<Vec<Param>> {
        for (_, p) in &self.plugins {
            for m in p.api.machines() {
                if m.name == machine_name {
                    return Some(m.params.clone());
                }
            }
        }
        None
    }

    pub fn job_count(&self) -> usize {
        let mut ret_val = 0;
        for sch in &self.schedulers {
            ret_val += unsafe { self.api.job_count(sch.handle()) };
        }
        ret_val
    }
}

impl Server for JobSrv {
    type Error = JobSrvError;
    type Reply = JobSrvRep;
    type Request = JobSrvReq;

    fn process(
        &mut self,
        req: JobSrvReq,
        addr: SocketAddr,
        _req_ch: &Option<Sender<Packet>>,
    ) -> Result<Self::Reply, Self::Error> {
        match &req {
            JobSrvReq::Log(msg) => {
                println!("{}: {}", addr, msg);
                Ok(JobSrvRep::Successful)
            }
            JobSrvReq::Listen(symbols) => {
                if let Err(e) = self
                    .datasrv_conn
                    .request::<DataSrvReq, DataSrvRep>(DataSrvReq::Listen(symbols.clone()))
                {
                    Err(JobSrvError::Err(failed!(e)))
                } else {
                    Ok(JobSrvRep::Successful)
                }
            }
            JobSrvReq::Update(sym, t) => {
                if !self.waiting.is_empty() && self.retried.elapsed() >= RETRY_EVERY {
                    self.retried = std::time::Instant::now();
                    for plugin in std::mem::take(&mut self.waiting) {
                        self.restore_bots(plugin);
                    }
                }
                self.push_ticker(sym, t);
                Ok(JobSrvRep::Successful)
            }
            JobSrvReq::Emit(_) => Ok(JobSrvRep::Todo(req)),
            JobSrvReq::CopyData(_, _) => Ok(JobSrvRep::Todo(req)),
            JobSrvReq::LoadPlugin(id, download) => match self.load_plugin(*id, *download) {
                Ok(p) => Ok(JobSrvRep::Plugin(p.name.clone(), p.api.machines().clone())),
                Err(e) => Err(JobSrvError::Err(e)),
            },
            JobSrvReq::Launch(uid, sm) => match self.launch(sm, *uid, &BotOptions::default()) {
                Ok(_) => Ok(JobSrvRep::Successful),
                Err(e) => Err(JobSrvError::Err(e)),
            },
            JobSrvReq::LaunchWith(uid, sm, options) => match self.launch(sm, *uid, options) {
                Ok(_) => Ok(JobSrvRep::Successful),
                Err(e) => Err(JobSrvError::Err(e)),
            },
            JobSrvReq::SetAiStopped(run_id, stopped) => match self.set_ai_stopped(*run_id, *stopped) {
                Ok(_) => Ok(JobSrvRep::Successful),
                Err(e) => Err(JobSrvError::Err(e)),
            },
            JobSrvReq::BotLog(run_id) => {
                if self.runs.contains_key(run_id) {
                    Ok(JobSrvRep::BotLog(logs::of(*run_id)))
                } else {
                    Err(JobSrvError::Err(failed!(format!("No bot {run_id} is running on this server"))))
                }
            }
            JobSrvReq::Change(run_id, machine, options) => match self.change(*run_id, machine, options) {
                Ok(_) => Ok(JobSrvRep::Successful),
                Err(e) => Err(JobSrvError::Err(e)),
            },
            JobSrvReq::Stop(run_id) => match self.stop(*run_id) {
                Ok(_) => Ok(JobSrvRep::Successful),
                Err(e) => Err(JobSrvError::Err(e)),
            },
            JobSrvReq::List(JobSrvListReq::Machines) => Ok(
                JobSrvRep::Machines(
                    self.machines()
                    .into_iter()
                    .map(|(n,(m,_))| (n,m)).collect()
                )
            ),
            JobSrvReq::List(JobSrvListReq::Plugins) => Ok(JobSrvRep::Plugins(self.plugins())),
            JobSrvReq::List(JobSrvListReq::AllPlugins) => Ok(self.all_plugins()),
            JobSrvReq::List(JobSrvListReq::PluginMachines(plugin_id)) => {
                if let Some(res) = self.plugin_machines(*plugin_id) {
                    Ok(JobSrvRep::MachinesList(res))
                } else {
                    Err(JobSrvError::Err(failed!(format!(
                        "No plugin found with id '{plugin_id}'"
                    ))))
                }
            }
            JobSrvReq::List(JobSrvListReq::MachineParams(m)) => {
                if let Some(res) = self.params(m) {
                    Ok(JobSrvRep::Params(res))
                } else {
                    Err(JobSrvError::Err(failed!(format!(
                        "No machine found with name '{m}'"
                    ))))
                }
            }
            JobSrvReq::RunningJobs => Ok(JobSrvRep::RunningJobs(self.job_count())),
            JobSrvReq::Shutdown => Err(JobSrvError::Shutdown),
        }
    }

    fn shutdown(&mut self) {
        println!("Shutting down...");
        let _ = self.datasrv_conn.disconnect();

        for sch in &self.schedulers {
            unsafe { self.api.stop(sch.handle()) }
        }

        for sch in &self.schedulers {
            unsafe { self.api.join(sch.handle()) }
        }
    }

    fn shutdown_signal() -> Self::Error {
        JobSrvError::Shutdown
    }

    fn shutdown_request() -> Self::Request {
        JobSrvReq::Shutdown
    }

    fn beat(&self) -> Result<(), Status> {
        if let Some(hb) = &self.hb {
            hb.beat()
        } else {
            Ok(())
        }
    }

    fn conn(&self) -> &Connection {
        &self.datasrv_conn
    }
}
