//! Brokerage connections: the registry of connections (one brokerage account each), the API
//! mappings they use, the global kill switch and the live-trading gate.
//!
//! Nothing is built in. Mappings and connections are JSON documents in the configuration
//! store ([`ConfigStore`]), put there by importing JSON files or from the dashboard (see
//! `docs/brokers.md`; examples are in `examples/brokers/`, and nothing loads them by itself).
//! A mapping describes an API and can only send requests to its own declared hosts; a
//! connection picks a mapping, paper or live, and names where each credential comes from (an
//! environment variable, a file on the server, or a saved secret once a secret store is
//! plugged in with [`Brokers::with_secret_store`]). Credential values are never stored with
//! the documents, never in a listing, and redacted from every error.

use crate::config_store::{ConfigStore, FileConfig};
use ezt_broker::*;
use std::result::Result;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Reads a saved secret by its id (see [`CredentialRef::Store`]).
pub type SecretFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The kind of the store's mapping documents (named by their `api`).
pub const MAPPING: &str = "broker_mapping";
/// The kind of the store's connection documents (named by their `name`).
pub const CONNECTION: &str = "broker_connection";

/// The default largest mapping or connection document accepted (see [`Brokers::with_max_document_bytes`]).
pub const DEFAULT_MAX_DOCUMENT_BYTES: u64 = 64 * 1024;

pub struct Brokers {
    store: Arc<dyn ConfigStore>,
    env: EnvFn,
    secrets: Option<SecretFn>,
    kill: KillSwitch,
    allow_live: bool,
    max_document_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BrokerInfo {
    pub name: String,
    pub description: String,
    pub environment: Option<Environment>,
    /// True for a live connection: real money.
    pub real_money: bool,
    /// The mapping (API) the connection uses.
    pub mapping: String,
    pub host: String,
    /// Every host the connection may send requests (and so credentials) to.
    pub hosts: Vec<String>,
    pub limits: Option<Limits>,
    /// Environment variables the connection needs that are not set.
    pub missing_env: Vec<String>,
    /// Every credential without a value, as "label (where it should come from)".
    pub missing: Vec<String>,
    /// Why the description cannot be used, if so.
    pub error: Option<String>,
    pub ready: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TestStep {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    pub ms: u64,
}

/// What an import did: the mappings and connections saved, and each document refused.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ImportReport {
    pub mappings: Vec<String>,
    pub connections: Vec<String>,
    pub errors: Vec<String>,
}

/// Words the dashboard's addresses use, so no connection can be named after them.
const RESERVED: &[&str] = &["connections", "import", "kill", "mappings", "schema"];

pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl Brokers {
    pub fn new(store: Arc<dyn ConfigStore>, allow_live: bool, env: EnvFn) -> Self {
        Self { store, env, secrets: None, kill: KillSwitch::default(), allow_live, max_document_bytes: DEFAULT_MAX_DOCUMENT_BYTES }
    }

    /// The workspace's configuration store, with credentials read from the process environment.
    pub fn from_process_env(workspace: &Path, allow_live: bool) -> Self {
        Self::new(Arc::new(FileConfig::in_workspace(workspace)), allow_live, Arc::new(|n| std::env::var(n).ok()))
    }

    /// The largest mapping or connection document accepted (a setting, not a constant).
    pub fn with_max_document_bytes(mut self, n: u64) -> Self {
        self.max_document_bytes = n.max(1024);
        self
    }

    /// Where the mappings and connections are kept, in words.
    pub fn storage(&self) -> String {
        self.store.describe()
    }

    pub fn max_document_bytes(&self) -> u64 {
        self.max_document_bytes
    }

    /// Lets connections read credentials saved by the server (`{"store": "id"}`).
    pub fn with_secret_store(mut self, secrets: SecretFn) -> Self {
        self.secrets = Some(secrets);
        self
    }

    /// Reads a credential from the source the connection names. Values never leave the server.
    fn resolve(&self, r: &CredentialRef) -> Option<String> {
        match r {
            CredentialRef::Env(n) => (self.env)(n),
            CredentialRef::File(p) => ezt_broker::read_secret_file(p),
            CredentialRef::Store(k) => self.secrets.as_ref().and_then(|s| s(k)),
            CredentialRef::Value(v) => Some(v.clone()),
        }
    }

    fn names(&self, kind: &str) -> Vec<String> {
        self.store.list(kind).unwrap_or_default().into_iter().filter(|n| valid_name(n)).collect()
    }

    /// A mapping by name, from the store.
    pub fn mapping_json(&self, api: &str) -> Result<Value, String> {
        if !valid_name(api) {
            return Err(format!("`{api}` is not a valid mapping name"));
        }
        self.store.get(MAPPING, api)?.ok_or_else(|| format!("there is no mapping named `{api}`: import one or add it in the settings"))
    }

    /// The names of the stored mappings.
    pub fn mappings(&self) -> Vec<String> {
        self.names(MAPPING)
    }

    /// The brokerage section of the settings page (see [`ezt_broker::mapping::settings_schema`]):
    /// every stored mapping as a backend, and any that cannot be used under `errors`.
    pub fn settings_schema(&self) -> Value {
        let (mut ok, mut errors) = (vec![], vec![]);
        for n in self.mappings() {
            match self.mapping_json(&n).and_then(|v| Mapping::parse(&v)) {
                Ok(m) => ok.push(m),
                Err(e) => errors.push(json!({"name": n, "error": e})),
            }
        }
        let mut v = ezt_broker::mapping::settings_schema(&ok);
        v["errors"] = errors.into();
        v
    }

    /// A connection as a settings page shows it: where each credential comes from, never its value.
    pub fn settings(&self, name: &str) -> Result<Value, String> {
        let spec = self.spec(name)?;
        let mut v = spec.settings_view();
        v["missing"] = self.missing(&spec).into();
        Ok(v)
    }

    fn missing(&self, spec: &ConnectionSpec) -> Vec<String> {
        spec.missing(&|r| self.resolve(r))
            .into_iter()
            .map(|(slot, r)| format!("{} ({})", spec.mapping.credentials.get(&slot).map_or(slot.as_str(), |c| c.label.as_str()), r.describe()))
            .collect()
    }

    pub fn kill_switch(&self) -> KillSwitch {
        self.kill.clone()
    }

    pub fn allow_live(&self) -> bool {
        self.allow_live
    }

    fn read(&self, name: &str) -> Result<Value, String> {
        if !valid_name(name) {
            return Err(format!("`{name}` is not a valid connection name"));
        }
        self.store.get(CONNECTION, name)?.ok_or_else(|| format!("there is no connection named `{name}`"))
    }

    pub fn spec(&self, name: &str) -> Result<ConnectionSpec, String> {
        let spec = ConnectionSpec::load(&self.read(name)?, &|api| self.mapping_json(api)).map_err(|e| format!("{name}: {e}"))?;
        if spec.name() != name {
            return Err(format!("{name}: `name` is `{}` but must match the name it is saved under", spec.name()));
        }
        Ok(spec)
    }

    fn check_size(&self, doc: &Value) -> Result<(), String> {
        let n = doc.to_string().len() as u64;
        if n > self.max_document_bytes {
            return Err(format!("the document is {n} bytes, more than the {} allowed (see the brokers document size setting)", self.max_document_bytes));
        }
        Ok(())
    }

    /// Adds or replaces a mapping, after checking that it is a valid one. Returns its name.
    pub fn save_mapping(&self, doc: &Value) -> Result<String, String> {
        self.check_size(doc)?;
        let m = Mapping::parse(doc)?;
        if !valid_name(&m.api) {
            return Err(format!("`{}` is not a valid mapping name (letters, digits, - and _, at most 40)", m.api));
        }
        self.store.put(MAPPING, &m.api, doc)?;
        Ok(m.api)
    }

    /// Adds or replaces a connection, after checking it against its mapping. Returns its name.
    /// A connection holds no credential values, only where they come from (a non-secret
    /// value such as an account number may be written in it).
    pub fn save_connection(&self, doc: &Value) -> Result<String, String> {
        self.check_size(doc)?;
        let spec = ConnectionSpec::load(doc, &|api| self.mapping_json(api))?;
        let name = spec.name().to_owned();
        if !valid_name(&name) {
            return Err(format!("`{name}` is not a valid connection name (letters, digits, - and _, at most 40)"));
        }
        if RESERVED.contains(&name.as_str()) {
            return Err(format!("`{name}` is a reserved word; pick another connection name"));
        }
        self.store.put(CONNECTION, &name, doc)?;
        Ok(name)
    }

    /// The connections that use the mapping `api`.
    fn users_of(&self, api: &str) -> Vec<String> {
        self.names(CONNECTION).into_iter().filter(|n| self.read(n).ok().is_some_and(|v| v["mapping"] == api)).collect()
    }

    /// Removes a mapping no connection uses.
    pub fn delete_mapping(&self, api: &str) -> Result<bool, String> {
        if !valid_name(api) {
            return Err(format!("`{api}` is not a valid mapping name"));
        }
        let users = self.users_of(api);
        if !users.is_empty() {
            return Err(format!("`{api}` is used by {}: remove or change those connections first", users.join(", ")));
        }
        self.store.delete(MAPPING, api)
    }

    pub fn delete_connection(&self, name: &str) -> Result<bool, String> {
        if !valid_name(name) {
            return Err(format!("`{name}` is not a valid connection name"));
        }
        self.store.delete(CONNECTION, name)
    }

    /// Saves imported documents: mappings (they have an `api`) first, then connections (they
    /// have a `mapping`), so one import can bring an API and its accounts together. Each
    /// document stands alone: one refused does not stop the others.
    pub fn import(&self, docs: &[Value]) -> ImportReport {
        let mut r = ImportReport::default();
        let label = |d: &Value, key: &str| d.get(key).and_then(Value::as_str).unwrap_or("(unnamed)").to_owned();
        for d in docs.iter().filter(|d| d.get("api").is_some()) {
            match self.save_mapping(d) {
                Ok(n) => r.mappings.push(n),
                Err(e) => r.errors.push(format!("mapping {}: {e}", label(d, "api"))),
            }
        }
        for d in docs.iter().filter(|d| d.get("api").is_none()) {
            if d.get("mapping").is_none() {
                r.errors.push(format!("{}: neither a mapping (no `api`) nor a connection (no `mapping`)", label(d, "name")));
                continue;
            }
            match self.save_connection(d) {
                Ok(n) => r.connections.push(n),
                Err(e) => r.errors.push(format!("connection {}: {e}", label(d, "name"))),
            }
        }
        r
    }

    pub fn list(&self) -> Vec<BrokerInfo> {
        let mut out = vec![];
        for name in self.names(CONNECTION) {
            out.push(match self.spec(&name) {
                Ok(spec) => {
                    let missing_env: Vec<String> = spec.env_names().into_iter().filter(|n| (self.env)(n).filter(|v| !v.is_empty()).is_none()).collect();
                    let missing = self.missing(&spec);
                    let live_blocked = spec.environment() == Environment::Live && !self.allow_live;
                    BrokerInfo {
                        host: host_of(&spec.base_url()),
                        hosts: spec.hosts(),
                        mapping: spec.mapping.api.clone(),
                        description: spec.description().to_owned(),
                        environment: Some(spec.environment()),
                        real_money: spec.environment() == Environment::Live,
                        limits: Some(spec.limits().clone()),
                        ready: missing.is_empty() && !live_blocked,
                        error: live_blocked.then(|| "live trading is disabled; start the server with --allow-live".to_owned()),
                        missing_env,
                        missing,
                        name,
                    }
                }
                Err(e) => BrokerInfo {
                    name,
                    description: String::new(),
                    environment: None,
                    real_money: false,
                    mapping: String::new(),
                    host: String::new(),
                    hosts: vec![],
                    limits: None,
                    missing_env: vec![],
                    missing: vec![],
                    error: Some(e),
                    ready: false,
                },
            });
        }
        out
    }

    /// A plain connection (no safety wrapper): only for reads such as the quote feed and the test.
    pub fn connect(&self, name: &str) -> Result<Box<dyn Broker>, String> {
        self.spec(name)?.connect(&|r| self.resolve(r)).map_err(|e| e.message)
    }

    /// The limits that apply: the connection's own, tightened by the deployment's.
    pub fn effective_limits(spec: &ConnectionSpec, asked: &Limits) -> Limits {
        let own = spec.limits();
        fn min(a: Option<f64>, b: Option<f64>) -> Option<f64> {
            match (a, b) {
                (Some(x), Some(y)) => Some(x.min(y)),
                (x, y) => x.or(y),
            }
        }
        let symbols = match (&own.symbols, &asked.symbols) {
            (Some(a), Some(b)) => Some(a.iter().filter(|s| b.contains(s)).cloned().collect()),
            (a, b) => a.clone().or_else(|| b.clone()),
        };
        Limits {
            max_order_value: min(own.max_order_value, asked.max_order_value),
            max_position_value: min(own.max_position_value, asked.max_position_value),
            max_orders: match (own.max_orders, asked.max_orders) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
            symbols,
        }
    }

    /// Checks everything that has to be true before a deployment may trade through `name`.
    pub fn check_for_trading(&self, name: &str, asked: &Limits, confirm: Option<&str>) -> Result<(ConnectionSpec, Limits), String> {
        let spec = self.spec(name)?;
        if spec.environment() == Environment::Live {
            if !self.allow_live {
                return Err("live trading is disabled: start the server with --allow-live to trade real money".into());
            }
            if confirm != Some(name) {
                return Err(format!("`{name}` trades real money: type its name (`{name}`) to confirm"));
            }
        }
        let limits = Self::effective_limits(&spec, asked);
        if spec.environment() == Environment::Live {
            limits.complete_for_live()?;
        }
        Ok((spec, limits))
    }

    /// The broker a deployment trades through: guarded, recorded and able to replay its own history.
    /// After the replayed calls it reaches the real broker only once `gate` is open.
    pub fn trading(&self, name: &str, limits: Limits, sink: Sink, replay: Vec<Call>, gate: ReplayGate) -> Result<Box<dyn Broker>, String> {
        let spec = self.spec(name)?;
        if spec.environment() == Environment::Live && !self.allow_live {
            return Err("live trading is disabled: start the server with --allow-live".into());
        }
        let conn = spec.connect(&|r| self.resolve(r)).map_err(|e| e.message)?;
        let guarded = Guarded::new(conn, limits, self.kill.clone())?;
        Ok(Box::new(Replay::gated(Recording::new(guarded, sink), replay, gate)))
    }

    /// Read-only checks of a connection. Never places an order.
    pub fn test(&self, name: &str, symbol: Option<&str>) -> Vec<TestStep> {
        let mut steps = vec![];
        let mut step = |name: &str, f: &mut dyn FnMut() -> Result<String, String>| {
            let t = Instant::now();
            let r = f();
            let ms = t.elapsed().as_millis() as u64;
            let (ok, detail) = match r {
                Ok(d) => (true, d),
                Err(e) => (false, e),
            };
            steps.push(TestStep { name: name.to_owned(), ok, detail, ms });
            ok
        };
        let mut conn = None;
        if !step("connection and credentials", &mut || {
            let s = self.spec(name)?;
            let b = self.connect(name)?;
            let env = serde_json::to_value(s.environment()).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
            let d = format!("{} ({}, {env}) at {}", s.name(), s.mapping.api, s.hosts().join(", "));
            conn = Some(b);
            Ok(d)
        }) {
            return steps;
        }
        let Some(mut b) = conn else { return steps };
        step("account", &mut || b.account().map(|a| format!("cash {:.2}, equity {:.2}, buying power {:.2} {}", a.cash, a.equity, a.buying_power, a.currency)).map_err(|e| e.message));
        step("positions", &mut || b.positions().map(|p| format!("{} open position(s)", p.len())).map_err(|e| e.message));
        step("open orders", &mut || b.open_orders().map(|o| format!("{} working order(s)", o.len())).map_err(|e| e.message));
        if let Some(sym) = symbol.filter(|s| !s.is_empty()) {
            step(&format!("quote {sym}"), &mut || b.quote(sym).map(|q| format!("bid {} ask {} last {}", q.bid, q.ask, q.last)).map_err(|e| e.message));
        }
        steps
    }
}

fn host_of(url: &str) -> String {
    url.split("://").nth(1).unwrap_or(url).split('/').next().unwrap_or("").to_owned()
}

/// Stands in for a connection that could not be re-established after a restart, so the
/// deployment can still be rebuilt from its log and shown (paused) with the reason.
pub struct Disconnected {
    pub name: String,
    pub environment: Environment,
    pub why: String,
}

impl Disconnected {
    fn fail<T>(&self) -> ezt_broker::Result<T> {
        Err(BrokerError::unavailable(format!("not connected: {}", self.why)))
    }
}

impl Broker for Disconnected {
    fn name(&self) -> &str {
        &self.name
    }
    fn environment(&self) -> Environment {
        self.environment
    }
    fn account(&mut self) -> ezt_broker::Result<Account> {
        self.fail()
    }
    fn positions(&mut self) -> ezt_broker::Result<Vec<Position>> {
        self.fail()
    }
    fn quote(&mut self, _: &str) -> ezt_broker::Result<Quote> {
        self.fail()
    }
    fn place_order(&mut self, _: &OrderRequest) -> ezt_broker::Result<Order> {
        self.fail()
    }
    fn cancel_order(&mut self, _: &str) -> ezt_broker::Result<Order> {
        self.fail()
    }
    fn order(&mut self, _: &str) -> ezt_broker::Result<Order> {
        self.fail()
    }
    fn open_orders(&mut self) -> ezt_broker::Result<Vec<Order>> {
        self.fail()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config_store::MemoryConfig;
    use ezt_broker::fake::{FakeServer, Flavor};

    /// A document from `examples/brokers/` (`mappings/alpaca.json`, `connections/alpaca-paper.json`, ...).
    pub(crate) fn example(path: &str) -> Value {
        let text = std::fs::read_to_string(format!("{}/../../examples/brokers/{path}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// The workspace's own store, as a second server would open it.
    pub(crate) fn store_of(dir: &Path) -> Arc<dyn ConfigStore> {
        Arc::new(FileConfig::in_workspace(dir))
    }

    /// A workspace whose store holds the example mappings and one example connection
    /// pointed at `base` (a local stand-in server).
    pub(crate) fn workspace_with(spec_file: &str, base: &str) -> (tempfile::TempDir, Brokers) {
        let dir = tempfile::tempdir().unwrap();
        let tradier = spec_file.starts_with("tradier");
        let env: EnvFn = Arc::new(move |n| match n {
            "ALPACA_KEY_ID" => Some("key-123".into()),
            "ALPACA_SECRET_KEY" => Some("secret-456".into()),
            "TRADIER_TOKEN" if tradier => Some("tok-abcdef".into()),
            "TRADIER_ACCOUNT" if tradier => Some("ACC1".into()),
            _ => None,
        });
        let b = Brokers::new(store_of(dir.path()), false, env);
        let mut c = example(&format!("connections/{spec_file}"));
        c["base_url"] = base.into();
        let r = b.import(&[example("mappings/alpaca.json"), example("mappings/tradier.json"), c]);
        assert!(r.errors.is_empty(), "{r:?}");
        (dir, b)
    }

    #[test]
    fn nothing_is_built_in() {
        let b = Brokers::new(Arc::new(MemoryConfig::new()), false, Arc::new(|_| None));
        assert!(b.list().is_empty());
        assert!(b.settings_schema()["backends"].as_array().unwrap().is_empty());
        assert!(b.mapping_json("tradier").unwrap_err().contains("import"));
        assert!(b.spec("tradier-sandbox").is_err());
        // a connection needs its mapping first
        let r = b.import(&[example("connections/tradier-sandbox.json")]);
        assert!(r.connections.is_empty() && r.errors[0].contains("no mapping named `tradier`"), "{r:?}");
        // one import can bring the API and the account together, in any order
        let r = b.import(&[example("connections/tradier-sandbox.json"), example("mappings/tradier.json")]);
        assert_eq!((r.mappings, r.connections), (vec!["tradier".to_owned()], vec!["tradier-sandbox".to_owned()]));
    }

    #[test]
    fn imports_and_edits_are_checked_and_saved_for_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let b = Brokers::new(store_of(dir.path()), false, Arc::new(|_| None));
        let mut bad_mapping = example("mappings/alpaca.json");
        bad_mapping["api"] = "../x".into();
        let mut secret_value = example("connections/alpaca-paper.json");
        secret_value["name"] = "pasted".into();
        secret_value["credentials"]["secret_key"] = json!({"value": "pasted-secret"});
        let r = b.import(&[example("mappings/alpaca.json"), bad_mapping, json!({"name": "x"}), secret_value, example("connections/alpaca-paper.json")]);
        assert_eq!((r.mappings.clone(), r.connections.clone()), (vec!["alpaca".to_owned()], vec!["alpaca-paper".to_owned()]), "{r:?}");
        assert_eq!(r.errors.len(), 3, "{r:?}");
        assert!(!serde_json::to_string(&r).unwrap().contains("pasted-secret"));
        // a second server on the same workspace sees them
        let again = Brokers::new(store_of(dir.path()), false, Arc::new(|_| None));
        assert_eq!(again.list().len(), 1);
        assert_eq!(again.mappings(), ["alpaca"]);
        // a mapping in use stays until its connections go
        assert!(again.delete_mapping("alpaca").unwrap_err().contains("alpaca-paper"));
        assert!(again.delete_connection("alpaca-paper").unwrap());
        assert!(again.delete_mapping("alpaca").unwrap());
        assert!(again.list().is_empty() && again.mappings().is_empty());
        // documents larger than the setting are refused
        let small = Brokers::new(store_of(dir.path()), false, Arc::new(|_| None)).with_max_document_bytes(1024);
        assert!(small.save_mapping(&example("mappings/tradier.json")).unwrap_err().contains("bytes"));
    }

    #[test]
    fn the_registry_lists_connections_with_their_readiness() {
        let fake = FakeServer::start(Flavor::Alpaca, "key-123", "", 1000.0);
        let (dir, b) = workspace_with("alpaca-paper.json", &fake.url());
        let list = b.list();
        assert_eq!(list.len(), 1);
        assert!(list[0].ready && list[0].missing_env.is_empty(), "{:?}", list[0]);
        assert_eq!(list[0].environment, Some(Environment::Paper));
        b.save_connection(&example("connections/tradier-sandbox.json")).unwrap();
        // a stored document that no longer reads (edited elsewhere) is listed with why
        store_of(dir.path()).put(CONNECTION, "broken", &json!({"name": "broken", "mapping": "gone"})).unwrap();
        let list = b.list();
        let t = list.iter().find(|i| i.name == "tradier-sandbox").unwrap();
        assert!(!t.ready);
        assert_eq!(t.missing_env, ["TRADIER_ACCOUNT", "TRADIER_TOKEN"]);
        assert!(list.iter().find(|i| i.name == "broken").unwrap().error.as_ref().unwrap().contains("no mapping named `gone`"));
    }

    #[test]
    fn the_tradier_connection_is_listed_and_tested_read_only() {
        let fake = FakeServer::start(Flavor::Tradier, "tok-abcdef", "ACC1", 7000.0);
        fake.price("ACME", 20.0);
        let (_d, b) = workspace_with("tradier-sandbox.json", &fake.url());
        let info = b.list().into_iter().find(|i| i.name == "tradier-sandbox").unwrap();
        assert!(info.ready, "{info:?}");
        assert_eq!(b.spec("tradier-sandbox").unwrap().mapping.api, "tradier");
        let steps = b.test("tradier-sandbox", Some("ACME"));
        assert!(steps.iter().all(|s| s.ok), "{steps:?}");
        assert!(steps.iter().any(|s| s.detail.contains("cash 7000")));
        assert!(fake.requests().iter().all(|r| r.starts_with("GET")), "{:?}", fake.requests());
    }

    #[test]
    fn names_are_checked() {
        let (_d, b) = workspace_with("alpaca-paper.json", "http://127.0.0.1:1");
        assert!(b.spec("../secret").is_err());
        assert!(b.spec("a/b").is_err());
        assert!(b.spec("nope").is_err());
        assert!(b.delete_connection("../x").is_err());
        let mut c = example("connections/alpaca-paper.json");
        c["name"] = "a b".into();
        assert!(b.save_connection(&c).is_err());
    }

    #[test]
    fn the_connection_test_reads_but_never_trades() {
        let fake = FakeServer::start(Flavor::Alpaca, "key-123", "", 5000.0);
        fake.price("ACME", 12.5);
        let (_d, b) = workspace_with("alpaca-paper.json", &fake.url());
        let steps = b.test("alpaca-paper", Some("ACME"));
        assert!(steps.iter().all(|s| s.ok), "{steps:?}");
        assert!(steps.iter().any(|s| s.detail.contains("cash 5000")));
        assert!(fake.requests().iter().all(|r| r.starts_with("GET")), "{:?}", fake.requests());
        let bad = FakeServer::start(Flavor::Alpaca, "different", "", 1.0);
        let (_d2, b2) = workspace_with("alpaca-paper.json", &bad.url());
        let steps = b2.test("alpaca-paper", None);
        assert!(!steps.iter().find(|s| s.name == "account").unwrap().ok);
    }

    /// Saves a live connection `real` on a mapping whose live host goes nowhere.
    pub(crate) fn add_live_connection(b: &Brokers) {
        let mut nowhere = example("mappings/alpaca.json");
        nowhere["api"] = "nowhere".into();
        nowhere["environments"]["live"] = json!({"base_url": "https://broker.invalid", "urls": {"data": "https://broker.invalid"}});
        b.save_mapping(&nowhere).unwrap();
        let mut v = example("connections/alpaca-paper.json");
        v["name"] = "real".into();
        v["environment"] = "live".into();
        v["mapping"] = "nowhere".into();
        v["limits"] = json!({});
        b.save_connection(&v).unwrap();
    }

    #[test]
    fn limits_combine_to_the_stricter_value_and_live_needs_confirmation_and_limits() {
        let fake = FakeServer::start(Flavor::Alpaca, "key-123", "", 1000.0);
        let (dir, b) = workspace_with("alpaca-paper.json", &fake.url());
        let asked = Limits { max_order_value: Some(100.0), max_position_value: Some(10_000.0), ..Default::default() };
        let (_, l) = b.check_for_trading("alpaca-paper", &asked, None).unwrap();
        assert_eq!((l.max_order_value, l.max_position_value, l.max_orders), (Some(100.0), Some(5000.0), Some(200)));

        add_live_connection(&b);
        let e = b.check_for_trading("real", &Limits::default(), Some("real")).unwrap_err();
        assert!(e.contains("--allow-live"), "{e}");
        let env: EnvFn = Arc::new(|_| Some("value1234".into()));
        let b = Brokers::new(store_of(dir.path()), true, env);
        assert!(b.check_for_trading("real", &Limits::default(), None).unwrap_err().contains("type its name"));
        assert!(b.check_for_trading("real", &Limits::default(), Some("real")).unwrap_err().contains("max_order_value"));
        let lim = Limits { max_order_value: Some(10.0), max_position_value: Some(50.0), ..Default::default() };
        assert!(b.check_for_trading("real", &lim, Some("real")).is_ok());
    }

    #[test]
    fn stored_mappings_describe_their_settings_and_credentials_stay_on_the_server() {
        let (dir, b) = workspace_with("alpaca-paper.json", "http://127.0.0.1:1");
        let backends = |b: &Brokers| b.settings_schema()["backends"].as_array().unwrap().clone();
        let apis: Vec<String> = backends(&b).iter().map(|m| m["name"].as_str().unwrap().to_owned()).collect();
        assert_eq!(apis, ["alpaca", "tradier"]);
        let tradier = backends(&b).into_iter().find(|m| m["name"] == "tradier").unwrap();
        assert_eq!(tradier["capabilities"]["multileg"], true);
        // a mapping of its own: a new API without any code
        let mut m = example("mappings/alpaca.json");
        m["api"] = "mybroker".into();
        m["title"] = "My broker".into();
        let c = json!({"name": "mine", "mapping": "mybroker", "credentials": {"key_id": "MY_KEY", "secret_key": {"store": "my-secret"}}});
        let r = b.import(&[m, c]);
        assert!(r.errors.is_empty(), "{r:?}");
        assert!(backends(&b).iter().any(|m| m["label"] == "My broker"));
        let info = b.list().into_iter().find(|i| i.name == "mine").unwrap();
        assert_eq!((info.mapping.as_str(), info.real_money, info.ready), ("mybroker", false, false));
        assert_eq!(info.missing_env, ["MY_KEY"]);
        assert_eq!(info.missing.len(), 2, "{:?}", info.missing);
        // a saved secret is read through the secret store, and its value is never shown or stored
        let b = Brokers::new(store_of(dir.path()), false, Arc::new(|n| (n == "MY_KEY").then(|| "key-1".to_owned()))).with_secret_store(Arc::new(|k| (k == "my-secret").then(|| "very-secret-1".to_owned())));
        let info = b.list().into_iter().find(|i| i.name == "mine").unwrap();
        assert!(info.ready, "{info:?}");
        let view = b.settings("mine").unwrap();
        assert_eq!(view["credentials"]["secret_key"], json!({"store": "my-secret"}));
        assert!(!view.to_string().contains("very-secret-1") && !view.to_string().contains("key-1"));
        let stored = std::fs::read_to_string(dir.path().join(".studio/config.json")).unwrap();
        assert!(!stored.contains("very-secret-1") && !stored.contains("key-1"));
        // a secret in a file on the server
        let secret_file = dir.path().join("secret.txt");
        std::fs::write(&secret_file, "  file-secret-1\n").unwrap();
        b.save_connection(&json!({"name": "filed", "mapping": "mybroker", "credentials": {"key_id": "MY_KEY", "secret_key": {"file": secret_file.to_str().unwrap()}}})).unwrap();
        let info = b.list().into_iter().find(|i| i.name == "filed").unwrap();
        assert!(info.ready, "{info:?}");
        std::fs::remove_file(&secret_file).unwrap();
        let info = b.list().into_iter().find(|i| i.name == "filed").unwrap();
        assert!(!info.ready && info.missing[0].contains("the file"), "{info:?}");
    }
}
