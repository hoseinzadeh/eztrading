use crate::{
    data::{Machine, Param},
    failed,
    status::Status,
};

use super::*;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fmt::Debug};

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub enum SrvManError {
    PluginNotFound,
    MachineNotFound,
    ConnectionLost,
    Shutdown,
    Err(Status),
}

impl ToString for SrvManError {
    fn to_string(&self) -> String {
        match self {
            SrvManError::PluginNotFound => "Plugin Not Found".into(),
            SrvManError::MachineNotFound => "Machine Not Found".into(),
            SrvManError::ConnectionLost => "Connection Lost".into(),
            SrvManError::Shutdown => "Shutdown".into(),
            SrvManError::Err(e) => e.to_string(),
        }
    }
}

impl From<String> for SrvManError {
    fn from(value: String) -> Self {
        SrvManError::Err(failed!(value))
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub enum SrvManInterface {
    Request(SrvManReq),
    Reply(SrvManRep),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SrvManReq {
    /// Print a text message
    Log(String),

    /// Return a list
    List(SrvManListReq),

    /// Request to upload a source into 'plugins' table
    Upload(Upload),

    /// Request to build and publish if requested in the second entity
    Build(
        PluginId,
        bool,        /* Publish */
        Option<f32>, /* Price */
    ),

    /// Request to load a plugin in a JobSrv
    LoadPlugin(PluginId, bool),

    /// Launch a plugin for a user with given parameters in a JobSrv
    Launch(UserId, Machine),

    /// Subscribe a user to a plugin with the renew option and expiration date
    Subscribe(UserId, PluginId, bool, NaiveDate),

    /// Unsubscribe a user from a plugin
    Unsubscribe(UserId, PluginId),

    /// Stop a running bot (by the id `list bots` shows)
    Stop(RunId),

    /// Shutdown the server
    Shutdown,

    /// Launch a plugin for a user in a JobSrv, with per-bot settings (bar size, AI kill switch)
    LaunchWith(UserId, Machine, BotOptions),

    /// Stop (`true`) or allow again (`false`) a running bot's AI calls (by the id `list bots` shows)
    SetAiStopped(RunId, bool),

    /// What a running bot printed lately (by the id `list bots` shows)
    BotLog(RunId),

    /// The id of the user with this email, adding one with this name if there is none
    EnsureUser(String, String),

    /// One line per recorded run of a bot (running or finished): its account value, profit and so on
    PerfList,

    /// The full record of a bot's run: the one that started at that time, else its latest
    /// (by the id `list bots` shows)
    PerfRun(RunId, Option<i64>),

    /// Change what a running bot is started with (see `JobSrvReq::Change`)
    Change(RunId, Machine, BotOptions),

    /// A trusted Studio's request about a user's market-data providers
    Providers(RecordsReq),
}

/// What a trusted Studio asks about a user's records. `op` is JSON and can hold key values, so
/// `Debug` shows neither it nor the token.
#[derive(Clone, Serialize, Deserialize)]
pub struct RecordsReq {
    /// Repeated in the reply.
    pub id: u64,
    /// The cluster's Studio token.
    pub token: String,
    /// Whose records: 0 for the admin, else a user's id.
    pub owner: UserId,
    pub op: String,
}

impl std::fmt::Debug for RecordsReq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RecordsReq {{ id: {}, owner: {} }}", self.id, self.owner)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SrvManRep {
    /// Error
    Error(SrvManError),

    /// Todo
    Todo(SrvManReq),

    /// Replay with a list of plugins
    Plugins(HashMap<PluginName, Vec<MachineName>>),

    /// Replay with a list of machines
    Machines(HashMap<MachineName, Machine>),

    /// Replay with a list of parameters
    Params(Vec<Param>),

    /// Replay with a list of clients
    Clients(Vec<String>),

    /// Replay with the registered users
    Users(Vec<crate::db::User>),

    /// Replay with the stored bots
    Bots(Vec<BotInfo>),

    /// Replay received from a CodeSrv
    CodeSrv(JobId, CodeSrvRep),

    /// Replay received from a JobSrv
    JobSrv(JobId, JobSrvRep),

    /// Successfully submitted a job
    Submitted(Vec<JobId>),

    /// Operation was successful
    Successful,

    /// A user's id
    UserId(UserId),

    /// The recorded runs
    PerfList(Vec<crate::perf::Summary>),

    /// One run in full
    Perf(Box<crate::perf::Perf>),

    /// The answer to the `Providers` request with this id: JSON, or what went wrong
    Providers(u64, Result<String, String>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SrvManListReq {
    /// Return the list of all users
    Users,

    /// Return the list of all connected clients (usually Job Servers)
    Clients,

    /// Return the bots that are running (stored in the database)
    Bots,

    /// Return the list of all loaded plug-ins
    Plugins,

    /// Return the list of all loaded machines
    Machines,

    /// Return the list of machines in a plugin
    PluginMachines(String),

    /// Return the list of a given machine's parameters
    MachineParams(MachineName),
}

impl From<Packet> for SrvManReq {
    fn from(value: Packet) -> Self {
        value.unpack()
    }
}
impl From<Packet> for SrvManRep {
    fn from(value: Packet) -> Self {
        value.unpack()
    }
}

impl From<SrvManError> for SrvManRep {
    fn from(e: SrvManError) -> Self {
        SrvManRep::Error(e)
    }
}

/// A launched machine (a "bot") as stored in the database.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BotInfo {
    pub id: RunId,
    pub user_id: UserId,
    pub plugin_id: PluginId,
    pub plugin_name: PluginName,
    pub machine: MachineName,
    /// The job server it runs on
    pub server: Option<u32>,
    /// The bot's bar size in seconds (`None`: the engine's default)
    #[serde(default)]
    pub bar_seconds: Option<f64>,
    /// The bot's AI kill switch is on
    #[serde(default)]
    pub ai_stopped: bool,
}
