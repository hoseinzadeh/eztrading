//! A workspace of its own for an account that is not the owner: strategies, settings,
//! secrets, market data, AI connections and deployments, all inside one folder.

use crate::config;
use crate::server::{self, AppState};
use crate::settings::{EnvFn, Settings};
use ezt_agent::compiler::Checker;
use std::path::Path;
use std::sync::Arc;

/// What every workspace of this Studio shares.
#[derive(Clone)]
pub struct Shared {
    pub checker: Arc<Checker>,
    pub stdlib: String,
    pub allowed_hosts: Vec<String>,
    /// Whether the Settings page may write, and the token that allows it otherwise.
    pub settings_writable: bool,
    pub settings_token: Option<String>,
    pub no_ai: bool,
    /// The server cluster, as the owner set it up; what each account sees of it is limited.
    pub cluster: Arc<crate::cluster::Cluster>,
    /// The platform database, if Studio has one: each account's AI connections and keys are kept
    /// there, apart from everyone else's.
    pub db: Option<com::db::DbConfig>,
}

/// Opens (creating if needed) the workspace in `dir`. It sees none of the server's
/// environment variables, so it cannot use the owner's API keys, and it cannot
/// trade real money. Blocks while it restores deployments.
pub fn open(account: &str, dir: &Path, shared: &Shared) -> Result<AppState, String> {
    server::prepare_workspace(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let env: EnvFn = Arc::new(|_: &str| None);
    let settings = Settings::open(dir, env.clone())?;
    config::register(&settings);
    // The Database section is the owner's: it describes the server's own files, commands and network.
    if shared.no_ai {
        settings.set_override(config::ASSISTANT, "enabled", serde_json::json!(false), "command line");
    }
    settings.set_write_policy(shared.settings_writable, shared.settings_token.clone());

    let mappings = Arc::new(crate::config_store::FileConfig::in_workspace(dir));
    let brokers = Arc::new(crate::brokers::Brokers::new(mappings, settings.clone(), false, env.clone()));
    let inference = Arc::new(match &shared.db {
        Some(cfg) => {
            let owner = crate::inference_db::owner_id(cfg, account)?;
            crate::inference_db::open_registry_for(dir, Some(cfg), owner, env.clone())?.0
        }
        None => ezt_inference::Registry::in_workspace(dir, env.clone()),
    });
    let database: ezt_data::Config = crate::data_store::workspace_config(dir)?;
    let keys = ezt_data::Keys::new(env).with_store(ezt_data::SecretStore::new(database.clone()));
    let data = Arc::new(ezt_data::Registry::new(database, keys));

    let live = crate::live::Manager::open_full(dir, brokers, inference, config::live_limits(&settings), data)?;
    // Another account can't make the server call its own network.
    live.notifier().restrict();
    // The account's own cluster settings are not used: they are wired to a cluster that goes nowhere.
    config::wire(&settings, live.clone(), crate::cluster::Cluster::new(None));
    let state = AppState {
        dir: dir.to_owned(),
        checker: shared.checker.clone(),
        stdlib: shared.stdlib.clone(),
        allowed_hosts: shared.allowed_hosts.clone(),
        live,
        cluster: shared.cluster.clone(),
        settings,
        ai_db: None,
        calendars: Default::default(),
    };
    state.runs().tidy(None);
    Ok(state)
}
