//! Brokerage connections: the API mappings, the connections (one brokerage account each), the
//! global kill switch and the live-trading gate.
//!
//! Nothing is built in (see `docs/brokers.md`; the files in `examples/brokers/` are only
//! examples, and nothing loads them by itself).
//!
//! - A **mapping** describes an API and can only send requests to its own declared hosts. Mappings
//!   are records of kind [`MAPPING`] in the configuration store ([`ConfigStore`]): the platform
//!   database when Studio has one, files in the workspace otherwise.
//! - A **connection** is a connection in the Settings section [`SECTION`], whose type is the
//!   mapping it uses: paper or live, the safety limits, and its credentials. With a database,
//!   Settings keeps it as a record of kind `brokers` and its credentials as secrets encrypted
//!   with the master key; a credential can also be `${NAME}`, an environment variable of the
//!   server. Credential values never appear in a listing, an error or the page.
//!
//! Both get there from the Settings page, the dashboard's API, or by importing JSON files in
//! the `eztrading-config` format (`ezt-studio --import`, `POST /api/brokers/import`).

use crate::config_store::{ConfigStore, DbConfigStore, FileConfig};
use crate::settings::{self as st, Resolved, Settings, SettingsError};
use crate::sign_in::{Answer, SignIns};
use ezt_broker::mapping::SIGN_IN;
use ezt_broker::*;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::result::Result;
use std::sync::Arc;
use std::time::Instant;

pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The record kind of mappings (named by their `api`).
pub const MAPPING: &str = "broker_mapping";
/// The Settings section of brokerage connections, which is also the record kind Settings keeps
/// them under in the database (`{"type": <mapping>, "values": {...}}`).
pub const SECTION: &str = "brokers";
/// The format of import files (shared with `ezt-db import`).
pub const IMPORT_FORMAT: &str = "eztrading-config";

/// The default largest mapping or connection document accepted (see [`Brokers::with_max_document_bytes`]).
pub const DEFAULT_MAX_DOCUMENT_BYTES: u64 = 64 * 1024;

/// Reads mappings and turns a Settings connection into a checked connection. Cheap to clone,
/// so the Settings page's Test button can hold one.
#[derive(Clone)]
struct Reader {
    mappings: Arc<dyn ConfigStore>,
    env: EnvFn,
    sign_ins: Arc<SignIns>,
}

/// A connection read from Settings, with the credential values it was saved with.
pub struct Loaded {
    pub spec: ConnectionSpec,
    values: BTreeMap<String, String>,
    env: EnvFn,
    sign_ins: Arc<SignIns>,
}

impl Loaded {
    /// Reads a credential from its source. Values never leave the server.
    fn resolve(&self, r: &CredentialRef) -> Option<String> {
        match r {
            CredentialRef::Setting(k) => self.values.get(k).cloned(),
            CredentialRef::Env(n) => (self.env)(n),
            CredentialRef::File(p) => ezt_broker::read_secret_file(p),
            CredentialRef::Value(v) => Some(v.clone()),
            CredentialRef::Store(_) => None,
        }
    }

    fn connect(&self) -> Result<Box<dyn Broker>, String> {
        let tokens = self.spec.mapping.sign_in.as_ref().map(|_| self.sign_ins.source(self.spec.name(), &self.spec.base_url()));
        self.spec.connect_with(&|r| self.resolve(r), tokens).map_err(|e| e.message)
    }

    /// For a brokerage opened with a browser sign-in: whether there is one. It may have run out.
    fn signed_in(&self) -> Option<bool> {
        self.spec.mapping.sign_in.as_ref().map(|_| self.sign_ins.signed_in(self.spec.name(), &self.spec.base_url()))
    }

    /// Every credential without a value, as "label (where it should come from)".
    fn missing(&self) -> Vec<String> {
        let sign_in = (self.signed_in() == Some(false)).then(|| "Brokerage sign-in (not signed in yet)".to_owned());
        let credentials = self
            .spec
            .missing(&|r| self.resolve(r))
            .into_iter()
            .map(|(slot, r)| {
                let label = self.spec.mapping.credentials.get(&slot).map_or(slot.as_str(), |c| c.label.as_str());
                match r {
                    CredentialRef::Setting(_) => format!("{label} (not set in Settings)"),
                    other => format!("{label} ({} is not set)", other.describe()),
                }
            });
        sign_in.into_iter().chain(credentials).collect()
    }
}

/// Drops empty values (an unset field) and writes whole numbers as integers, so the values a
/// settings form holds read as a connection document.
fn tidy(v: &mut Value) {
    if let Value::Object(m) = v {
        for x in m.values_mut() {
            tidy(x);
        }
        m.retain(|_, x| !(x.is_null() || x.as_str() == Some("") || x.as_array().is_some_and(Vec::is_empty)));
    } else if let Some(f) = v.as_f64().filter(|f| !v.is_i64() && !v.is_u64() && f.fract() == 0.0 && f.abs() < 9.0e15) {
        *v = Value::from(f as i64);
    }
}

impl Reader {
    fn mapping_json(&self, api: &str) -> Result<Value, String> {
        if !valid_name(api) {
            return Err(format!("`{api}` is not a valid mapping name"));
        }
        self.mappings.get(MAPPING, api)?.ok_or_else(|| format!("there is no mapping named `{api}`: import one or add it in the settings"))
    }

    /// The connection a Settings connection describes. `env_refs` names the credentials saved as
    /// `${NAME}`, so a missing one is reported as the variable it is.
    fn load(&self, r: &Resolved, env_refs: &BTreeMap<String, String>) -> Result<Loaded, String> {
        let mapping = Mapping::parse(&self.mapping_json(&r.kind)?)?;
        let mut doc = r.to_json("mapping");
        let mut values = BTreeMap::new();
        if let Some(Value::Object(c)) = doc.as_object_mut().and_then(|d| d.remove("credentials")) {
            for (slot, v) in c {
                if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                    values.insert(slot, s.to_owned());
                }
            }
        }
        // What a sign-in gave is read where it is used, never from here.
        if let Some(d) = doc.as_object_mut() {
            d.remove(SIGN_IN);
        }
        tidy(&mut doc);
        let creds: Map<String, Value> = mapping
            .credentials
            .keys()
            .map(|slot| {
                let source = match env_refs.get(&format!("credentials.{slot}")) {
                    Some(n) => json!({ "env": n }),
                    None => json!({ "setting": slot }),
                };
                (slot.clone(), source)
            })
            .collect();
        doc["credentials"] = Value::Object(creds);
        let spec = ConnectionSpec::load(&doc, &|api| self.mapping_json(api))?;
        Ok(Loaded { spec, values, env: self.env.clone(), sign_ins: self.sign_ins.clone() })
    }
}

pub struct Brokers {
    reader: Reader,
    settings: Arc<Settings>,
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
    /// For a brokerage opened with a browser sign-in: whether there is one. It may have run out.
    pub signed_in: Option<bool>,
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

/// What an import did: the mappings and connections saved, and each record refused or skipped.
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

fn settings_err(e: SettingsError) -> String {
    e.to_string()
}

/// Registers the two record kinds with the database layer, so a record of either kind is checked
/// whenever it is saved or imported through `com::db` (by Studio or `ezt-db import`).
pub fn register_kinds() {
    use com::db::configs::{register_kind, KindSpec};
    let _ = register_kind(KindSpec {
        kind: MAPPING.into(),
        label: "Brokerage APIs".into(),
        help: "Mappings: how to talk to one brokerage's API (see docs/brokers.md).".into(),
        validate: Some(Arc::new(|body: &Value| Mapping::parse(body).map(|_| ()))),
    });
    let _ = register_kind(KindSpec {
        kind: SECTION.into(),
        label: "Brokerage accounts".into(),
        help: "Connections: one brokerage account each, on a mapping (`type`), with its limits and credentials.".into(),
        validate: Some(Arc::new(check_connection_record)),
    });
}

/// A connection record as Settings keeps it: `{"type": <mapping>, "values": {...}}`.
fn check_connection_record(body: &Value) -> Result<(), String> {
    let o = body.as_object().ok_or("a brokerage account is a JSON object")?;
    if let Some(k) = o.keys().find(|k| !matches!(k.as_str(), "type" | "values" | "position")) {
        return Err(format!("unknown key `{k}`: a brokerage account has `type` (the mapping it uses) and `values`"));
    }
    let ty = o.get("type").and_then(Value::as_str).ok_or("`type` names the mapping the account uses")?;
    if !valid_name(ty) {
        return Err(format!("`{ty}` is not a valid mapping name"));
    }
    if o.get("values").is_some_and(|v| !v.is_object()) {
        return Err("`values` is an object of settings".into());
    }
    Ok(())
}

/// Is `v` where a value comes from (`{"env": ...}`, `{"$secret": ...}`, ...) rather than a group of settings?
fn is_source(v: &Value) -> bool {
    v.as_object().is_some_and(|o| o.len() == 1 && o.keys().all(|k| matches!(k.as_str(), "env" | "$secret" | "file" | "value" | "store")))
}

/// `{"credentials": {"token": x}}` -> `{"credentials.token": x}`.
fn flatten(prefix: &str, v: &Map<String, Value>, out: &mut Map<String, Value>) {
    for (k, x) in v {
        let key = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match x {
            Value::Object(o) if !is_source(x) => flatten(&key, o, out),
            _ => {
                out.insert(key, x.clone());
            }
        }
    }
}

/// Where imported values come from: the file's own `secrets`, and whether files on the server may be read.
struct Sources<'a> {
    secrets: &'a Map<String, Value>,
    read_files: bool,
}

impl Sources<'_> {
    /// A value as Settings takes it: the value itself, or `{"env": NAME}`.
    fn settle(&self, key: &str, v: &Value, depth: u8) -> Result<Value, String> {
        let Some(o) = v.as_object().filter(|_| is_source(v)) else { return Ok(v.clone()) };
        let (kind, arg) = o.iter().next().expect("one key");
        let arg = arg.as_str().ok_or_else(|| format!("`{key}`: `{kind}` takes a string"));
        match kind.as_str() {
            "env" => Ok(json!({ "env": arg? })),
            "value" => Ok(Value::String(arg?.to_owned())),
            "$secret" if depth == 0 => {
                let name = arg?;
                let s = self.secrets.get(name).ok_or_else(|| format!("`{key}` refers to the secret `{name}`, which the file's `secrets` does not have"))?;
                self.settle(key, s, 1)
            }
            "file" if self.read_files => {
                let p = arg?;
                if !p.starts_with('/') {
                    return Err(format!("`{key}`: `{p}` must be an absolute path"));
                }
                ezt_broker::read_secret_file(p).map(Value::String).ok_or_else(|| format!("`{key}`: cannot read the file `{p}`"))
            }
            "file" => Err(format!("`{key}`: a file on the server can only be read by an import from the command line (ezt-studio --import)")),
            _ => Err(format!("`{key}`: give the value, or `{{\"env\": NAME}}` for an environment variable of the server")),
        }
    }
}

/// One connection to import: its name, its mapping and its settings values.
struct ConnectionDoc {
    name: String,
    mapping: String,
    values: Map<String, Value>,
}

impl ConnectionDoc {
    /// `{"type": ..., "values": {...}}` (the record body), with `name` given.
    fn from_record(name: &str, body: &Value, src: &Sources) -> Result<Self, String> {
        check_connection_record(body)?;
        let mapping = body["type"].as_str().unwrap_or_default().to_owned();
        let mut flat = Map::new();
        flatten("", body.get("values").and_then(Value::as_object).unwrap_or(&Map::new()), &mut flat);
        let values = flat.iter().map(|(k, v)| Ok((k.clone(), src.settle(k, v, 0)?))).collect::<Result<_, String>>()?;
        Ok(Self { name: name.to_owned(), mapping, values })
    }

    /// The older connection document: `{"name", "mapping", "environment", "credentials": {...},
    /// "limits": {...}, ...}`. A credential written as a bare name is an environment variable.
    fn from_document(doc: &Value, src: &Sources) -> Result<Self, String> {
        let o = doc.as_object().ok_or("a connection is a JSON object")?;
        let name = o.get("name").and_then(Value::as_str).ok_or("a connection needs a `name`")?.to_owned();
        let mapping = o.get("mapping").and_then(Value::as_str).ok_or("`mapping` names the mapping the connection uses")?.to_owned();
        let mut values = Map::new();
        for (k, v) in o {
            match k.as_str() {
                "name" | "mapping" => {}
                "credentials" => {
                    for (slot, c) in v.as_object().ok_or("`credentials` is an object")? {
                        let key = format!("credentials.{slot}");
                        let c = match c {
                            Value::String(n) => json!({ "env": n }),
                            Value::Object(_) if c.get("store").is_some() => {
                                return Err(format!("`{key}`: saved-secret ids are gone; type the value in Settings or give `{{\"env\": NAME}}`"))
                            }
                            other => other.clone(),
                        };
                        values.insert(key.clone(), src.settle(&key, &c, 0)?);
                    }
                }
                _ => {
                    let mut one = Map::new();
                    one.insert(k.clone(), v.clone());
                    flatten("", &one, &mut values);
                }
            }
        }
        Ok(Self { name, mapping, values })
    }
}

impl Brokers {
    /// Mappings in `mappings`, connections in the Settings section [`SECTION`] (registered here).
    /// `env` must read the same environment as `settings` does.
    pub fn new(mappings: Arc<dyn ConfigStore>, settings: Arc<Settings>, allow_live: bool, env: EnvFn) -> Self {
        let sign_ins = SignIns::new(&settings, SECTION);
        let b = Self { reader: Reader { mappings, env, sign_ins }, settings, kill: KillSwitch::default(), allow_live, max_document_bytes: DEFAULT_MAX_DOCUMENT_BYTES };
        b.refresh_settings();
        b
    }

    /// Mappings in the workspace's files, credentials from the process environment.
    pub fn from_process_env(workspace: &Path, settings: Arc<Settings>, allow_live: bool) -> Self {
        Self::new(Arc::new(FileConfig::in_workspace(workspace)), settings, allow_live, Arc::new(|n| std::env::var(n).ok()))
    }

    /// Mappings in the platform database, credentials from the process environment.
    pub fn in_database(cfg: &com::db::DbConfig, settings: Arc<Settings>, allow_live: bool) -> Result<Self, String> {
        register_kinds();
        Ok(Self::new(Arc::new(DbConfigStore::open(cfg)?), settings, allow_live, Arc::new(|n| std::env::var(n).ok())))
    }

    /// The largest mapping or connection document accepted (a setting, not a constant).
    pub fn with_max_document_bytes(mut self, n: u64) -> Self {
        self.max_document_bytes = n.max(1024);
        self
    }

    /// Where the mappings and connections are kept, in words.
    pub fn storage(&self) -> String {
        format!("mappings in {}; connections in the settings ({})", self.reader.mappings.describe(), self.settings.storage())
    }

    pub fn max_document_bytes(&self) -> u64 {
        self.max_document_bytes
    }

    /// Puts the brokerage section on the Settings page, with one connection type per usable
    /// mapping and its Test button. Called again whenever the mappings change.
    fn refresh_settings(&self) {
        let schema = self.settings_schema();
        if let Err(e) = self.settings.register_json(&schema) {
            eprintln!("warning: the brokerage settings could not be shown: {e}");
            return;
        }
        for b in schema["backends"].as_array().into_iter().flatten() {
            let Some(api) = b["name"].as_str() else { continue };
            let reader = self.reader.clone();
            let tester: st::Tester = Arc::new(move |r: &Resolved| {
                run_test(reader.load(r, &BTreeMap::new()), None).into_iter().map(|s| st::TestStep { name: s.name, ok: s.ok, detail: s.detail }).collect()
            });
            self.settings.register_tester(SECTION, api, tester);
        }
    }

    /// A mapping by name, from the store.
    pub fn mapping_json(&self, api: &str) -> Result<Value, String> {
        self.reader.mapping_json(api)
    }

    /// The names of the stored mappings.
    pub fn mappings(&self) -> Vec<String> {
        self.reader.mappings.list(MAPPING).unwrap_or_default().into_iter().filter(|n| valid_name(n)).collect()
    }

    /// The brokerage section of the settings page (see [`ezt_broker::mapping::settings_schema`]):
    /// every stored mapping that can be used as a connection type, and the others under `errors`.
    pub fn settings_schema(&self) -> Value {
        let (mut ok, mut errors) = (vec![], vec![]);
        for n in self.mappings() {
            let m = self.mapping_json(&n).and_then(|v| Mapping::parse(&v)).and_then(|m| {
                // each mapping must also make a valid settings form on its own
                st::Section::from_json(&ezt_broker::mapping::settings_schema(std::slice::from_ref(&m))).map(|_| m)
            });
            match m {
                Ok(m) => ok.push(m),
                Err(e) => errors.push(json!({"name": n, "error": e})),
            }
        }
        let mut v = ezt_broker::mapping::settings_schema(&ok);
        v["errors"] = errors.into();
        v
    }

    /// The names of the connections.
    fn names(&self) -> Vec<String> {
        self.settings.connections(SECTION).into_iter().map(|c| c.name).filter(|n| valid_name(n)).collect()
    }

    /// The credentials of a saved connection that are `${NAME}` (environment variables).
    fn env_refs(&self, name: &str) -> BTreeMap<String, String> {
        let view = self.settings.view();
        let conns = view["sections"][SECTION]["connections"].as_array().cloned().unwrap_or_default();
        let Some(c) = conns.into_iter().find(|c| c["name"] == name) else { return BTreeMap::new() };
        c["values"].as_object().into_iter().flatten().filter_map(|(k, v)| v["env"].as_str().map(|n| (k.clone(), n.to_owned()))).collect()
    }

    fn load(&self, name: &str) -> Result<Loaded, String> {
        if !valid_name(name) {
            return Err(format!("`{name}` is not a valid connection name"));
        }
        let r = self.settings.connection(SECTION, name).ok_or_else(|| format!("there is no connection named `{name}`"))?;
        self.reader.load(&r, &self.env_refs(name)).map_err(|e| format!("{name}: {e}"))
    }

    pub fn spec(&self, name: &str) -> Result<ConnectionSpec, String> {
        self.load(name).map(|l| l.spec)
    }

    /// A connection as the dashboard shows it: where each credential comes from, never its value.
    pub fn settings(&self, name: &str) -> Result<Value, String> {
        let l = self.load(name)?;
        let mut v = l.spec.settings_view();
        v["missing"] = l.missing().into();
        Ok(v)
    }

    /// Starts a browser sign-in for a saved connection. Returns the brokerage's address to open;
    /// the browser comes back to `redirect`.
    pub fn sign_in(&self, name: &str, redirect: &str) -> Result<String, String> {
        let l = self.load(name)?;
        let how = l.spec.mapping.sign_in.as_ref().ok_or_else(|| format!("`{name}` is not opened with a sign-in"))?;
        self.reader.sign_ins.begin(name, &l.spec.base_url(), how, redirect)
    }

    /// Finishes a sign-in with what the browser came back with. Returns the connection's name.
    pub fn finish_sign_in(&self, a: &Answer) -> Result<String, String> {
        self.reader.sign_ins.finish(a, &|name| self.spec(name).map(|s| s.base_url()))
    }

    pub fn kill_switch(&self) -> KillSwitch {
        self.kill.clone()
    }

    pub fn allow_live(&self) -> bool {
        self.allow_live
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
        self.reader.mappings.put(MAPPING, &m.api, doc)?;
        self.refresh_settings();
        Ok(m.api)
    }

    /// Adds or changes a connection: `{"name", "type": <mapping>, "values": {...}}` (the values
    /// as the Settings page has them; `credentials.token` or nested), or the older connection
    /// document (`{"name", "mapping", "credentials": {...}, ...}`). Values left out are kept. A
    /// credential is its value (saved encrypted) or `{"env": NAME}`. Returns its name.
    pub fn save_connection(&self, doc: &Value) -> Result<String, String> {
        let src = Sources { secrets: &Map::new(), read_files: false };
        let c = match doc.get("type") {
            Some(_) => {
                let name = doc.get("name").and_then(Value::as_str).ok_or("a connection needs a `name`")?;
                let mut body = doc.clone();
                if let Some(o) = body.as_object_mut() {
                    o.remove("name");
                }
                ConnectionDoc::from_record(name, &body, &src)?
            }
            None => ConnectionDoc::from_document(doc, &src)?,
        };
        self.check_size(doc)?;
        self.save(c)
    }

    fn save(&self, c: ConnectionDoc) -> Result<String, String> {
        let ConnectionDoc { name, mapping, values } = c;
        if !valid_name(&name) {
            return Err(format!("`{name}` is not a valid connection name (letters, digits, - and _, at most 40)"));
        }
        if RESERVED.contains(&name.as_str()) {
            return Err(format!("`{name}` is a reserved word; pick another connection name"));
        }
        self.mapping_json(&mapping)?;
        if values.get(SIGN_IN).is_some_and(|v| !v.is_null()) {
            return Err("a brokerage sign-in cannot be written or imported: save the connection, then press its Sign in button in Settings".into());
        }
        // Check the connection as it will be, before anything is saved. Credential values are
        // not needed for that.
        let current = self.settings.connection(SECTION, &name).filter(|c| c.kind == mapping);
        let mut merged = current.as_ref().map(|c| c.values.clone()).unwrap_or_default();
        for (k, v) in &values {
            merged.insert(k.clone(), if k.starts_with("credentials.") { Value::Null } else { v.clone() });
        }
        self.reader.load(&Resolved { name: name.clone(), kind: mapping.clone(), values: merged }, &BTreeMap::new())?;
        if self.settings.connection(SECTION, &name).is_some() {
            self.settings.update_connection(SECTION, &name, Some(&mapping), None, &values).map_err(settings_err)?;
        } else {
            self.settings.add_connection(SECTION, &name, &mapping, &values).map_err(settings_err)?;
        }
        Ok(name)
    }

    /// The connections that use the mapping `api`.
    fn users_of(&self, api: &str) -> Vec<String> {
        self.settings.connections(SECTION).into_iter().filter(|c| c.kind == api).map(|c| c.name).collect()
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
        let removed = self.reader.mappings.delete(MAPPING, api)?;
        self.refresh_settings();
        Ok(removed)
    }

    pub fn delete_connection(&self, name: &str) -> Result<bool, String> {
        if !valid_name(name) {
            return Err(format!("`{name}` is not a valid connection name"));
        }
        match self.settings.remove_connection(SECTION, name) {
            Ok(_) => Ok(true),
            Err(SettingsError::NotFound(_)) => Ok(false),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Saves imported documents (see [`Self::import_files`]); files on the server are not read.
    pub fn import(&self, docs: &[Value]) -> ImportReport {
        self.import_with(docs, false)
    }

    /// Saves imported documents, as `ezt-studio --import` does: a credential may also be
    /// `{"file": "/absolute/path"}`, read once and saved.
    pub fn import_files(&self, docs: &[Value]) -> ImportReport {
        self.import_with(docs, true)
    }

    /// Each document is an `eztrading-config` file (`{"format": "eztrading-config", "version": 1,
    /// "configs": [{"kind", "name", "body"}], "secrets": {...}}`), one such record, or an older
    /// mapping (it has an `api`) or connection (it has a `mapping`) document. Mappings are saved
    /// first, so one import can bring an API and its accounts together. Each record stands alone:
    /// one refused does not stop the others. Records of other kinds are left for `ezt-db import`.
    fn import_with(&self, docs: &[Value], read_files: bool) -> ImportReport {
        let mut r = ImportReport::default();
        let no_secrets = Map::new();
        // (secrets of its file, kind, name, body)
        let mut records: Vec<(&Map<String, Value>, String, String, Value)> = vec![];
        for d in docs {
            if let Some(f) = d.get("format") .and_then(Value::as_str).filter(|_| d.get("configs").is_some()) {
                if f != IMPORT_FORMAT || d.get("version").and_then(Value::as_i64).is_some_and(|v| v != 1) {
                    r.errors.push(format!("a file in the format `{f}` (version {}): Studio reads `{IMPORT_FORMAT}` version 1", d["version"]));
                    continue;
                }
                let secrets = d.get("secrets").and_then(Value::as_object).unwrap_or(&no_secrets);
                for c in d["configs"].as_array().into_iter().flatten() {
                    let s = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
                    records.push((secrets, s("kind"), s("name"), c.get("body").cloned().unwrap_or(Value::Null)));
                }
            } else if let (Some(kind), Some(body)) = (d.get("kind").and_then(Value::as_str), d.get("body")) {
                records.push((&no_secrets, kind.to_owned(), d.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(), body.clone()));
            } else if let Some(api) = d.get("api") {
                records.push((&no_secrets, MAPPING.into(), api.as_str().unwrap_or_default().to_owned(), d.clone()));
            } else if d.get("mapping").is_some() {
                records.push((&no_secrets, String::new(), d.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(), d.clone()));
            } else {
                let label = d.get("name").and_then(Value::as_str).unwrap_or("(unnamed)");
                r.errors.push(format!("{label}: not an {IMPORT_FORMAT} file, a mapping (no `api`) or a connection (no `mapping`)"));
            }
        }
        for (_, kind, name, body) in records.iter().filter(|x| x.1 == MAPPING) {
            let res = match body.get("api").and_then(Value::as_str) {
                Some(api) if !name.is_empty() && api != name => Err(format!("the record is named `{name}` but the mapping's `api` is `{api}`")),
                _ => self.save_mapping(body),
            };
            match res {
                Ok(n) => r.mappings.push(n),
                Err(e) => r.errors.push(format!("{kind} {name}: {e}")),
            }
        }
        for (secrets, kind, name, body) in records.iter().filter(|x| x.1 != MAPPING) {
            let src = Sources { secrets, read_files };
            let label = if kind.is_empty() { "connection" } else { kind.as_str() };
            let res = match kind.as_str() {
                SECTION => self.check_size(body).and_then(|_| ConnectionDoc::from_record(name, body, &src)).and_then(|c| self.save(c)),
                "" => self.check_size(body).and_then(|_| ConnectionDoc::from_document(body, &src)).and_then(|c| self.save(c)),
                other => {
                    r.errors.push(format!("{other} {name}: skipped, not a brokerage record (import it with ezt-db import, or in Settings)"));
                    continue;
                }
            };
            match res {
                Ok(n) => r.connections.push(n),
                Err(e) => r.errors.push(format!("{label} {name}: {e}")),
            }
        }
        r
    }

    pub fn list(&self) -> Vec<BrokerInfo> {
        let mut out = vec![];
        for name in self.names() {
            out.push(match self.load(&name) {
                Ok(l) => {
                    let spec = &l.spec;
                    let missing_env: Vec<String> = spec.env_names().into_iter().filter(|n| (l.env)(n).filter(|v| !v.is_empty()).is_none()).collect();
                    let missing = l.missing();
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
                        signed_in: l.signed_in(),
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
                    signed_in: None,
                    error: Some(e),
                    ready: false,
                },
            });
        }
        out
    }

    /// A plain connection (no safety wrapper): only for reads such as the quote feed and the test.
    pub fn connect(&self, name: &str) -> Result<Box<dyn Broker>, String> {
        self.load(name)?.connect()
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
        let l = self.load(name)?;
        if l.spec.environment() == Environment::Live && !self.allow_live {
            return Err("live trading is disabled: start the server with --allow-live".into());
        }
        let conn = l.connect()?;
        let guarded = Guarded::new(conn, limits, self.kill.clone())?;
        Ok(Box::new(Replay::gated(Recording::new(guarded, sink), replay, gate)))
    }

    /// Read-only checks of a connection. Never places an order.
    pub fn test(&self, name: &str, symbol: Option<&str>) -> Vec<TestStep> {
        run_test(self.load(name), symbol)
    }
}

/// Read-only checks of a connection: its credentials, the account, positions, open orders and
/// optionally a quote. Never places an order.
fn run_test(loaded: Result<Loaded, String>, symbol: Option<&str>) -> Vec<TestStep> {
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
    let mut loaded = Some(loaded);
    if !step("connection and credentials", &mut || {
        let l = loaded.take().expect("once")?;
        let b = l.connect()?;
        let s = &l.spec;
        let env = serde_json::to_value(s.environment()).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
        let d = format!("{} ({}, {env}) at {}", s.name(), s.mapping.api, s.hosts().join(", "));
        conn = Some(b);
        Ok(d)
    }) {
        return steps;
    }
    let Some(mut b) = conn else { return steps };
    // A brokerage reached over MCP: whether its tools are still the ones the mapping calls.
    let tools = b.check_tools();
    if !matches!(tools, Ok(None)) {
        let ok = step("tools", &mut || tools.clone().map(|t| t.unwrap_or_default()).map_err(|e| e.message));
        if !ok && tools.is_err_and(|e| e.kind == ErrorKind::Auth) {
            return steps;
        }
    }
    step("account", &mut || b.account().map(|a| format!("cash {:.2}, equity {:.2}, buying power {:.2} {}", a.cash, a.equity, a.buying_power, a.currency)).map_err(|e| e.message));
    step("positions", &mut || b.positions().map(|p| format!("{} open position(s)", p.len())).map_err(|e| e.message));
    step("open orders", &mut || b.open_orders().map(|o| format!("{} working order(s)", o.len())).map_err(|e| e.message));
    if let Some(sym) = symbol.filter(|s| !s.is_empty()) {
        step(&format!("quote {sym}"), &mut || b.quote(sym).map(|q| format!("bid {} ask {} last {}", q.bid, q.ask, q.last)).map_err(|e| e.message));
    }
    steps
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
    use ezt_broker::fake_mcp::FakeMcp;

    /// An import file from `examples/brokers/` (`alpaca.json`, `tradier.json`, ...).
    pub(crate) fn example(file: &str) -> Value {
        let text = std::fs::read_to_string(format!("{}/../../examples/brokers/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// One record of an example file, by name (`{"kind", "name", "body"}`).
    pub(crate) fn example_record(file: &str, name: &str) -> Value {
        example(file)["configs"].as_array().unwrap().iter().find(|r| r["name"] == name).unwrap_or_else(|| panic!("{file} has no `{name}`")).clone()
    }

    /// The example mapping `api` (its body).
    pub(crate) fn example_mapping(api: &str) -> Value {
        example_record(&format!("{api}.json"), api)["body"].clone()
    }

    /// The workspace's mapping store, as a second server would open it.
    pub(crate) fn store_of(dir: &Path) -> Arc<dyn ConfigStore> {
        Arc::new(FileConfig::in_workspace(dir))
    }

    /// The brokerage connections of a workspace (its own settings and mappings), as a
    /// restarted server would open them.
    pub(crate) fn reopen(dir: &Path, allow_live: bool, env: EnvFn) -> Brokers {
        let settings = Settings::open(dir, env.clone()).unwrap();
        Brokers::new(store_of(dir), settings, allow_live, env)
    }

    fn in_memory(env: EnvFn) -> Brokers {
        Brokers::new(Arc::new(MemoryConfig::new()), Settings::in_memory(env.clone()), false, env)
    }

    /// A workspace holding the two example mappings and one example connection (`alpaca-paper`
    /// or `tradier-sandbox`) pointed at `base` (a local stand-in server).
    pub(crate) fn workspace_with(connection: &str, base: &str) -> (tempfile::TempDir, Brokers) {
        let dir = tempfile::tempdir().unwrap();
        let name = connection.trim_end_matches(".json");
        let tradier = name.starts_with("tradier");
        let env: EnvFn = Arc::new(move |n| match n {
            "ALPACA_KEY_ID" => Some("key-123".into()),
            "ALPACA_SECRET_KEY" => Some("secret-456".into()),
            "TRADIER_TOKEN" if tradier => Some("tok-abcdef".into()),
            "TRADIER_ACCOUNT" if tradier => Some("ACC1".into()),
            _ => None,
        });
        let b = reopen(dir.path(), false, env);
        let mut c = example_record(if tradier { "tradier.json" } else { "alpaca.json" }, name);
        c["body"]["values"]["base_url"] = base.into();
        let r = b.import(&[example_record("alpaca.json", "alpaca"), example_record("tradier.json", "tradier"), c]);
        assert!(r.errors.is_empty(), "{r:?}");
        (dir, b)
    }

    /// The Robinhood example at a stand-in: a connection `robinhood`, not signed in.
    pub(crate) fn robinhood_at(dir: &Path, server: &FakeMcp) -> Brokers {
        let b = reopen(dir, false, Arc::new(|_| None));
        let mut m = example_mapping("robinhood");
        m["environments"]["paper"] = json!({ "base_url": server.url() });
        b.save_mapping(&m).unwrap();
        b.save_connection(&json!({ "name": "robinhood", "type": "robinhood", "values": { "environment": "paper", "credentials.account": "ACC1" } })).unwrap();
        b
    }

    const BACK: &str = "http://localhost:8787/broker-sign-in";

    /// Does what the browser does: opens the address and reads where it is sent back to.
    pub(crate) fn browse(open: &str) -> Answer {
        let http = reqwest::blocking::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let r = http.get(open).send().unwrap();
        let to = r.headers()["location"].to_str().unwrap().to_owned();
        assert!(to.starts_with(BACK), "{to}");
        let q: Map<String, Value> = reqwest::Url::parse(&to).unwrap().query_pairs().map(|(k, v)| (k.into_owned(), Value::String(v.into_owned()))).collect();
        serde_json::from_value(q.into()).unwrap()
    }

    #[test]
    fn a_browser_sign_in_opens_a_brokerage_and_lasts() {
        let server = FakeMcp::start("ACC1", 5_000.0);
        let dir = tempfile::tempdir().unwrap();
        let b = robinhood_at(dir.path(), &server);
        let info = |b: &Brokers| b.list().remove(0);
        assert_eq!((info(&b).ready, info(&b).signed_in), (false, Some(false)));
        assert!(info(&b).missing[0].contains("not signed in"), "{:?}", info(&b));
        let steps = b.test("robinhood", None);
        assert!(!steps.last().unwrap().ok && steps.last().unwrap().detail.contains("sign in to `robinhood` in Settings"), "{steps:?}");

        let open = b.sign_in("robinhood", BACK).unwrap();
        for part in ["response_type=code", "code_challenge_method=S256", "resource=http", "scope=trade", "state="] {
            assert!(open.contains(part), "{open}");
        }
        let a = browse(&open);
        assert_eq!(b.finish_sign_in(&a).unwrap(), "robinhood");
        // The same answer a second time is worth nothing.
        assert!(b.finish_sign_in(&a).unwrap_err().contains("under way"));
        assert_eq!((info(&b).ready, info(&b).signed_in), (true, Some(true)));
        let steps = b.test("robinhood", None);
        assert!(steps.iter().all(|s| s.ok) && steps[1].detail.contains("all 6 that are used fit"), "{steps:?}");

        // Nothing it gave is shown or exported.
        for text in [b.settings.view().to_string(), b.settings.export().to_string(), b.settings("robinhood").unwrap().to_string(), format!("{:?}", b.list())] {
            assert!(!text.contains("tok-access") && !text.contains("tok-refresh"), "{text}");
        }
        // It is renewed when it runs out, for every connection in use and after a restart.
        let (mut one, mut two) = (b.connect("robinhood").unwrap(), b.connect("robinhood").unwrap());
        for _ in 0..3 {
            server.expire();
            assert_eq!(one.account().unwrap().cash, 5_000.0);
            assert_eq!(two.account().unwrap().cash, 5_000.0);
        }
        server.expire();
        let again = reopen(dir.path(), false, Arc::new(|_| None));
        assert!(again.connect("robinhood").unwrap().account().is_ok());
        // Taken back at the brokerage: it says what to do.
        server.revoke();
        let e = again.connect("robinhood").unwrap().account().unwrap_err();
        assert_eq!(e.kind, ErrorKind::Auth);
        assert!(e.message.contains("sign in to `robinhood` in Settings"), "{e}");
    }

    #[test]
    fn many_at_once_renew_a_sign_in_once() {
        let server = FakeMcp::start("ACC1", 5_000.0);
        let dir = tempfile::tempdir().unwrap();
        let b = robinhood_at(dir.path(), &server);
        b.finish_sign_in(&browse(&b.sign_in("robinhood", BACK).unwrap())).unwrap();
        server.expire();
        let all: Vec<_> = (0..8).map(|_| b.connect("robinhood").unwrap()).map(|mut c| std::thread::spawn(move || c.account().map(|a| a.cash))).collect();
        for t in all {
            assert_eq!(t.join().unwrap().unwrap(), 5_000.0);
        }
    }

    #[test]
    fn a_sign_in_belongs_to_its_connection_and_server() {
        let (server, other) = (FakeMcp::start("ACC1", 1.0), FakeMcp::start("ACC1", 2.0));
        let dir = tempfile::tempdir().unwrap();
        let b = robinhood_at(dir.path(), &server);
        // It cannot be written by hand or imported.
        let e = b.save_connection(&json!({ "name": "robinhood", "type": "robinhood", "values": { "sign_in": "{}" } })).unwrap_err();
        assert!(e.contains("press its Sign in button"), "{e}");
        assert!(b.sign_in("nope", BACK).is_err());
        // One begun elsewhere, or with a made-up state, is not finished here.
        let dir2 = tempfile::tempdir().unwrap();
        let theirs = robinhood_at(dir2.path(), &server);
        let a = browse(&theirs.sign_in("robinhood", BACK).unwrap());
        assert!(b.finish_sign_in(&a).unwrap_err().contains("another account"));
        // An answer from another sign-in server is not used.
        let mut a = browse(&b.sign_in("robinhood", BACK).unwrap());
        a.iss = Some("https://evil.example".into());
        assert!(b.finish_sign_in(&a).unwrap_err().contains("another sign-in server"));
        // Only the newest one of a connection counts.
        let first = browse(&b.sign_in("robinhood", BACK).unwrap());
        let second = browse(&b.sign_in("robinhood", BACK).unwrap());
        assert!(b.finish_sign_in(&first).is_err());
        b.finish_sign_in(&second).unwrap();
        // The mapping now points somewhere else: what the first server gave never goes there.
        let mut m = example_mapping("robinhood");
        m["environments"]["paper"] = json!({ "base_url": other.url() });
        b.save_mapping(&m).unwrap();
        assert_eq!(b.list()[0].signed_in, Some(false));
        assert!(b.connect("robinhood").unwrap().account().unwrap_err().message.contains("not signed in"));
        // Cleared like any other credential.
        b.settings.update_connection(SECTION, "robinhood", None, None, &Map::from_iter([(SIGN_IN.to_owned(), Value::Null)])).unwrap();
        assert!(b.settings.connection(SECTION, "robinhood").unwrap().values.get(SIGN_IN).map_or(true, Value::is_null));
    }

    #[test]
    fn a_sign_in_that_fails_says_why() {
        let server = FakeMcp::start("ACC1", 1.0);
        let dir = tempfile::tempdir().unwrap();
        let b = robinhood_at(dir.path(), &server);
        server.refuse_sign_in(true);
        let a = browse(&b.sign_in("robinhood", BACK).unwrap());
        assert!(b.finish_sign_in(&a).unwrap_err().contains("access was not given"));
        server.refuse_sign_in(false);
        // A brokerage that only sends people back to their own computer.
        server.only_local();
        assert!(b.sign_in("robinhood", BACK).is_ok());
        let e = b.sign_in("robinhood", "https://studio.example/broker-sign-in").unwrap_err();
        assert!(e.contains("only addresses on this computer"), "{e}");
        server.without_pkce();
        assert!(b.sign_in("robinhood", BACK).unwrap_err().contains("PKCE"));
        // A brokerage opened with a key has no such button.
        b.import(&[example("tradier.json")]);
        assert!(b.sign_in("tradier-sandbox", BACK).unwrap_err().contains("not opened with a sign-in"));
    }

    #[test]
    fn nothing_is_built_in() {
        let b = in_memory(Arc::new(|_| None));
        assert!(b.list().is_empty());
        assert!(b.settings_schema()["backends"].as_array().unwrap().is_empty());
        assert!(b.mapping_json("tradier").unwrap_err().contains("import"));
        assert!(b.spec("tradier-sandbox").is_err());
        // a connection needs its mapping first
        let r = b.import(&[example_record("tradier.json", "tradier-sandbox")]);
        assert!(r.connections.is_empty() && r.errors[0].contains("no mapping named `tradier`"), "{r:?}");
        // one file brings the API and the account together
        let r = b.import(&[example("tradier.json")]);
        assert_eq!((r.mappings, r.connections), (vec!["tradier".to_owned()], vec!["tradier-sandbox".to_owned()]));
        // and the connection is a connection of the Settings page
        let view = b.settings.view();
        assert!(view["schema"].as_array().unwrap().iter().any(|s| s["id"] == SECTION), "{view}");
        assert_eq!(view["sections"][SECTION]["connections"][0]["name"], "tradier-sandbox");
    }

    #[test]
    fn imports_and_edits_are_checked_and_saved_for_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let none: EnvFn = Arc::new(|_| None);
        let b = reopen(dir.path(), false, none.clone());
        let mut bad_mapping = example_record("alpaca.json", "alpaca");
        bad_mapping["name"] = "../x".into();
        bad_mapping["body"]["api"] = "../x".into();
        // a secret written in the file is saved encrypted (in the workspace: an owner-only file)
        let mut pasted = example_record("alpaca.json", "alpaca-paper");
        pasted["name"] = "pasted".into();
        pasted["body"]["values"]["credentials.secret_key"] = json!({"$secret": "alpaca-secret"});
        let mut unknown = pasted.clone();
        unknown["name"] = "unknown".into();
        unknown["body"]["values"]["credentials.secret_key"] = json!({"$secret": "nope"});
        let file = json!({"format": IMPORT_FORMAT, "version": 1, "secrets": {"alpaca-secret": "pasted-secret-1"},
            "configs": [example_record("alpaca.json", "alpaca"), bad_mapping, pasted, unknown, example_record("alpaca.json", "alpaca-paper"),
                        {"kind": "data", "name": "x", "body": {}}]});
        let r = b.import(&[file, json!({"name": "x"})]);
        assert_eq!((r.mappings.clone(), r.connections.clone()), (vec!["alpaca".to_owned()], vec!["pasted".to_owned(), "alpaca-paper".to_owned()]), "{r:?}");
        assert_eq!(r.errors.len(), 4, "{r:?}");
        assert!(r.errors.iter().any(|e| e.contains("skipped")), "{r:?}");
        assert!(!serde_json::to_string(&r).unwrap().contains("pasted-secret-1"));
        // a second server on the same workspace sees them
        let again = reopen(dir.path(), false, none.clone());
        assert_eq!(again.list().len(), 2);
        assert_eq!(again.mappings(), ["alpaca"]);
        let pasted = again.list().into_iter().find(|i| i.name == "pasted").unwrap();
        assert_eq!(pasted.missing_env, ["ALPACA_KEY_ID"], "the secret key is saved, the key id is still the variable: {pasted:?}");
        assert!(!again.settings.view().to_string().contains("pasted-secret-1"));
        // a mapping in use stays until its connections go
        assert!(again.delete_mapping("alpaca").unwrap_err().contains("alpaca-paper"));
        assert!(again.delete_connection("alpaca-paper").unwrap() && again.delete_connection("pasted").unwrap());
        assert!(!again.delete_connection("pasted").unwrap());
        assert!(again.delete_mapping("alpaca").unwrap());
        assert!(again.list().is_empty() && again.mappings().is_empty());
        assert!(again.settings_schema()["backends"].as_array().unwrap().is_empty());
        // documents larger than the setting are refused
        let small = reopen(dir.path(), false, none).with_max_document_bytes(1024);
        assert!(small.save_mapping(&example_mapping("tradier")).unwrap_err().contains("bytes"));
    }

    #[test]
    fn files_on_the_server_are_read_only_by_a_command_line_import() {
        let dir = tempfile::tempdir().unwrap();
        let b = reopen(dir.path(), false, Arc::new(|n| (n == "ALPACA_KEY_ID").then(|| "key-1".to_owned())));
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, "  file-secret-1\n").unwrap();
        let mut c = example_record("alpaca.json", "alpaca-paper");
        c["body"]["values"]["credentials.secret_key"] = json!({"file": secret.to_str().unwrap()});
        let docs = [example_record("alpaca.json", "alpaca"), c];
        let r = b.import(&docs);
        assert!(r.connections.is_empty() && r.errors[0].contains("command line"), "{r:?}");
        let r = b.import_files(&docs);
        assert!(r.errors.is_empty(), "{r:?}");
        std::fs::remove_file(&secret).unwrap();
        // read once and saved: the file is no longer needed
        assert!(b.list()[0].ready, "{:?}", b.list());
    }

    #[test]
    fn the_registry_lists_connections_with_their_readiness() {
        let fake = FakeServer::start(Flavor::Alpaca, "key-123", "", 1000.0);
        let (_dir, b) = workspace_with("alpaca-paper", &fake.url());
        let list = b.list();
        assert_eq!(list.len(), 1);
        assert!(list[0].ready && list[0].missing_env.is_empty(), "{:?}", list[0]);
        assert_eq!(list[0].environment, Some(Environment::Paper));
        b.save_connection(&json!({"name": "tradier-sandbox", "type": "tradier", "values": example_record("tradier.json", "tradier-sandbox")["body"]["values"]})).unwrap();
        // a connection whose mapping is gone (removed elsewhere) is listed with why
        b.settings.add_connection(SECTION, "broken", "alpaca", &Map::new()).unwrap();
        store_of(_dir.path()).delete(MAPPING, "alpaca").unwrap();
        let list = b.list();
        let t = list.iter().find(|i| i.name == "tradier-sandbox").unwrap();
        assert!(!t.ready);
        assert_eq!(t.missing_env, ["TRADIER_ACCOUNT", "TRADIER_TOKEN"]);
        assert!(t.missing.iter().any(|m| m.contains("TRADIER_TOKEN")), "{t:?}");
        assert!(list.iter().find(|i| i.name == "broken").unwrap().error.as_ref().unwrap().contains("no mapping named `alpaca`"));
    }

    #[test]
    fn the_tradier_connection_is_listed_and_tested_read_only() {
        let fake = FakeServer::start(Flavor::Tradier, "tok-abcdef", "ACC1", 7000.0);
        fake.price("ACME", 20.0);
        let (_d, b) = workspace_with("tradier-sandbox", &fake.url());
        let info = b.list().into_iter().find(|i| i.name == "tradier-sandbox").unwrap();
        assert!(info.ready, "{info:?}");
        assert_eq!(b.spec("tradier-sandbox").unwrap().mapping.api, "tradier");
        let steps = b.test("tradier-sandbox", Some("ACME"));
        assert!(steps.iter().all(|s| s.ok), "{steps:?}");
        assert!(steps.iter().any(|s| s.detail.contains("cash 7000")));
        // the Settings page's Test button runs the same checks
        let t = b.settings.test(SECTION, Some("tradier-sandbox")).unwrap();
        assert!(t.to_string().contains("cash 7000"), "{t}");
        assert!(fake.requests().iter().all(|r| r.starts_with("GET")), "{:?}", fake.requests());
    }

    #[test]
    fn names_are_checked() {
        let (_d, b) = workspace_with("alpaca-paper", "http://127.0.0.1:1");
        assert!(b.spec("../secret").is_err());
        assert!(b.spec("a/b").is_err());
        assert!(b.spec("nope").is_err());
        assert!(b.delete_connection("../x").is_err());
        let mut c = example_record("alpaca.json", "alpaca-paper");
        c["name"] = "a b".into();
        assert!(!b.import(&[c.clone()]).errors.is_empty());
        c["name"] = "import".into();
        assert!(b.import(&[c]).errors[0].contains("reserved"));
        // a live connection must not point at a test server
        let mut c = example_record("alpaca.json", "alpaca-paper");
        c["body"]["values"]["environment"] = "live".into();
        c["body"]["values"]["base_url"] = "http://127.0.0.1:1".into();
        assert!(!b.import(&[c]).errors.is_empty());
    }

    #[test]
    fn the_connection_test_reads_but_never_trades() {
        let fake = FakeServer::start(Flavor::Alpaca, "key-123", "", 5000.0);
        fake.price("ACME", 12.5);
        let (_d, b) = workspace_with("alpaca-paper", &fake.url());
        let steps = b.test("alpaca-paper", Some("ACME"));
        assert!(steps.iter().all(|s| s.ok), "{steps:?}");
        assert!(steps.iter().any(|s| s.detail.contains("cash 5000")));
        assert!(fake.requests().iter().all(|r| r.starts_with("GET")), "{:?}", fake.requests());
        let bad = FakeServer::start(Flavor::Alpaca, "different", "", 1.0);
        let (_d2, b2) = workspace_with("alpaca-paper", &bad.url());
        let steps = b2.test("alpaca-paper", None);
        assert!(!steps.iter().find(|s| s.name == "account").unwrap().ok);
    }

    /// Saves a live connection `real` on a mapping whose live host goes nowhere.
    pub(crate) fn add_live_connection(b: &Brokers) {
        let mut nowhere = example_mapping("alpaca");
        nowhere["api"] = "nowhere".into();
        nowhere["environments"]["live"] = json!({"base_url": "https://broker.invalid", "urls": {"data": "https://broker.invalid"}});
        b.save_mapping(&nowhere).unwrap();
        let mut v = example_record("alpaca.json", "alpaca-paper")["body"].clone();
        v["type"] = "nowhere".into();
        v["values"]["environment"] = "live".into();
        for k in ["limits.max_order_value", "limits.max_position_value", "limits.max_orders"] {
            v["values"].as_object_mut().unwrap().remove(k);
        }
        v["name"] = "real".into();
        b.save_connection(&v).unwrap();
    }

    #[test]
    fn limits_combine_to_the_stricter_value_and_live_needs_confirmation_and_limits() {
        let fake = FakeServer::start(Flavor::Alpaca, "key-123", "", 1000.0);
        let (dir, b) = workspace_with("alpaca-paper", &fake.url());
        let asked = Limits { max_order_value: Some(100.0), max_position_value: Some(10_000.0), ..Default::default() };
        let (_, l) = b.check_for_trading("alpaca-paper", &asked, None).unwrap();
        assert_eq!((l.max_order_value, l.max_position_value, l.max_orders), (Some(100.0), Some(5000.0), Some(200)));

        add_live_connection(&b);
        let e = b.check_for_trading("real", &Limits::default(), Some("real")).unwrap_err();
        assert!(e.contains("--allow-live"), "{e}");
        drop(b);
        let env: EnvFn = Arc::new(|_| Some("value1234".into()));
        let b = reopen(dir.path(), true, env);
        assert!(b.check_for_trading("real", &Limits::default(), None).unwrap_err().contains("type its name"));
        assert!(b.check_for_trading("real", &Limits::default(), Some("real")).unwrap_err().contains("max_order_value"));
        let lim = Limits { max_order_value: Some(10.0), max_position_value: Some(50.0), ..Default::default() };
        assert!(b.check_for_trading("real", &lim, Some("real")).is_ok());
    }

    #[test]
    fn stored_mappings_describe_their_settings_and_credentials_stay_on_the_server() {
        let (dir, b) = workspace_with("alpaca-paper", "http://127.0.0.1:1");
        let backends = |b: &Brokers| b.settings_schema()["backends"].as_array().unwrap().clone();
        let apis: Vec<String> = backends(&b).iter().map(|m| m["name"].as_str().unwrap().to_owned()).collect();
        assert_eq!(apis, ["alpaca", "tradier"]);
        let tradier = backends(&b).into_iter().find(|m| m["name"] == "tradier").unwrap();
        assert_eq!(tradier["capabilities"]["multileg"], true);
        // a mapping of its own: a new API without any code, at once a connection type in Settings
        let mut m = example_mapping("alpaca");
        m["api"] = "mybroker".into();
        m["title"] = "My broker".into();
        let c = json!({"kind": SECTION, "name": "mine", "body": {"type": "mybroker", "values": {"credentials": {"key_id": {"env": "MY_KEY"}}}}});
        let r = b.import(&[json!({"kind": MAPPING, "name": "mybroker", "body": m}), c]);
        assert!(r.errors.is_empty(), "{r:?}");
        assert!(backends(&b).iter().any(|m| m["label"] == "My broker"));
        assert!(b.settings.view()["schema"].to_string().contains("My broker"));
        let info = b.list().into_iter().find(|i| i.name == "mine").unwrap();
        assert_eq!((info.mapping.as_str(), info.real_money, info.ready), ("mybroker", false, false));
        assert_eq!(info.missing_env, ["MY_KEY"]);
        assert_eq!(info.missing.len(), 2, "{:?}", info.missing);
        assert!(info.missing.iter().any(|m| m.contains("not set in Settings")), "{:?}", info.missing);
        // a value typed in Settings is saved encrypted and never shown or listed
        let mut change = Map::new();
        change.insert("credentials.secret_key".into(), json!("very-secret-1"));
        b.settings.update_connection(SECTION, "mine", None, None, &change).unwrap();
        drop(b);
        let b = reopen(dir.path(), false, Arc::new(|n| (n == "MY_KEY").then(|| "key-1".to_owned())));
        let info = b.list().into_iter().find(|i| i.name == "mine").unwrap();
        assert!(info.ready, "{info:?}");
        let view = b.settings("mine").unwrap();
        assert_eq!(view["credentials"]["secret_key"], json!({"setting": "secret_key"}));
        assert_eq!(view["credentials"]["key_id"], json!({"env": "MY_KEY"}));
        for shown in [view.to_string(), serde_json::to_string(&b.list()).unwrap(), b.settings.view().to_string()] {
            assert!(!shown.contains("very-secret-1") && !shown.contains("key-1"), "{shown}");
        }
        let mappings = std::fs::read_to_string(dir.path().join(".studio/config.json")).unwrap();
        assert!(!mappings.contains("very-secret-1"));
    }

    #[test]
    fn mappings_and_connections_in_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = com::db::DbConfig::from_url(&format!("sqlite://{}/ez.db", dir.path().display())).unwrap().normalized().unwrap();
        let env: EnvFn = Arc::new(|_| None);
        let settings = crate::db_settings::open_in_database(&cfg, env.clone()).unwrap();
        let b = Brokers::in_database(&cfg, settings, false).unwrap();
        assert!(b.storage().contains("the database"), "{}", b.storage());
        let r = b.import(&[example("tradier.json"), example("alpaca.json")]);
        assert!(r.errors.is_empty(), "{r:?}");
        // records: the mappings under their kind, the connections as Settings keeps them
        let mut db = com::db::open(&cfg).unwrap();
        let m = db.config_get(MAPPING, "tradier").unwrap().unwrap();
        assert_eq!(m.body["api"], "tradier");
        let c = db.config_get(SECTION, "tradier-sandbox").unwrap().unwrap();
        assert_eq!((c.body["type"].clone(), c.body["values"]["credentials.token"].clone()), (json!("tradier"), json!({"env": "TRADIER_TOKEN"})));
        // a record that is not a mapping is refused by the registered kind
        let mut configs = com::db::Configs::new(db.as_mut());
        assert!(configs.put(MAPPING, "x", &json!({"api": "x"}), None).is_err());
        assert!(configs.put(SECTION, "y", &json!({"type": "tradier", "oops": 1}), None).is_err());
        // a restart (or another Studio) on the same database sees them
        let settings = crate::db_settings::open_in_database(&cfg, env).unwrap();
        let again = Brokers::in_database(&cfg, settings, false).unwrap();
        let names: Vec<String> = again.list().into_iter().map(|i| i.name).collect();
        assert_eq!(names, ["tradier-sandbox", "alpaca-paper"]);
        assert_eq!(again.mappings(), ["alpaca", "tradier"]);
    }
}
