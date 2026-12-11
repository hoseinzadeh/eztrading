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
}

/// Opens (creating if needed) the workspace in `dir`. It sees none of the server's
/// environment variables, so it cannot use the owner's API keys, and it cannot
/// trade real money. Blocks while it restores deployments.
pub fn open(dir: &Path, shared: &Shared) -> Result<AppState, String> {
    server::prepare_workspace(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let env: EnvFn = Arc::new(|_: &str| None);
    let settings = Settings::open(dir, env.clone())?;
    config::register(&settings);
    crate::db_settings::register(&settings)?;
    if shared.no_ai {
        settings.set_override(config::ASSISTANT, "enabled", serde_json::json!(false), "command line");
    }
    settings.set_write_policy(shared.settings_writable, shared.settings_token.clone());

    let mappings = Arc::new(crate::config_store::FileConfig::in_workspace(dir));
    let brokers = Arc::new(crate::brokers::Brokers::new(mappings, settings.clone(), false, env.clone()));
    let inference = Arc::new(ezt_inference::Registry::in_workspace(dir, env.clone()));
    let database: ezt_data::Config = com::db::DataConfig::open(&crate::data_store::workspace_db(dir)?).map_err(|e| format!("cannot open the market-data database: {e}"))?;
    let keys = ezt_data::Keys::new(env).with_store(ezt_data::SecretStore::new(database.clone()));
    let data = Arc::new(ezt_data::Registry::new(database, keys));

    let live = crate::live::Manager::open_full(dir, brokers, inference, config::live_limits(&settings), data)?;
    let cluster = crate::cluster::Cluster::with_options(config::cluster_options(&settings));
    config::wire(&settings, live.clone(), cluster.clone());
    Ok(AppState {
        dir: dir.to_owned(),
        checker: shared.checker.clone(),
        stdlib: shared.stdlib.clone(),
        allowed_hosts: shared.allowed_hosts.clone(),
        live,
        cluster,
        settings,
    })
}
