use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::{fmt::Debug, collections::HashMap};
use super::*;
use crate::{data::{Machine, Ticker, Param}, status::Status, failed};

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub enum JobSrvError {
    PluginNotFound,
    MachineNotFound,
    Shutdown,
    Err(Status),
}

impl ToString for JobSrvError {
    fn to_string(&self) -> String {
        match self {
            JobSrvError::PluginNotFound => "PluginNotFound".into(),
            JobSrvError::MachineNotFound => "MachineNotFound".into(),
            JobSrvError::Shutdown => "Shutdown".into(),
            JobSrvError::Err(e) => e.to_string(),
        }
    }
}

impl From<String> for JobSrvError {
    fn from(value: String) -> Self {
        JobSrvError::Err(failed!(value))
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub enum JobSrvInterface {
    Request(JobSrvReq),
    Reply(JobSrvRep),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum JobSrvReq {
    /// Print a text message
    Log(String),

    /// Receive the latest value of symbol
    Update(Symbol, Ticker),

    /// Start receiving real-time prices of the given symbols
    Listen(Vec<Symbol>),

    /// Emit a list of signals with values
    Emit(Vec<(SignalId, Option<Vec<u8>>)>),

    /// Copy a file to JobSrv (plugin or cache)
    CopyData(FilePath, Vec<u8>),

    /// Load a plugin after sending the library file. If plugin was not in cached,
    /// download it from the the database and cache it for further use.
    /// The second parameter is to force download the file, anyways.
    LoadPlugin(PluginId, bool),

    /// Launch a machine for a user with given parameters
    Launch(UserId, Machine),

    /// Stop a machine for a user
    Stop(RunId),

    /// Return a list
    List(JobSrvListReq),

    /// Request the number of running jobs
    RunningJobs,

    /// Shutdown the server
    Shutdown,

    /// Launch a machine for a user with per-bot settings (bar size, AI kill switch)
    LaunchWith(UserId, Machine, BotOptions),

    /// Stop (`true`) or allow again (`false`) a running bot's AI calls; while stopped, every call
    /// uses its fallback. Kept with the bot, so it holds after a restart.
    SetAiStopped(RunId, bool),

    /// What a running bot printed lately
    BotLog(RunId),

    /// Change what a running bot is started with: it takes effect when its plugin is loaded
    /// again, and the bot keeps its state. Its account and starting money can't be changed.
    Change(RunId, Machine, BotOptions),
}

/// Per-bot settings a job server applies when it starts a bot, and again after a restart.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BotOptions {
    /// The bar size of this bot's price history, in seconds (`None`: the engine's default).
    #[serde(default)]
    pub bar_seconds: Option<f64>,
    /// This bot's AI kill switch: while on, every AI call uses its fallback.
    #[serde(default)]
    pub ai_stopped: bool,
    /// The money the bot's account starts with (`None`: [`BotOptions::DEFAULT_CAPITAL`]).
    #[serde(default)]
    pub capital: Option<f64>,
    /// The order server's account this bot trades on with real orders (`None`: a simulated
    /// account).
    #[serde(default)]
    pub broker: Option<String>,
    /// The trading calendar behind `session`: a [`ezt_data::Calendar`] as JSON (`None`: a strategy that
    /// reads `session` stops with an error).
    #[serde(default)]
    pub calendar: Option<String>,
}

impl BotOptions {
    /// Starting money when none is chosen (the same as a backtest in Studio).
    pub const DEFAULT_CAPITAL: f64 = 100_000.0;
    pub fn capital(&self) -> f64 {
        self.capital.unwrap_or(Self::DEFAULT_CAPITAL)
    }

    /// The kind of configuration record bot settings are kept as (named by the bot's id).
    pub const KIND: &'static str = "bot_options";
    /// The longest bar a bot may use (one week).
    pub const MAX_BAR_SECONDS: f64 = 7.0 * 86_400.0;

    /// The trading hours of the calendar.
    pub fn schedule(&self) -> Result<Option<ezt_data::calendar::Schedule>, String> {
        let Some(text) = &self.calendar else { return Ok(None) };
        let calendar: ezt_data::Calendar = serde_json::from_str(text).map_err(|e| format!("the trading calendar is not valid: {e}"))?;
        calendar.schedule().map(Some).map_err(|e| format!("the trading calendar: {e}"))
    }

    pub fn check(&self) -> Result<(), String> {
        self.schedule()?;
        if let Some(c) = self.capital {
            if !c.is_finite() || c <= 0.0 || c > 1e12 {
                return Err("the starting capital must be more than 0 and at most 1,000,000,000,000".into());
            }
        }
        match self.bar_seconds {
            Some(s) if !s.is_finite() || s < 1.0 || s > Self::MAX_BAR_SECONDS => {
                Err(format!("the bar size must be between 1 second and {} seconds", Self::MAX_BAR_SECONDS))
            }
            _ => Ok(()),
        }
    }

    /// The settings stored for a bot (the defaults if none are).
    pub fn load(db: &mut dyn crate::db::Store, id: RunId) -> Result<Self, Status> {
        match db.config_get(Self::KIND, &id.to_string())? {
            Some(rec) => serde_json::from_value(rec.body)
                .map_err(|e| failed!(format!("the settings of bot {id} are not valid: {e}"), crate::status::ErrorCode::Database)),
            None => Ok(Self::default()),
        }
    }

    /// Store a bot's settings (default settings are not kept).
    pub fn save(&self, db: &mut dyn crate::db::Store, id: RunId) -> Result<(), Status> {
        if *self == Self::default() {
            return Self::remove(db, id);
        }
        let body = serde_json::to_value(self).map_err(|e| failed!(e.to_string()))?;
        db.config_put(Self::KIND, &id.to_string(), &body, None).map(|_| ())
    }

    pub fn remove(db: &mut dyn crate::db::Store, id: RunId) -> Result<(), Status> {
        db.config_delete(Self::KIND, &id.to_string()).map(|_| ())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum JobSrvRep {
    /// Error
    Error(JobSrvError),

    /// Todo
    Todo(JobSrvReq),

    /// Replay with a list of plugins
    Plugins(HashMap<PluginId, (PluginName, Vec<Machine>)>),

    /// Replay with a single plugin info
    Plugin(PluginName, Vec<Machine>),

    /// Replay with the list of all available plugins from the database
    AllPlugins(HashMap<PluginId, PluginDBEntry>),

    /// Replay with a list of machines
    Machines(HashMap<MachineName, Machine>),

    /// Replay with a list of machines
    MachinesList(Vec<Machine>),

    /// Replay with a list of parameters
    Params(Vec<Param>),

    /// Return the number of running jobs
    RunningJobs(usize),

    /// Operation was successful
    Successful,

    /// A bot's recent log lines, oldest first
    BotLog(Vec<String>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum JobSrvListReq {
    /// Return the list of all available plug-ins from database
    AllPlugins,

    /// Return the list of all loaded plug-ins
    Plugins,

    /// Return the list of all loaded machines
    Machines,

    /// Return the list of machines in a plugin
    PluginMachines(PluginId),

    /// Return the list of a given machine's parameters
    MachineParams(MachineName),
}

impl From<Packet> for JobSrvReq {
    fn from(value: Packet) -> Self {
        value.unpack()
    }
}
impl From<Packet> for JobSrvRep {
    fn from(value: Packet) -> Self {
        value.unpack()
    }
}

impl From<JobSrvError> for JobSrvRep {
    fn from(e: JobSrvError) -> Self {
        JobSrvRep::Error(e)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginDBEntry {
    pub name: PluginName,
    pub owner_id: UserId,
    pub owner_name: String,
    pub owner_email: String,
    pub version: String,
    pub price: Option<f32>,
    pub date: Option<NaiveDate>,
    pub published: bool,
    pub machines: Option<Vec<Machine>>,
}
#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;

    #[test]
    fn bot_options_are_kept_with_the_bot() {
        let mut db = crate::db::open(&crate::db::DbConfig::from_url("sqlite::memory:").unwrap()).unwrap();
        assert_eq!(BotOptions::load(&mut *db, 4).unwrap(), BotOptions::default());
        let o = BotOptions { bar_seconds: Some(60.0), ai_stopped: true, capital: Some(5000.0), broker: Some("paper".into()), calendar: Some(r#"{"time_zone":"UTC","hours":["24 hours"]}"#.into()) };
        o.save(&mut *db, 4).unwrap();
        assert_eq!(BotOptions::load(&mut *db, 4).unwrap(), o);
        assert_eq!(BotOptions::load(&mut *db, 5).unwrap(), BotOptions::default());
        BotOptions::default().save(&mut *db, 4).unwrap();
        assert!(db.config_get(BotOptions::KIND, "4").unwrap().is_none(), "default settings are not stored");
        assert!(BotOptions { bar_seconds: Some(0.5), ..o.clone() }.check().is_err());
        assert!(BotOptions { calendar: Some(r#"{"time_zone":"UTC","hours":["9 to 5"]}"#.into()), ..o.clone() }.check().unwrap_err().contains("trading hours"));
        assert!(BotOptions { bar_seconds: Some(f64::NAN), ..o.clone() }.check().is_err());
        assert!(o.check().is_ok());
    }
}
