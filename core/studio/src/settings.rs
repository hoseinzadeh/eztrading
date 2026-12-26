//! Settings: one schema-driven store for everything a user can change in Studio.
//!
//! Every part of the platform describes what it needs as a [`Section`]: either a
//! single form ([`Section::single`], e.g. limits) or a list of named connections
//! ([`Section::connections`], e.g. data providers, databases, brokerage accounts),
//! where each connection has a type and each type has its own fields. The web UI
//! draws its Settings page from these descriptions, so a new provider, database or
//! broker type appears there by registering a section or a type, with no UI code.
//!
//! Where a value comes from, highest first:
//! 1. a command-line flag ([`Settings::set_override`]),
//! 2. a value saved in Settings,
//! 3. the field's environment variable ([`Field::env`]),
//! 4. the field's default.
//!
//! Storage, all inside the workspace's `.studio/` folder (which gets its own
//! `.gitignore` so it is never committed):
//! - `settings.toml`: everything except secret values (readable, editable by hand);
//! - `secrets.toml`: secret values only, created with owner-only permissions (0600).
//!
//! Secrets are write-only through the API: the browser can set, replace or clear
//! one, never read it back; responses only say whether it is set. A secret may
//! also be a reference to an environment variable (`${NAME}`), in which case only
//! the variable's name is stored. Changing the address of a section or connection
//! (a `url` or `address` field) clears its saved secrets unless new ones are sent
//! in the same request, so a page cannot redirect a saved key to another server.

use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    Integer,
    Number,
    Bool,
    /// One of [`Field::options`].
    Select,
    /// Write-only: never sent back to the browser.
    Secret,
    /// `http(s)://` or `ws(s)://` address.
    Url,
    /// `host:port`.
    Address,
    Path,
    /// A list of strings.
    List,
    /// Names mapped to text (for example table names). Stored as a JSON object of strings.
    Map,
}

#[derive(Debug, Clone, Serialize)]
pub struct Field {
    pub key: String,
    pub label: String,
    pub kind: FieldKind,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub help: String,
    /// `null` when there is no default.
    pub default: Value,
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// How the options read on the page, in their order (empty: as they are).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub option_labels: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub placeholder: String,
    /// Environment variable used when nothing is saved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// A change takes effect only after Studio restarts.
    pub restart: bool,
    /// Kept by Studio itself: checked, saved and exported like the others, but not in the form.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

impl Field {
    fn new(key: &str, label: &str, kind: FieldKind) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            kind,
            help: String::new(),
            default: Value::Null,
            required: false,
            min: None,
            max: None,
            options: vec![],
            option_labels: vec![],
            placeholder: String::new(),
            env: None,
            restart: false,
            hidden: false,
        }
    }
    pub fn text(key: &str, label: &str) -> Self { Self::new(key, label, FieldKind::Text) }
    pub fn integer(key: &str, label: &str) -> Self { Self::new(key, label, FieldKind::Integer) }
    pub fn number(key: &str, label: &str) -> Self { Self::new(key, label, FieldKind::Number) }
    pub fn bool(key: &str, label: &str) -> Self { Self::new(key, label, FieldKind::Bool) }
    pub fn secret(key: &str, label: &str) -> Self { Self::new(key, label, FieldKind::Secret) }
    pub fn url(key: &str, label: &str) -> Self { Self::new(key, label, FieldKind::Url) }
    pub fn address(key: &str, label: &str) -> Self { Self::new(key, label, FieldKind::Address) }
    pub fn path(key: &str, label: &str) -> Self { Self::new(key, label, FieldKind::Path) }
    pub fn list(key: &str, label: &str) -> Self { Self::new(key, label, FieldKind::List) }
    pub fn select(key: &str, label: &str, options: &[&str]) -> Self {
        let mut f = Self::new(key, label, FieldKind::Select);
        f.options = options.iter().map(|s| s.to_string()).collect();
        f
    }
    /// How each option of a `select` reads on the page.
    pub fn option_labels(mut self, labels: &[&str]) -> Self {
        self.option_labels = labels.iter().map(|s| s.to_string()).collect();
        self
    }
    pub fn default(mut self, v: impl Into<Value>) -> Self {
        self.default = v.into();
        self
    }
    pub fn range(mut self, min: f64, max: f64) -> Self {
        self.min = Some(min);
        self.max = Some(max);
        self
    }
    pub fn help(mut self, h: &str) -> Self {
        self.help = h.into();
        self
    }
    pub fn placeholder(mut self, p: &str) -> Self {
        self.placeholder = p.into();
        self
    }
    pub fn env(mut self, name: &str) -> Self {
        self.env = Some(name.into());
        self
    }
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }
    pub fn restart(mut self) -> Self {
        self.restart = true;
        self
    }
    pub fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }

    fn is_address_like(&self) -> bool {
        matches!(self.kind, FieldKind::Url | FieldKind::Address)
    }

    /// Checks and normalizes a value for this field.
    pub fn validate(&self, v: &Value) -> Result<Value, String> {
        let name = &self.label;
        let in_range = |x: f64| -> Result<(), String> {
            if let Some(min) = self.min {
                if x < min {
                    return Err(format!("{name} must be at least {min}"));
                }
            }
            if let Some(max) = self.max {
                if x > max {
                    return Err(format!("{name} must be at most {max}"));
                }
            }
            Ok(())
        };
        let text = |v: &Value| -> Result<String, String> {
            let s = v.as_str().ok_or_else(|| format!("{name} must be text"))?.trim().to_owned();
            if s.len() > 2000 {
                return Err(format!("{name} is too long"));
            }
            if s.chars().any(|c| c.is_control()) {
                return Err(format!("{name} cannot contain control characters"));
            }
            Ok(s)
        };
        match self.kind {
            FieldKind::Text | FieldKind::Path | FieldKind::Secret => Ok(Value::String(text(v)?)),
            FieldKind::Integer => {
                let x = match v {
                    Value::Number(n) => n.as_i64().ok_or_else(|| format!("{name} must be a whole number"))?,
                    Value::String(s) => s.trim().parse::<i64>().map_err(|_| format!("{name} must be a whole number"))?,
                    _ => return Err(format!("{name} must be a whole number")),
                };
                in_range(x as f64)?;
                Ok(json!(x))
            }
            FieldKind::Number => {
                let x = match v {
                    Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
                    Value::String(s) => s.trim().parse::<f64>().map_err(|_| format!("{name} must be a number"))?,
                    _ => return Err(format!("{name} must be a number")),
                };
                if !x.is_finite() {
                    return Err(format!("{name} must be a number"));
                }
                in_range(x)?;
                Ok(json!(x))
            }
            FieldKind::Bool => v.as_bool().map(Value::Bool).ok_or_else(|| format!("{name} must be true or false")),
            FieldKind::Select => {
                let s = text(v)?;
                if self.options.iter().any(|o| *o == s) {
                    Ok(Value::String(s))
                } else {
                    Err(format!("{name} must be one of: {}", self.options.join(", ")))
                }
            }
            FieldKind::Url => {
                let s = text(v)?;
                if s.is_empty() {
                    return Ok(Value::String(s));
                }
                let rest = ["https://", "http://", "wss://", "ws://"].iter().find_map(|p| s.strip_prefix(p));
                match rest {
                    Some(r) if !r.is_empty() && !r.starts_with('/') && !r.contains(char::is_whitespace) => Ok(Value::String(s)),
                    _ => Err(format!("{name} must start with http://, https://, ws:// or wss://")),
                }
            }
            FieldKind::Address => {
                let s = text(v)?;
                if s.is_empty() {
                    return Ok(Value::String(s));
                }
                parse_address(&s).map_err(|e| format!("{name}: {e}"))?;
                Ok(Value::String(s))
            }
            FieldKind::List => {
                let items: Vec<String> = match v {
                    Value::Array(a) => a.iter().map(|x| text(x)).collect::<Result<_, _>>()?,
                    Value::String(s) => s.split([',', '\n']).map(|x| x.trim().to_owned()).collect(),
                    _ => return Err(format!("{name} must be a list")),
                };
                Ok(json!(items.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>()))
            }
            FieldKind::Map => {
                let pairs: Vec<(String, String)> = match v {
                    Value::Object(o) => o.iter().map(|(k, x)| Ok((k.trim().to_owned(), text(x)?))).collect::<Result<_, String>>()?,
                    // "name = value" lines, as the page sends them
                    Value::String(s) => s
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .map(|l| l.split_once('=').map(|(k, x)| (k.trim().to_owned(), x.trim().to_owned())).ok_or_else(|| format!("{name}: write one `name = value` per line")))
                        .collect::<Result<_, String>>()?,
                    _ => return Err(format!("{name} must be a list of name = value pairs")),
                };
                let mut out = Map::new();
                for (k, x) in pairs {
                    if k.is_empty() || k.len() > 200 || k.chars().any(|c| c.is_control()) {
                        return Err(format!("{name}: `{k}` is not a valid name"));
                    }
                    out.insert(k, Value::String(x));
                }
                Ok(Value::Object(out))
            }
        }
    }
}

fn valid_id(id: &str) -> bool {
    !matches!(id, "export" | "import") && !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

impl Field {
    /// A field from its JSON description (see [`Section::from_json`]).
    pub fn from_json(v: &Value) -> Result<Field, String> {
        let key = v.get("key").and_then(Value::as_str).ok_or("a settings field needs `key`")?;
        // `.` for nested settings, e.g. `credentials.token`
        if key.is_empty() || key.len() > 64 || key.starts_with('.') || key.ends_with('.') || key.contains("..") || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
            return Err(format!("`{key}` is not a valid field key"));
        }
        let kind_name = v.get("kind").and_then(Value::as_str).unwrap_or("text");
        let kind: FieldKind = serde_json::from_value(json!(kind_name)).map_err(|_| format!("field `{key}`: unknown kind `{kind_name}`"))?;
        let mut f = Field::new(key, v.get("label").and_then(Value::as_str).unwrap_or(key), kind);
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        f.help = s("help");
        f.placeholder = s("placeholder");
        f.env = v.get("env").and_then(Value::as_str).map(str::to_owned);
        f.required = v.get("required").and_then(Value::as_bool).unwrap_or(false);
        f.restart = v.get("restart").and_then(Value::as_bool).unwrap_or(false);
        f.min = v.get("min").and_then(Value::as_f64);
        f.max = v.get("max").and_then(Value::as_f64);
        f.options = v.get("options").and_then(Value::as_array).map(|a| a.iter().filter_map(|o| o.as_str().map(str::to_owned)).collect()).unwrap_or_default();
        if f.kind == FieldKind::Select && f.options.is_empty() {
            return Err(format!("field `{key}`: a select needs `options`"));
        }
        if let Some(d) = v.get("default").filter(|d| !d.is_null()) {
            if f.kind == FieldKind::Secret {
                return Err(format!("field `{key}`: a secret cannot have a default"));
            }
            f.default = f.validate(d).map_err(|e| format!("field `{key}`: default: {e}"))?;
        }
        Ok(f)
    }
}

/// Splits `host:port` (IPv6 hosts in brackets).
pub fn parse_address(s: &str) -> Result<(String, u16), String> {
    let (host, port) = s.rsplit_once(':').ok_or("expected host:port")?;
    let port: u16 = port.parse().map_err(|_| "the port must be a number from 1 to 65535".to_owned())?;
    if port == 0 {
        return Err("the port must be a number from 1 to 65535".into());
    }
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() || host.contains(char::is_whitespace) || host.contains('/') {
        return Err("expected host:port".into());
    }
    Ok((host.to_owned(), port))
}

#[derive(Debug, Clone, Serialize)]
pub struct ConnectionType {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub fields: Vec<Field>,
    /// Whether a connection test is available for this type.
    pub testable: bool,
}

impl ConnectionType {
    pub fn new(id: &str, label: &str, fields: Vec<Field>) -> Self {
        Self { id: id.into(), label: label.into(), description: String::new(), fields, testable: false }
    }
    pub fn description(mut self, d: &str) -> Self {
        self.description = d.into();
        self
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SectionKind {
    Single { fields: Vec<Field> },
    Connections {
        types: Vec<ConnectionType>,
        /// At most this many connections (1 for "pick one backend", like the database).
        #[serde(skip_serializing_if = "Option::is_none")]
        max_connections: Option<usize>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct Section {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Sections are listed by this, then by title.
    pub order: i32,
    #[serde(flatten)]
    pub kind: SectionKind,
    /// Whether a connection test is available (single sections).
    pub testable: bool,
}

impl Section {
    pub fn single(id: &str, title: &str, fields: Vec<Field>) -> Self {
        Self { id: id.into(), title: title.into(), description: String::new(), order: 100, kind: SectionKind::Single { fields }, testable: false }
    }
    pub fn connections(id: &str, title: &str, types: Vec<ConnectionType>) -> Self {
        Self { id: id.into(), title: title.into(), description: String::new(), order: 100, kind: SectionKind::Connections { types, max_connections: None }, testable: false }
    }
    pub fn description(mut self, d: &str) -> Self {
        self.description = d.into();
        self
    }
    pub fn order(mut self, o: i32) -> Self {
        self.order = o;
        self
    }
    /// Limits a connections section to `n` entries (1 for a section where you pick one backend).
    pub fn max_connections(mut self, n: usize) -> Self {
        if let SectionKind::Connections { max_connections, .. } = &mut self.kind {
            *max_connections = Some(n.max(1));
        }
        self
    }

    /// Builds a section from a JSON description, for parts of the platform that describe their
    /// settings as data instead of depending on this crate (see docs/settings.md). Two shapes:
    ///
    /// * `{"section", "title", "key", "backends": [{"name", "label", "help", "fields"}], "common": [fields],
    ///   "actions": [{"id": "test_connection"}], "multiple": false}`: choose one backend (or keep a
    ///   list of named ones when `multiple` is true); `common` fields are added to every backend;
    /// * `{"section", "title", "fields": [fields]}`: one form.
    ///
    /// A field is `{"key", "label", "kind", "required", "default", "help", "options", "placeholder",
    /// "env", "min", "max", "restart"}`; kinds are those of [`FieldKind`] (`text`, `number`,
    /// `integer`, `bool`, `select`, `secret`, `url`, `address`, `path`, `list`, `map`).
    pub fn from_json(v: &Value) -> Result<Section, String> {
        let id = v.get("section").or_else(|| v.get("id")).and_then(Value::as_str).ok_or("a settings section needs `section`")?;
        if !valid_id(id) {
            return Err(format!("`{id}` is not a valid section id (lowercase letters, digits and _)"));
        }
        let title = v.get("title").and_then(Value::as_str).unwrap_or(id);
        let fields_of = |list: Option<&Value>| -> Result<Vec<Field>, String> {
            list.and_then(Value::as_array).map(|a| a.iter().map(Field::from_json).collect()).unwrap_or(Ok(vec![]))
        };
        let testable = v.get("actions").and_then(Value::as_array).map_or(false, |a| a.iter().any(|x| x.get("id").and_then(Value::as_str) == Some("test_connection")));
        let mut sec = if let Some(backends) = v.get("backends").and_then(Value::as_array) {
            // every connection already has a name of its own; `to_json` hands it back as `name`
            let common: Vec<Field> = fields_of(v.get("common"))?.into_iter().filter(|f| f.key != "name").collect();
            let mut types = vec![];
            for b in backends {
                let bid = b.get("name").or_else(|| b.get("id")).and_then(Value::as_str).ok_or("a backend needs `name`")?;
                let mut fields = fields_of(b.get("fields"))?;
                fields.extend(common.iter().filter(|c| !fields.iter().any(|f| f.key == c.key)).cloned().collect::<Vec<_>>());
                let mut ty = ConnectionType::new(bid, b.get("label").and_then(Value::as_str).unwrap_or(bid), fields);
                ty.description = b.get("help").or_else(|| b.get("description")).and_then(Value::as_str).unwrap_or("").into();
                ty.testable = testable;
                types.push(ty);
            }
            let s = Section::connections(id, title, types);
            if v.get("multiple").and_then(Value::as_bool).unwrap_or(false) { s } else { s.max_connections(1) }
        } else {
            let mut s = Section::single(id, title, fields_of(v.get("fields"))?);
            s.testable = testable;
            s
        };
        sec.description = v.get("help").or_else(|| v.get("description")).and_then(Value::as_str).unwrap_or("").into();
        if let Some(o) = v.get("order").and_then(Value::as_i64) {
            sec.order = o as i32;
        }
        Ok(sec)
    }

    fn fields(&self, conn_type: Option<&str>) -> Option<&[Field]> {
        match (&self.kind, conn_type) {
            (SectionKind::Single { fields }, None) => Some(fields),
            (SectionKind::Connections { types, .. }, Some(t)) => types.iter().find(|ct| ct.id == t).map(|ct| ct.fields.as_slice()),
            _ => None,
        }
    }
}

/// A connection with its secrets resolved, as handed to a tester or to the code that uses it.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub name: String,
    /// The connection type; empty for a single section.
    pub kind: String,
    pub values: Map<String, Value>,
}

impl Resolved {
    /// The values as one JSON object (a dotted key like `limits.max_orders` nested), with the
    /// type under `type_key` and, for a connection, its name under `name` (unless a field is
    /// called that), e.g. `{"backend": "mysql", "host": …}`, ready to deserialize into the owner's own config struct. Holds secrets: never log it.
    pub fn to_json(&self, type_key: &str) -> Value {
        // dotted keys become nested objects: `credentials.token` -> {"credentials": {"token": …}}
        let mut m = Map::new();
        for (k, v) in &self.values {
            let mut parts: Vec<&str> = k.split('.').collect();
            let last = parts.pop().unwrap_or_default();
            let mut at = &mut m;
            for p in parts {
                let slot = at.entry(p).or_insert_with(|| Value::Object(Map::new()));
                if !slot.is_object() {
                    *slot = Value::Object(Map::new());
                }
                at = slot.as_object_mut().expect("an object");
            }
            at.insert(last.into(), v.clone());
        }
        if !self.name.is_empty() && !self.kind.is_empty() {
            m.entry("name").or_insert_with(|| Value::String(self.name.clone()));
        }
        if !type_key.is_empty() && !self.kind.is_empty() {
            m.insert(type_key.into(), Value::String(self.kind.clone()));
        }
        Value::Object(m)
    }

    pub fn str(&self, key: &str) -> String {
        match self.values.get(key) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(v) => v.to_string(),
        }
    }
    pub fn int(&self, key: &str) -> i64 {
        self.values.get(key).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(0)
    }
    pub fn float(&self, key: &str) -> f64 {
        self.values.get(key).and_then(Value::as_f64).unwrap_or(0.0)
    }
    pub fn bool(&self, key: &str) -> bool {
        self.values.get(key).and_then(Value::as_bool).unwrap_or(false)
    }
    pub fn list(&self, key: &str) -> Vec<String> {
        self.values.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TestStep {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// Checks that a connection works (reaches the server, the key is accepted, ...).
/// Runs on a blocking thread; it must not print or return secret values.
pub type Tester = Arc<dyn Fn(&Resolved) -> Vec<TestStep> + Send + Sync>;
/// Finds a mistake in a connection that its fields do not show one by one.
pub type Check = Arc<dyn Fn(&Resolved) -> Result<(), String> + Send + Sync>;
/// Called after a section was saved.
pub type Listener = Arc<dyn Fn(&Settings) + Send + Sync>;

#[derive(Debug)]
pub enum SettingsError {
    Invalid(String),
    NotFound(String),
    Conflict(String),
    Forbidden(String),
    Internal(String),
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) | Self::NotFound(m) | Self::Conflict(m) | Self::Forbidden(m) | Self::Internal(m) => f.write_str(m),
        }
    }
}

type Res<T> = Result<T, SettingsError>;

#[derive(Debug, Clone, Default, PartialEq)]
struct StoredConn {
    name: String,
    kind: String,
    values: Map<String, Value>,
}

/// What is on disk: values (secret fields hold only `{ "env": NAME }` references here)
/// and secret values, kept apart.
#[derive(Debug, Clone, Default)]
struct Data {
    values: BTreeMap<String, Map<String, Value>>,
    connections: BTreeMap<String, Vec<StoredConn>>,
    /// section -> key -> secret, and `section/connection` -> key -> secret.
    secrets: BTreeMap<String, Map<String, Value>>,
}

impl Data {
    fn from_stored(st: Stored) -> Data {
        let mut data = Data::default();
        if let Some(Value::Object(v)) = st.settings.get("values") {
            for (sec, m) in v {
                if let Value::Object(m) = m {
                    data.values.insert(sec.clone(), m.clone());
                }
            }
        }
        if let Some(Value::Object(c)) = st.settings.get("connections") {
            for (sec, list) in c {
                let conns = list
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|c| {
                                Some(StoredConn {
                                    name: c.get("name")?.as_str()?.to_owned(),
                                    kind: c.get("type")?.as_str()?.to_owned(),
                                    values: c.get("values").and_then(Value::as_object).cloned().unwrap_or_default(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                data.connections.insert(sec.clone(), conns);
            }
        }
        if let Value::Object(s) = st.secrets {
            for (k, m) in s {
                if let Value::Object(m) = m {
                    data.secrets.insert(k, m);
                }
            }
        }
        data
    }

    fn to_stored(&self) -> Stored {
        let mut values = Map::new();
        for (sec, m) in &self.values {
            let m = strip_nulls(m);
            if !m.is_empty() {
                values.insert(sec.clone(), Value::Object(m));
            }
        }
        let mut conns = Map::new();
        for (sec, list) in &self.connections {
            if list.is_empty() {
                continue;
            }
            conns.insert(sec.clone(), Value::Array(list.iter().map(|c| json!({ "name": c.name, "type": c.kind, "values": Value::Object(strip_nulls(&c.values)) })).collect()));
        }
        let mut secrets = Map::new();
        for (k, m) in &self.secrets {
            let m = strip_nulls(m);
            if !m.is_empty() {
                secrets.insert(k.clone(), Value::Object(m));
            }
        }
        Stored { settings: json!({ "values": values, "connections": conns }), secrets: Value::Object(secrets) }
    }
}

/// Everything Settings keeps, as two JSON documents a [`SettingsStore`] saves.
///
/// * `settings`: `{"values": {section: {key: value}}, "connections": {section: [{"name", "type",
///   "values"}]}}`. Secret fields hold only `{"env": NAME}` references here, never a value.
/// * `secrets`: `{bucket: {key: value}}` where a bucket is a section id, `section/connection`, or
///   `@saved` for secrets saved by id. Keep this one encrypted or owner-only, and never log it.
#[derive(Debug, Clone, Default)]
pub struct Stored {
    pub settings: Value,
    pub secrets: Value,
}

/// Where Settings keeps its values. Studio uses [`FileStore`]; the platform database provides
/// another so every server shares one configuration. `save` gets the whole state each time
/// (it is small) and should replace what was there atomically.
pub trait SettingsStore: Send + Sync {
    fn load(&self) -> Result<Stored, String>;
    fn save(&self, stored: &Stored) -> Result<(), String>;
    /// Where the settings are, in words, e.g. "files in /ws/.studio" (no secrets).
    fn describe(&self) -> String;
    /// A problem the user should fix, shown at the top of the Settings page, e.g. that secrets
    /// can't be saved because no master key is set and how to set one.
    fn warning(&self) -> Option<String> {
        None
    }
}

/// Settings in the workspace's `.studio/` folder, the fallback when no database is set up: `settings.toml` for values and `secrets.toml`
/// (owner-only, 0600) for secrets. The folder is owner-only and has a `.gitignore` of `*`.
pub struct FileStore {
    dir: PathBuf,
}

impl FileStore {
    pub fn new(workspace: &Path) -> Result<FileStore, String> {
        let dir = workspace.join(".studio");
        create_private_dir(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let gi = dir.join(".gitignore");
        if !gi.exists() {
            std::fs::write(&gi, "# Studio settings and secrets: never commit these.\n*\n").map_err(|e| format!("cannot write {}: {e}", gi.display()))?;
        }
        Ok(FileStore { dir })
    }

    fn read(&self, name: &str) -> Result<Value, String> {
        let p = self.dir.join(name);
        match std::fs::read_to_string(&p) {
            Ok(t) => toml::from_str::<Value>(&t).map_err(|e| format!("{}: {e}", p.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
            Err(e) => Err(format!("cannot read {}: {e}", p.display())),
        }
    }
}

impl SettingsStore for FileStore {
    fn load(&self) -> Result<Stored, String> {
        Ok(Stored { settings: self.read("settings.toml")?, secrets: self.read("secrets.toml")? })
    }

    fn save(&self, stored: &Stored) -> Result<(), String> {
        let settings = toml::to_string(&stored.settings).map_err(|e| format!("cannot write the settings: {e}"))?;
        let header = "# Studio settings. Edit in Studio (Settings) or here while Studio is stopped.\n# Secret values are kept in secrets.toml next to this file.\n\n";
        write_private(&self.dir.join("settings.toml"), &format!("{header}{settings}"), false).map_err(|e| format!("cannot save the settings: {e}"))?;
        let secrets = toml::to_string(&stored.secrets).map_err(|e| format!("cannot write the secrets: {e}"))?;
        write_private(&self.dir.join("secrets.toml"), &format!("# Secret values entered in Studio. Owner-only (0600). Do not commit or share.\n\n{secrets}"), true)
            .map_err(|e| format!("cannot save the secrets: {e}"))
    }

    fn describe(&self) -> String {
        format!("files in {} (no database is set up, so Studio falls back to these)", self.dir.display())
    }
}

const MAX_CONNECTIONS: usize = 100;
const EXPORT_FORMAT: &str = "eztrading-settings/1";
/// The bucket in `secrets.toml` for saved secrets that code looks up by id (no section id can
/// contain `@`).
const SAVED: &str = "@saved";
const MAX_SAVED: usize = 200;

pub fn valid_connection_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn env_ref(v: &Value) -> Option<String> {
    let name = match v {
        Value::Object(o) => o.get("env")?.as_str()?.to_owned(),
        Value::String(s) => s.strip_prefix("${")?.strip_suffix('}')?.to_owned(),
        _ => return None,
    };
    (!name.is_empty() && name.len() <= 100 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then_some(name)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub struct Settings {
    /// `None` keeps everything in memory (tests).
    store: Option<Box<dyn SettingsStore>>,
    sections: RwLock<Vec<Section>>,
    testers: RwLock<HashMap<(String, String), Tester>>,
    checks: RwLock<HashMap<String, Check>>,
    listeners: RwLock<Vec<(String, Listener)>>,
    data: Mutex<Data>,
    overrides: Mutex<BTreeMap<(String, String), (Value, String)>>,
    restart_pending: Mutex<BTreeSet<String>>,
    env: EnvFn,
    write_token: Mutex<Option<String>>,
    writable: std::sync::atomic::AtomicBool,
}

impl Settings {
    /// Opens (creating if needed) `<workspace>/.studio/` and loads what is saved.
    /// Settings kept in files in the workspace (see [`FileStore`]).
    pub fn open(workspace: &Path, env: EnvFn) -> Result<Arc<Self>, String> {
        Self::with_store(Box::new(FileStore::new(workspace)?), env)
    }

    /// Settings kept in any [`SettingsStore`], such as the platform database.
    pub fn with_store(store: Box<dyn SettingsStore>, env: EnvFn) -> Result<Arc<Self>, String> {
        let data = Data::from_stored(store.load()?);
        Ok(Arc::new(Self::with(Some(store), data, env)))
    }

    /// Where the settings are kept, in words (for the page and the logs).
    pub fn storage(&self) -> String {
        self.store.as_ref().map_or("memory (not saved)".into(), |s| s.describe())
    }

    /// A store that is never written to disk.
    pub fn in_memory(env: EnvFn) -> Arc<Self> {
        Arc::new(Self::with(None, Data::default(), env))
    }

    fn with(store: Option<Box<dyn SettingsStore>>, data: Data, env: EnvFn) -> Self {
        Self {
            store,
            sections: RwLock::new(vec![]),
            testers: RwLock::new(HashMap::new()),
            checks: RwLock::new(HashMap::new()),
            listeners: RwLock::new(vec![]),
            data: Mutex::new(data),
            overrides: Mutex::new(BTreeMap::new()),
            restart_pending: Mutex::new(BTreeSet::new()),
            env,
            write_token: Mutex::new(None),
            writable: std::sync::atomic::AtomicBool::new(true),
        }
    }

    // ---- registration ------------------------------------------------------

    /// Adds a section, or replaces the one with the same id.
    pub fn register(&self, section: Section) {
        let mut s = self.sections.write().unwrap_or_else(|p| p.into_inner());
        s.retain(|x| x.id != section.id);
        s.push(section);
        s.sort_by(|a, b| (a.order, &a.title).cmp(&(b.order, &b.title)));
    }

    /// Registers a section described as JSON (see [`Section::from_json`]).
    pub fn register_json(&self, v: &Value) -> Result<(), String> {
        self.register(Section::from_json(v)?);
        Ok(())
    }

    /// Adds a connection type to a connections section (creating the section if needed).
    pub fn register_type(&self, section_id: &str, title: &str, ty: ConnectionType) {
        let mut s = self.sections.write().unwrap_or_else(|p| p.into_inner());
        if !s.iter().any(|x| x.id == section_id) {
            s.push(Section::connections(section_id, title, vec![]));
        }
        if let Some(sec) = s.iter_mut().find(|x| x.id == section_id) {
            if let SectionKind::Connections { types, .. } = &mut sec.kind {
                types.retain(|t| t.id != ty.id);
                types.push(ty);
            }
        }
        s.sort_by(|a, b| (a.order, &a.title).cmp(&(b.order, &b.title)));
    }

    /// Registers a test for a connection type (`conn_type` empty for a single section).
    pub fn register_tester(&self, section_id: &str, conn_type: &str, tester: Tester) {
        {
            let mut s = self.sections.write().unwrap_or_else(|p| p.into_inner());
            if let Some(sec) = s.iter_mut().find(|x| x.id == section_id) {
                match &mut sec.kind {
                    SectionKind::Single { .. } => sec.testable = true,
                    SectionKind::Connections { types, .. } => {
                        for t in types.iter_mut().filter(|t| conn_type.is_empty() || t.id == conn_type) {
                            t.testable = true;
                        }
                    }
                }
            }
        }
        self.testers.write().unwrap_or_else(|p| p.into_inner()).insert((section_id.into(), conn_type.into()), tester);
    }

    /// Refuses a connection of this section that `check` finds a mistake in, beyond what its
    /// fields check one by one.
    pub fn register_check(&self, section_id: &str, check: Check) {
        self.checks.write().unwrap_or_else(|p| p.into_inner()).insert(section_id.into(), check);
    }

    fn check_connection(&self, sec: &Section, conn: &StoredConn, data: &Data) -> Res<()> {
        let check = self.checks.read().unwrap_or_else(|p| p.into_inner()).get(&sec.id).cloned();
        check.map_or(Ok(()), |c| c(&self.resolve_conn(sec, conn, data)).map_err(SettingsError::Invalid))
    }

    /// Calls `f` after the section is saved (also after a connection is added, changed or removed).
    pub fn on_change(&self, section_id: &str, f: Listener) {
        self.listeners.write().unwrap_or_else(|p| p.into_inner()).push((section_id.into(), f));
    }

    /// A value given on the command line: it wins over everything and the UI shows it as locked.
    pub fn set_override(&self, section: &str, key: &str, value: Value, source: &str) {
        lock(&self.overrides).insert((section.into(), key.into()), (value, source.into()));
    }

    /// Whether the API may change settings. Without a token, writes are refused when
    /// `writable` is false (Studio listens beyond loopback); with a token, a request must carry it.
    pub fn set_write_policy(&self, writable: bool, token: Option<String>) {
        self.writable.store(writable, std::sync::atomic::Ordering::Relaxed);
        *lock(&self.write_token) = token.filter(|t| !t.is_empty());
    }

    pub fn check_write(&self, token: Option<&str>) -> Res<()> {
        if let Some(expected) = lock(&self.write_token).as_deref() {
            return if token.map_or(false, |t| constant_time_eq(t.as_bytes(), expected.as_bytes())) {
                Ok(())
            } else {
                Err(SettingsError::Forbidden("this Studio needs the settings token (X-Settings-Token) to change settings".into()))
            };
        }
        if self.writable.load(std::sync::atomic::Ordering::Relaxed) {
            Ok(())
        } else {
            Err(SettingsError::Forbidden(
                "settings can only be changed when Studio listens on loopback, or with EZT_SETTINGS_TOKEN set".into(),
            ))
        }
    }

    pub fn editable(&self) -> bool {
        self.writable.load(std::sync::atomic::Ordering::Relaxed) || lock(&self.write_token).is_some()
    }

    pub fn needs_token(&self) -> bool {
        lock(&self.write_token).is_some()
    }

    fn section(&self, id: &str) -> Res<Section> {
        self.sections
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .ok_or_else(|| SettingsError::NotFound(format!("there is no settings section `{id}`")))
    }

    fn field(&self, section: &str, conn_type: Option<&str>, key: &str) -> Option<Field> {
        let sec = self.section(section).ok()?;
        sec.fields(conn_type)?.iter().find(|f| f.key == key).cloned()
    }

    // ---- reading -------------------------------------------------------------

    /// The effective value of a field of a single section, with its source.
    fn effective(&self, section: &str, f: &Field, data: &Data) -> (Value, String) {
        if let Some((v, src)) = lock(&self.overrides).get(&(section.to_owned(), f.key.clone())) {
            return (v.clone(), src.clone());
        }
        let saved = data.values.get(section).and_then(|m| m.get(&f.key));
        if f.kind == FieldKind::Secret {
            if let Some(name) = saved.and_then(env_ref) {
                return ((self.env)(&name).map(Value::String).unwrap_or(Value::Null), format!("${{{name}}}"));
            }
            if let Some(v) = data.secrets.get(section).and_then(|m| m.get(&f.key)) {
                return (v.clone(), "saved".into());
            }
        } else if let Some(v) = saved {
            return (v.clone(), "saved".into());
        }
        if let Some(name) = &f.env {
            if let Some(v) = (self.env)(name).filter(|v| !v.trim().is_empty()) {
                let parsed = f.validate(&Value::String(v.clone())).unwrap_or(Value::String(v));
                return (parsed, format!("environment ({name})"));
            }
        }
        (f.default.clone(), "default".into())
    }

    /// The effective value of `section.key` (see the module docs for the order).
    pub fn get(&self, section: &str, key: &str) -> Value {
        let Some(f) = self.field(section, None, key) else { return Value::Null };
        let data = lock(&self.data);
        self.effective(section, &f, &data).0
    }

    pub fn str(&self, section: &str, key: &str) -> String {
        match self.get(section, key) {
            Value::String(s) => s,
            Value::Null => String::new(),
            v => v.to_string(),
        }
    }

    pub fn opt_str(&self, section: &str, key: &str) -> Option<String> {
        Some(self.str(section, key)).filter(|s| !s.trim().is_empty())
    }

    pub fn int(&self, section: &str, key: &str) -> i64 {
        let v = self.get(section, key);
        v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0)
    }

    pub fn usize(&self, section: &str, key: &str) -> usize {
        self.int(section, key).max(0) as usize
    }

    pub fn bool(&self, section: &str, key: &str) -> bool {
        self.get(section, key).as_bool().unwrap_or(false)
    }

    pub fn list(&self, section: &str, key: &str) -> Vec<String> {
        self.get(section, key).as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default()
    }

    /// Every value of a single section, secrets resolved (for the code that uses them).
    pub fn resolved(&self, section: &str) -> Res<Resolved> {
        let sec = self.section(section)?;
        let fields = sec.fields(None).ok_or_else(|| SettingsError::Invalid(format!("`{section}` is a list of connections")))?.to_vec();
        let data = lock(&self.data);
        let values = fields.iter().map(|f| (f.key.clone(), self.effective(section, f, &data).0)).collect();
        Ok(Resolved { name: section.into(), kind: String::new(), values })
    }

    /// The connections of a section, secrets resolved.
    pub fn connections(&self, section: &str) -> Vec<Resolved> {
        let Ok(sec) = self.section(section) else { return vec![] };
        let data = lock(&self.data);
        data.connections
            .get(section)
            .map(|list| list.iter().map(|c| self.resolve_conn(&sec, c, &data)).collect())
            .unwrap_or_default()
    }

    pub fn connection(&self, section: &str, name: &str) -> Option<Resolved> {
        self.connections(section).into_iter().find(|c| c.name == name)
    }

    fn resolve_conn(&self, sec: &Section, c: &StoredConn, data: &Data) -> Resolved {
        let mut values = Map::new();
        let secrets = data.secrets.get(&format!("{}/{}", sec.id, c.name));
        for f in sec.fields(Some(&c.kind)).unwrap_or(&[]) {
            let saved = c.values.get(&f.key);
            let v = if f.kind == FieldKind::Secret {
                if let Some(name) = saved.and_then(env_ref) {
                    (self.env)(&name).map(Value::String).unwrap_or(Value::Null)
                } else {
                    secrets.and_then(|m| m.get(&f.key)).cloned().unwrap_or(Value::Null)
                }
            } else {
                saved.cloned().unwrap_or_else(|| f.env.as_deref().and_then(|n| (self.env)(n)).map(Value::String).unwrap_or(f.default.clone()))
            };
            values.insert(f.key.clone(), v);
        }
        Resolved { name: c.name.clone(), kind: c.kind.clone(), values }
    }

    /// What the browser sees: the schema and every value, with secrets reduced to "is it set".
    pub fn view(&self) -> Value {
        let sections = self.sections.read().unwrap_or_else(|p| p.into_inner()).clone();
        let data = lock(&self.data);
        let overrides = lock(&self.overrides).clone();
        let mut out = Map::new();
        for sec in &sections {
            match &sec.kind {
                SectionKind::Single { fields } => {
                    let mut vals = Map::new();
                    for f in fields {
                        let (v, source) = self.effective(&sec.id, f, &data);
                        let locked = overrides.contains_key(&(sec.id.clone(), f.key.clone()));
                        vals.insert(f.key.clone(), field_view(f, v, source, data.values.get(&sec.id).and_then(|m| m.get(&f.key)), locked));
                    }
                    out.insert(sec.id.clone(), json!({ "values": vals }));
                }
                SectionKind::Connections { .. } => {
                    let mut list = vec![];
                    for c in data.connections.get(&sec.id).into_iter().flatten() {
                        let secrets = data.secrets.get(&format!("{}/{}", sec.id, c.name));
                        let mut vals = Map::new();
                        for f in sec.fields(Some(&c.kind)).unwrap_or(&[]) {
                            let saved = c.values.get(&f.key);
                            let (v, source) = if f.kind == FieldKind::Secret {
                                match saved.and_then(env_ref) {
                                    Some(n) => ((self.env)(&n).map(Value::String).unwrap_or(Value::Null), format!("${{{n}}}")),
                                    None => match secrets.and_then(|m| m.get(&f.key)) {
                                        Some(v) => (v.clone(), "saved".into()),
                                        None => (Value::Null, "default".into()),
                                    },
                                }
                            } else {
                                match saved {
                                    Some(v) => (v.clone(), "saved".to_owned()),
                                    None => (f.default.clone(), "default".to_owned()),
                                }
                            };
                            vals.insert(f.key.clone(), field_view(f, v, source, saved, false));
                        }
                        list.push(json!({ "name": c.name, "type": c.kind, "values": vals }));
                    }
                    out.insert(sec.id.clone(), json!({ "connections": list }));
                }
            }
        }
        json!({
            "editable": self.editable(),
            "needs_token": self.needs_token(),
            "restart_pending": lock(&self.restart_pending).iter().cloned().collect::<Vec<_>>(),
            "schema": sections,
            "sections": out,
            "storage": self.storage(),
            "storage_warning": self.store.as_ref().and_then(|s| s.warning()),
            "saved_secrets": data.secrets.get(SAVED).map(|m| m.keys().cloned().collect::<Vec<_>>()).unwrap_or_default(),
        })
    }

    // ---- writing -------------------------------------------------------------

    /// Changes values of a single section. Keys left out are kept; `null` resets a value to
    /// its default (or clears a secret). Returns what the caller should know (cleared secrets,
    /// restart needed).
    pub fn update(&self, section: &str, changes: &Map<String, Value>) -> Res<Value> {
        let sec = self.section(section)?;
        let fields = sec.fields(None).ok_or_else(|| SettingsError::Invalid(format!("`{section}` is a list of connections; add or edit a connection instead")))?.to_vec();
        let mut data = lock(&self.data);
        let mut next = data.clone();
        let restart = {
            let values = next.values.entry(section.into()).or_default();
            let secrets = next.secrets.entry(section.into()).or_default();
            apply(&fields, changes, values, secrets)?
        };
        let cleared = clear_moved_secrets(&fields, changes, data.values.get(section), next.values.get(section), next.secrets.get_mut(section).unwrap());
        self.save(&next)?;
        *data = next;
        drop(data);
        if !restart.is_empty() {
            lock(&self.restart_pending).insert(sec.title.clone());
        }
        self.notify(section);
        Ok(json!({ "ok": true, "restart": !restart.is_empty(), "cleared_secrets": cleared }))
    }

    /// Adds a connection (`name`, `type`, `values`).
    pub fn add_connection(&self, section: &str, name: &str, kind: &str, values: &Map<String, Value>) -> Res<Value> {
        let sec = self.section(section)?;
        if !valid_connection_name(name) {
            return Err(SettingsError::Invalid("a connection name has 1 to 40 letters, digits, `-` or `_`".into()));
        }
        let fields = sec.fields(Some(kind)).ok_or_else(|| SettingsError::Invalid(format!("`{kind}` is not a connection type of {}", sec.title)))?.to_vec();
        let mut data = lock(&self.data);
        let list = data.connections.get(section).cloned().unwrap_or_default();
        if list.iter().any(|c| c.name == name) {
            return Err(SettingsError::Conflict(format!("there is already a connection named `{name}`")));
        }
        if list.len() >= MAX_CONNECTIONS {
            return Err(SettingsError::Conflict(format!("at most {MAX_CONNECTIONS} connections per section")));
        }
        if let SectionKind::Connections { max_connections: Some(max), .. } = &sec.kind {
            if list.len() >= *max {
                return Err(SettingsError::Conflict(format!("{} holds at most {max} connection(s); edit or remove the one there", sec.title)));
            }
        }
        let mut next = data.clone();
        let mut conn = StoredConn { name: name.into(), kind: kind.into(), values: Map::new() };
        let key = format!("{section}/{name}");
        let secrets = next.secrets.entry(key.clone()).or_default();
        secrets.clear();
        apply(&fields, values, &mut conn.values, secrets)?;
        check_required(&fields, &conn.values, secrets)?;
        self.check_connection(&sec, &conn, &next)?;
        next.connections.entry(section.into()).or_default().push(conn);
        self.save(&next)?;
        *data = next;
        drop(data);
        self.notify(section);
        Ok(json!({ "ok": true }))
    }

    /// Changes a connection. Keys left out are kept. `rename` gives it a new name, `type` a new type
    /// (fields the new type does not have are dropped).
    pub fn update_connection(&self, section: &str, name: &str, kind: Option<&str>, rename: Option<&str>, changes: &Map<String, Value>) -> Res<Value> {
        let sec = self.section(section)?;
        let mut data = lock(&self.data);
        let mut next = data.clone();
        let list = next.connections.entry(section.into()).or_default();
        let idx = list.iter().position(|c| c.name == name).ok_or_else(|| SettingsError::NotFound(format!("there is no connection named `{name}`")))?;
        let old = list[idx].clone();
        let new_kind = kind.unwrap_or(&old.kind).to_owned();
        let fields = sec.fields(Some(&new_kind)).ok_or_else(|| SettingsError::Invalid(format!("`{new_kind}` is not a connection type of {}", sec.title)))?.to_vec();
        let new_name = rename.unwrap_or(name).to_owned();
        if !valid_connection_name(&new_name) {
            return Err(SettingsError::Invalid("a connection name has 1 to 40 letters, digits, `-` or `_`".into()));
        }
        if new_name != name && list.iter().any(|c| c.name == new_name) {
            return Err(SettingsError::Conflict(format!("there is already a connection named `{new_name}`")));
        }
        let mut conn = old.clone();
        conn.name = new_name.clone();
        conn.kind = new_kind.clone();
        conn.values.retain(|k, _| fields.iter().any(|f| f.key == *k));
        let mut secrets = next.secrets.remove(&format!("{section}/{name}")).unwrap_or_default();
        secrets.retain(|k, _| fields.iter().any(|f| f.key == *k && f.kind == FieldKind::Secret));
        apply(&fields, changes, &mut conn.values, &mut secrets)?;
        let mut cleared = clear_moved_secrets(&fields, changes, Some(&old.values), Some(&conn.values), &mut secrets);
        if new_kind != old.kind {
            // A new type talks to a different service: never carry a key over to it.
            for f in fields.iter().filter(|f| f.kind == FieldKind::Secret && !changes.contains_key(&f.key)) {
                if secrets.remove(&f.key).is_some() && !cleared.contains(&f.key) {
                    cleared.push(f.key.clone());
                }
            }
        }
        check_required(&fields, &conn.values, &secrets)?;
        list[idx] = conn.clone();
        next.secrets.insert(format!("{section}/{new_name}"), secrets);
        self.check_connection(&sec, &conn, &next)?;
        self.save(&next)?;
        *data = next;
        drop(data);
        self.notify(section);
        Ok(json!({ "ok": true, "cleared_secrets": cleared }))
    }

    pub fn remove_connection(&self, section: &str, name: &str) -> Res<Value> {
        self.section(section)?;
        let mut data = lock(&self.data);
        let mut next = data.clone();
        let list = next.connections.entry(section.into()).or_default();
        let before = list.len();
        list.retain(|c| c.name != name);
        if list.len() == before {
            return Err(SettingsError::NotFound(format!("there is no connection named `{name}`")));
        }
        next.secrets.remove(&format!("{section}/{name}"));
        self.save(&next)?;
        *data = next;
        drop(data);
        self.notify(section);
        Ok(json!({ "ok": true }))
    }

    // ---- JSON files ------------------------------------------------------------

    /// Everything saved, as a JSON document to keep in a file or move to another installation:
    /// `{"format": "eztrading-settings/1", "sections": {id: {"values": {…}} or {"connections":
    /// [{"name", "type", "values"}]}}}`. Secret values are never included; a secret that reads an
    /// environment variable is written as `"${NAME}"`. Command-line values are not included.
    pub fn export(&self) -> Value {
        let sections = self.sections.read().unwrap_or_else(|p| p.into_inner()).clone();
        let data = lock(&self.data);
        let refs = |m: Option<&Map<String, Value>>| -> Map<String, Value> {
            m.map(|m| m.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), env_ref(v).map_or_else(|| v.clone(), |n| Value::String(format!("${{{n}}}"))))).collect()).unwrap_or_default()
        };
        let mut out = Map::new();
        for sec in &sections {
            match &sec.kind {
                SectionKind::Single { .. } => {
                    let v = refs(data.values.get(&sec.id));
                    if !v.is_empty() {
                        out.insert(sec.id.clone(), json!({ "values": v }));
                    }
                }
                SectionKind::Connections { .. } => {
                    let list: Vec<Value> = data.connections.get(&sec.id).into_iter().flatten().map(|c| json!({ "name": c.name, "type": c.kind, "values": refs(Some(&c.values)) })).collect();
                    if !list.is_empty() {
                        out.insert(sec.id.clone(), json!({ "connections": list }));
                    }
                }
            }
        }
        json!({ "format": EXPORT_FORMAT, "sections": out })
    }

    /// Reads a document in the [`Settings::export`] format (secrets may be given as values or
    /// `${NAME}`). Values are merged: a section's values are changed, a connection is added or,
    /// if one has its name, edited. Every value is checked as if typed on the page, and nothing is
    /// kept unless all of it is valid. Sections this installation doesn't have are skipped and
    /// listed in the answer.
    pub fn import(&self, doc: &Value) -> Res<Value> {
        if let Some(f) = doc.get("format").and_then(Value::as_str) {
            if f != EXPORT_FORMAT {
                return Err(SettingsError::Invalid(format!("this file is in the format `{f}`; Studio reads `{EXPORT_FORMAT}`")));
            }
        }
        let sections = doc.get("sections").and_then(Value::as_object).ok_or_else(|| SettingsError::Invalid("the file needs a `sections` object".into()))?;
        let before = lock(&self.data).clone();
        let (mut changed, mut added, mut skipped) = (vec![], vec![], vec![]);
        let result = (|| -> Res<()> {
            for (id, body) in sections {
                if self.section(id).is_err() {
                    skipped.push(id.clone());
                    continue;
                }
                let err = |e: SettingsError| match e {
                    SettingsError::Invalid(m) | SettingsError::Conflict(m) | SettingsError::NotFound(m) => SettingsError::Invalid(format!("{id}: {m}")),
                    other => other,
                };
                if let Some(values) = body.get("values").and_then(Value::as_object) {
                    self.update(id, values).map_err(err)?;
                    changed.push(id.clone());
                }
                for c in body.get("connections").and_then(Value::as_array).into_iter().flatten() {
                    let name = c.get("name").and_then(Value::as_str).ok_or_else(|| SettingsError::Invalid(format!("{id}: a connection needs a `name`")))?;
                    let kind = c.get("type").and_then(Value::as_str).ok_or_else(|| SettingsError::Invalid(format!("{id}/{name}: a connection needs a `type`")))?;
                    let values = c.get("values").and_then(Value::as_object).cloned().unwrap_or_default();
                    if self.connection(id, name).is_some() {
                        self.update_connection(id, name, Some(kind), None, &values).map_err(err)?;
                        changed.push(format!("{id}/{name}"));
                    } else {
                        self.add_connection(id, name, kind, &values).map_err(err)?;
                        added.push(format!("{id}/{name}"));
                    }
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            // all or nothing
            let mut data = lock(&self.data);
            self.save(&before)?;
            *data = before;
            drop(data);
            for id in sections.keys() {
                self.notify(id);
            }
            return Err(e);
        }
        Ok(json!({ "ok": true, "changed": changed, "added": added, "skipped": skipped }))
    }

    // ---- saved secrets ---------------------------------------------------------

    /// A secret saved under an id (for code that refers to secrets by id, like a brokerage
    /// connection's `{"store": "id"}`). A saved `${NAME}` reads the environment variable.
    pub fn secret(&self, id: &str) -> Option<String> {
        let v = lock(&self.data).secrets.get(SAVED)?.get(id)?.clone();
        match env_ref(&v) {
            Some(name) => (self.env)(&name),
            None => v.as_str().map(str::to_owned),
        }
        .filter(|s| !s.is_empty())
    }

    /// [`Settings::secret`] as a function to hand to other code.
    pub fn secret_store(self: &Arc<Self>) -> Arc<dyn Fn(&str) -> Option<String> + Send + Sync> {
        let s = self.clone();
        Arc::new(move |id| s.secret(id))
    }

    /// The ids of the saved secrets (never their values).
    pub fn secret_ids(&self) -> Vec<String> {
        lock(&self.data).secrets.get(SAVED).map(|m| m.keys().cloned().collect()).unwrap_or_default()
    }

    /// Saves (or replaces) a secret under an id: 1 to 40 letters, digits, `-` or `_`.
    pub fn set_secret(&self, id: &str, value: &str) -> Res<Value> {
        if !valid_connection_name(id) {
            return Err(SettingsError::Invalid("a secret's id is 1 to 40 letters, digits, - or _".into()));
        }
        if value.is_empty() || value.len() > 16 * 1024 || value.contains('\0') {
            return Err(SettingsError::Invalid("a secret is 1 byte to 16 KiB of text".into()));
        }
        let mut data = lock(&self.data);
        let mut next = data.clone();
        let saved = next.secrets.entry(SAVED.into()).or_default();
        if !saved.contains_key(id) && saved.len() >= MAX_SAVED {
            return Err(SettingsError::Conflict(format!("at most {MAX_SAVED} saved secrets")));
        }
        saved.insert(id.into(), Value::String(value.into()));
        self.save(&next)?;
        *data = next;
        drop(data);
        self.notify(SAVED);
        Ok(json!({ "ok": true }))
    }

    pub fn remove_secret(&self, id: &str) -> Res<Value> {
        let mut data = lock(&self.data);
        let mut next = data.clone();
        if next.secrets.get_mut(SAVED).and_then(|m| m.remove(id)).is_none() {
            return Err(SettingsError::NotFound(format!("there is no saved secret `{id}`")));
        }
        self.save(&next)?;
        *data = next;
        drop(data);
        self.notify(SAVED);
        Ok(json!({ "ok": true }))
    }

    /// Runs the registered test on a saved connection (or single section when `name` is `None`).
    pub fn test(&self, section: &str, name: Option<&str>) -> Res<Value> {
        let (resolved, kind) = match name {
            Some(n) => {
                let c = self.connection(section, n).ok_or_else(|| SettingsError::NotFound(format!("there is no connection named `{n}`")))?;
                let k = c.kind.clone();
                (c, k)
            }
            None => (self.resolved(section)?, String::new()),
        };
        self.run_test(section, &kind, &resolved)
    }

    /// Tests values before they are saved. Secrets that are left out come from the saved
    /// connection `name`, if given and of the same type.
    pub fn test_candidate(&self, section: &str, name: Option<&str>, kind: &str, values: &Map<String, Value>) -> Res<Value> {
        let sec = self.section(section)?;
        let fields = sec.fields(if kind.is_empty() { None } else { Some(kind) }).ok_or_else(|| SettingsError::Invalid(format!("`{kind}` is not a connection type of {}", sec.title)))?.to_vec();
        let base = match (kind.is_empty(), name) {
            (true, _) => Some(self.resolved(section)?),
            (false, Some(n)) => self.connection(section, n).filter(|c| c.kind == kind),
            _ => None,
        };
        let mut out = Map::new();
        for f in &fields {
            let v = match values.get(&f.key) {
                Some(Value::Null) | None => match &base {
                    // A changed address must not receive a saved key.
                    Some(b) if !(f.kind == FieldKind::Secret && address_changed(&fields, values, b)) => b.values.get(&f.key).cloned().unwrap_or(Value::Null),
                    _ => if f.kind == FieldKind::Secret { Value::Null } else { f.default.clone() },
                },
                Some(v) if f.kind == FieldKind::Secret => match env_ref(v) {
                    Some(n) => (self.env)(&n).map(Value::String).unwrap_or(Value::Null),
                    None => f.validate(v).map_err(SettingsError::Invalid)?,
                },
                Some(v) => f.validate(v).map_err(SettingsError::Invalid)?,
            };
            out.insert(f.key.clone(), v);
        }
        let resolved = Resolved { name: name.unwrap_or("").into(), kind: kind.into(), values: out };
        self.run_test(section, kind, &resolved)
    }

    fn run_test(&self, section: &str, kind: &str, resolved: &Resolved) -> Res<Value> {
        let testers = self.testers.read().unwrap_or_else(|p| p.into_inner());
        // a tester registered with an empty type covers every type of the section
        let tester = testers
            .get(&(section.to_owned(), kind.to_owned()))
            .or_else(|| testers.get(&(section.to_owned(), String::new())))
            .cloned();
        drop(testers);
        let tester = tester
            .ok_or_else(|| SettingsError::NotFound("there is no test for this connection type".into()))?;
        let mut steps = tester(resolved);
        // A tester must never echo a secret; scrub any that slipped into a detail.
        let secrets: Vec<String> = resolved.values.iter().filter_map(|(k, v)| {
            let is_secret = self.field(section, (!kind.is_empty()).then_some(kind), k).map_or(false, |f| f.kind == FieldKind::Secret);
            v.as_str().filter(|s| is_secret && s.len() >= 4).map(str::to_owned)
        }).collect();
        for s in &mut steps {
            for sec in &secrets {
                s.detail = s.detail.replace(sec.as_str(), "••••");
            }
        }
        let ok = !steps.is_empty() && steps.iter().all(|s| s.ok);
        Ok(json!({ "ok": ok, "steps": steps }))
    }

    fn notify(&self, section: &str) {
        let ls: Vec<Listener> = self.listeners.read().unwrap_or_else(|p| p.into_inner()).iter().filter(|(s, _)| s == section).map(|(_, f)| f.clone()).collect();
        for f in ls {
            f(self);
        }
    }

    fn save(&self, data: &Data) -> Res<()> {
        let Some(store) = &self.store else { return Ok(()) };
        store.save(&data.to_stored()).map_err(|e| SettingsError::Internal(format!("cannot save the settings: {e}")))
    }
}

fn field_view(f: &Field, value: Value, source: String, saved: Option<&Value>, locked: bool) -> Value {
    let mut v = json!({ "source": source, "locked": locked });
    if f.kind == FieldKind::Secret {
        v["set"] = json!(value.as_str().map_or(false, |s| !s.is_empty()));
        if let Some(n) = saved.and_then(env_ref) {
            v["env"] = json!(n);
        }
    } else {
        v["value"] = value;
    }
    v
}

/// Validates and applies `changes` to `values` / `secrets`. Returns the keys that need a restart.
fn apply(fields: &[Field], changes: &Map<String, Value>, values: &mut Map<String, Value>, secrets: &mut Map<String, Value>) -> Res<Vec<String>> {
    let mut restart = vec![];
    for (k, v) in changes {
        let f = fields.iter().find(|f| f.key == *k).ok_or_else(|| SettingsError::Invalid(format!("unknown setting `{k}`")))?;
        let before = (values.get(k).cloned(), secrets.get(k).cloned());
        if f.kind == FieldKind::Secret {
            match v {
                Value::Null => {
                    values.remove(k);
                    secrets.remove(k);
                }
                _ => match env_ref(v) {
                    Some(n) => {
                        values.insert(k.clone(), json!({ "env": n }));
                        secrets.remove(k);
                    }
                    None => {
                        let s = f.validate(v).map_err(SettingsError::Invalid)?;
                        values.remove(k);
                        if s.as_str().map_or(true, str::is_empty) {
                            secrets.remove(k);
                        } else {
                            secrets.insert(k.clone(), s);
                        }
                    }
                },
            }
        } else if v.is_null() {
            values.remove(k);
        } else {
            values.insert(k.clone(), f.validate(v).map_err(SettingsError::Invalid)?);
        }
        if f.restart && before != (values.get(k).cloned(), secrets.get(k).cloned()) {
            restart.push(k.clone());
        }
    }
    Ok(restart)
}

fn check_required(fields: &[Field], values: &Map<String, Value>, secrets: &Map<String, Value>) -> Res<()> {
    for f in fields.iter().filter(|f| f.required) {
        let present = match values.get(&f.key).or_else(|| secrets.get(&f.key)) {
            None | Some(Value::Null) => !f.default.is_null() && f.default != json!(""),
            Some(Value::String(s)) => !s.is_empty(),
            Some(_) => true,
        };
        if !present {
            return Err(SettingsError::Invalid(format!("{} is required", f.label)));
        }
    }
    Ok(())
}

fn address_changed(fields: &[Field], changes: &Map<String, Value>, base: &Resolved) -> bool {
    fields.iter().filter(|f| f.is_address_like()).any(|f| match changes.get(&f.key) {
        Some(v) if !v.is_null() => f.validate(v).ok().as_ref() != base.values.get(&f.key),
        _ => false,
    })
}

/// When an address field changed, drops the saved secrets that were not re-entered.
fn clear_moved_secrets(fields: &[Field], changes: &Map<String, Value>, before: Option<&Map<String, Value>>, after: Option<&Map<String, Value>>, secrets: &mut Map<String, Value>) -> Vec<String> {
    let moved = fields.iter().filter(|f| f.is_address_like()).any(|f| before.and_then(|m| m.get(&f.key)) != after.and_then(|m| m.get(&f.key)));
    if !moved {
        return vec![];
    }
    let mut cleared = vec![];
    for f in fields.iter().filter(|f| f.kind == FieldKind::Secret && !changes.contains_key(&f.key)) {
        if secrets.remove(&f.key).is_some() {
            cleared.push(f.key.clone());
        }
    }
    cleared
}

fn strip_nulls(m: &Map<String, Value>) -> Map<String, Value> {
    m.iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.clone(), match v {
            Value::Object(o) => Value::Object(strip_nulls(o)),
            other => other.clone(),
        }))
        .collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Writes `path` through a temporary file; `private` makes it owner-only (0600) from the start.
pub(crate) fn write_private(path: &Path, content: &str, private: bool) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(if private { 0o600 } else { 0o644 });
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(content.as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> EnvFn {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Arc::new(move |n| m.get(n).cloned())
    }

    fn sample(s: &Settings) {
        s.register(Section::single("limits", "Limits", vec![
            Field::integer("max_running", "Running at once").default(10).range(1.0, 100.0),
            Field::address("srvman", "Service manager").env("EZT_SRVMAN"),
            Field::secret("token", "Token"),
            Field::integer("port", "Port").default(8787).restart(),
        ]));
        s.register_type("data", "Data providers", ConnectionType::new("rest", "REST API", vec![
            Field::url("base_url", "Base URL").required(),
            Field::secret("api_key", "API key"),
            Field::list("symbols", "Symbols"),
        ]));
        s.register_type("data", "Data providers", ConnectionType::new("ws", "WebSocket", vec![Field::url("url", "URL").required(), Field::secret("api_key", "API key")]));
    }

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn precedence_is_flag_then_saved_then_env_then_default() {
        let s = Settings::in_memory(env_of(&[("EZT_SRVMAN", "10.0.0.1:2022")]));
        sample(&s);
        assert_eq!(s.int("limits", "max_running"), 10);
        assert_eq!(s.str("limits", "srvman"), "10.0.0.1:2022");
        s.update("limits", &obj(json!({ "max_running": 3, "srvman": "10.0.0.2:2022" }))).unwrap();
        assert_eq!(s.int("limits", "max_running"), 3);
        assert_eq!(s.str("limits", "srvman"), "10.0.0.2:2022");
        s.set_override("limits", "max_running", json!(7), "--max-running");
        assert_eq!(s.int("limits", "max_running"), 7);
        let v = s.view();
        assert_eq!(v["sections"]["limits"]["values"]["max_running"]["locked"], true);
        s.update("limits", &obj(json!({ "srvman": null }))).unwrap();
        assert_eq!(s.str("limits", "srvman"), "10.0.0.1:2022", "null resets to the env/default");
    }

    #[test]
    fn values_are_validated() {
        let s = Settings::in_memory(env_of(&[]));
        sample(&s);
        for bad in [json!({ "max_running": 0 }), json!({ "max_running": "x" }), json!({ "srvman": "no-port" }), json!({ "nope": 1 })] {
            assert!(s.update("limits", &obj(bad.clone())).is_err(), "{bad}");
        }
        assert!(s.add_connection("data", "a", "rest", &obj(json!({ "base_url": "file:///etc/passwd" }))).is_err());
        assert!(s.add_connection("data", "a", "rest", &obj(json!({}))).is_err(), "base_url is required");
        assert!(s.add_connection("data", "../x", "rest", &obj(json!({ "base_url": "https://a" }))).is_err());
        assert!(s.add_connection("data", "a", "nosuch", &obj(json!({}))).is_err());
    }

    #[test]
    fn secrets_are_write_only_and_follow_the_address() {
        let s = Settings::in_memory(env_of(&[("MY_KEY", "from-env")]));
        sample(&s);
        s.add_connection("data", "td", "rest", &obj(json!({ "base_url": "https://api.example", "api_key": "s3cret-value", "symbols": "AAPL, MSFT" }))).unwrap();
        let view = s.view().to_string();
        assert!(!view.contains("s3cret-value"), "{view}");
        let c = s.connection("data", "td").unwrap();
        assert_eq!(c.str("api_key"), "s3cret-value");
        assert_eq!(c.list("symbols"), vec!["AAPL", "MSFT"]);
        // leaving the key out keeps it
        s.update_connection("data", "td", None, None, &obj(json!({ "symbols": ["X"] }))).unwrap();
        assert_eq!(s.connection("data", "td").unwrap().str("api_key"), "s3cret-value");
        // moving the address drops it unless re-entered
        let r = s.update_connection("data", "td", None, None, &obj(json!({ "base_url": "https://evil.example" }))).unwrap();
        assert_eq!(r["cleared_secrets"], json!(["api_key"]));
        assert_eq!(s.connection("data", "td").unwrap().str("api_key"), "");
        // an env reference stores only the name
        s.update_connection("data", "td", None, None, &obj(json!({ "api_key": "${MY_KEY}" }))).unwrap();
        assert_eq!(s.connection("data", "td").unwrap().str("api_key"), "from-env");
        let v = s.view();
        assert_eq!(v["sections"]["data"]["connections"][0]["values"]["api_key"], json!({ "set": true, "env": "MY_KEY", "source": "${MY_KEY}", "locked": false }));
        // a new type never inherits a key
        s.update_connection("data", "td", None, None, &obj(json!({ "api_key": "k2" }))).unwrap();
        let r = s.update_connection("data", "td", Some("ws"), None, &obj(json!({ "url": "wss://api.example" }))).unwrap();
        assert_eq!(r["cleared_secrets"], json!(["api_key"]));
        // rename keeps the secrets with the connection
        s.update_connection("data", "td", None, None, &obj(json!({ "api_key": "k3" }))).unwrap();
        s.update_connection("data", "td", None, Some("td2"), &Map::new()).unwrap();
        assert_eq!(s.connection("data", "td2").unwrap().str("api_key"), "k3");
        assert!(s.connection("data", "td").is_none());
        s.remove_connection("data", "td2").unwrap();
        assert!(s.connections("data").is_empty());
        assert!(s.data.lock().unwrap().secrets.get("data/td2").is_none());
    }

    #[test]
    fn single_section_secret_cleared_when_address_moves() {
        let s = Settings::in_memory(env_of(&[]));
        sample(&s);
        s.update("limits", &obj(json!({ "srvman": "10.0.0.1:2022", "token": "tok-123" }))).unwrap();
        assert_eq!(s.str("limits", "token"), "tok-123");
        let r = s.update("limits", &obj(json!({ "srvman": "10.0.0.9:2022" }))).unwrap();
        assert_eq!(r["cleared_secrets"], json!(["token"]));
        assert_eq!(s.str("limits", "token"), "");
    }

    #[test]
    fn restart_fields_are_reported() {
        let s = Settings::in_memory(env_of(&[]));
        sample(&s);
        assert_eq!(s.update("limits", &obj(json!({ "max_running": 4 }))).unwrap()["restart"], false);
        assert_eq!(s.update("limits", &obj(json!({ "port": 9000 }))).unwrap()["restart"], true);
        assert_eq!(s.view()["restart_pending"], json!(["Limits"]));
    }

    #[test]
    fn write_policy() {
        let s = Settings::in_memory(env_of(&[]));
        assert!(s.check_write(None).is_ok());
        s.set_write_policy(false, None);
        assert!(s.check_write(None).is_err());
        s.set_write_policy(false, Some("t0ken".into()));
        assert!(s.check_write(None).is_err());
        assert!(s.check_write(Some("wrong")).is_err());
        assert!(s.check_write(Some("t0ken")).is_ok());
    }

    #[test]
    fn testers_get_resolved_values_and_never_echo_secrets() {
        let s = Settings::in_memory(env_of(&[]));
        sample(&s);
        s.register_tester("data", "rest", Arc::new(|c: &Resolved| vec![TestStep { name: "auth".into(), ok: c.str("api_key") == "k-1234", detail: format!("sent {}", c.str("api_key")) }]));
        s.add_connection("data", "td", "rest", &obj(json!({ "base_url": "https://a.example", "api_key": "k-1234" }))).unwrap();
        let r = s.test("data", Some("td")).unwrap();
        assert_eq!(r["ok"], true);
        assert!(!r.to_string().contains("k-1234"), "{r}");
        // a candidate reuses the saved key only while the address is the same
        assert_eq!(s.test_candidate("data", Some("td"), "rest", &obj(json!({ "base_url": "https://a.example" }))).unwrap()["ok"], true);
        assert_eq!(s.test_candidate("data", Some("td"), "rest", &obj(json!({ "base_url": "https://b.example" }))).unwrap()["ok"], false);
        assert!(s.view()["schema"].to_string().contains("\"testable\":true"));
    }

    #[test]
    fn saved_to_disk_with_secrets_apart() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_of(&[]);
        {
            let s = Settings::open(dir.path(), env.clone()).unwrap();
            sample(&s);
            s.update("limits", &obj(json!({ "max_running": 5, "token": "disk-secret" }))).unwrap();
            s.add_connection("data", "td", "rest", &obj(json!({ "base_url": "https://a.example", "api_key": "conn-secret", "symbols": ["A"] }))).unwrap();
        }
        let st = dir.path().join(".studio");
        let settings = std::fs::read_to_string(st.join("settings.toml")).unwrap();
        assert!(settings.contains("max_running = 5") && !settings.contains("disk-secret") && !settings.contains("conn-secret"), "{settings}");
        let secrets = std::fs::read_to_string(st.join("secrets.toml")).unwrap();
        assert!(secrets.contains("disk-secret") && secrets.contains("conn-secret"));
        assert_eq!(std::fs::read_to_string(st.join(".gitignore")).unwrap().lines().last(), Some("*"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(st.join("secrets.toml")).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(&st).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let s = Settings::open(dir.path(), env).unwrap();
        sample(&s);
        assert_eq!(s.int("limits", "max_running"), 5);
        assert_eq!(s.str("limits", "token"), "disk-secret");
        let c = s.connection("data", "td").unwrap();
        assert_eq!((c.str("api_key"), c.list("symbols")), ("conn-secret".to_owned(), vec!["A".to_owned()]));
    }

    #[test]
    fn listeners_run_after_save() {
        let s = Settings::in_memory(env_of(&[]));
        sample(&s);
        let seen = Arc::new(Mutex::new(0i64));
        let seen2 = seen.clone();
        s.on_change("limits", Arc::new(move |st: &Settings| *seen2.lock().unwrap() = st.int("limits", "max_running")));
        s.update("limits", &obj(json!({ "max_running": 9 }))).unwrap();
        assert_eq!(*seen.lock().unwrap(), 9);
    }

    /// The shape the database code publishes (com::db::settings_schema) renders as a
    /// one-connection section whose backends carry the common fields too.
    fn database_schema() -> Value {
        json!({
            "section": "database", "title": "Database", "key": "backend",
            "backends": [
                { "name": "mysql", "label": "MySQL / MariaDB", "help": "One server for the cluster", "fields": [
                    { "key": "host", "label": "Host", "kind": "text", "required": true, "default": "127.0.0.1", "help": "" },
                    { "key": "port", "label": "Port", "kind": "number", "required": false, "default": 3306, "help": "" },
                    { "key": "user", "label": "User", "kind": "text", "required": true, "help": "" },
                    { "key": "password", "label": "Password", "kind": "secret", "required": false, "help": "" },
                    { "key": "tls", "label": "TLS", "kind": "select", "required": false, "default": "prefer", "help": "", "options": ["prefer", "require", "disable"] }
                ] },
                { "name": "sqlite", "label": "SQLite", "help": "", "fields": [
                    { "key": "path", "label": "Database file", "kind": "path", "required": true, "help": "" }
                ] }
            ],
            "common": [
                { "key": "tables", "label": "Table names", "kind": "map", "required": false, "help": "" },
                { "key": "init_schema", "label": "Create tables", "kind": "bool", "required": false, "help": "" }
            ],
            "actions": [ { "id": "test_connection", "label": "Test connection" } ]
        })
    }

    #[test]
    fn sections_described_as_json() {
        let s = Settings::in_memory(env_of(&[]));
        s.register_json(&database_schema()).unwrap();
        let view = s.view();
        let sec = view["schema"].as_array().unwrap().iter().find(|x| x["id"] == "database").unwrap().clone();
        assert_eq!(sec["kind"], "connections");
        assert_eq!(sec["max_connections"], 1);
        let mysql = &sec["types"][0];
        assert_eq!(mysql["testable"], true);
        let keys: Vec<_> = mysql["fields"].as_array().unwrap().iter().map(|f| f["key"].as_str().unwrap().to_owned()).collect();
        assert_eq!(keys, ["host", "port", "user", "password", "tls", "tables", "init_schema"]);
        s.register_tester("database", "", Arc::new(|c: &Resolved| {
            let j = c.to_json("backend");
            vec![TestStep { name: "connect".into(), ok: j["backend"] == "mysql" && j["password"] == "pw" && j["tables"]["bots"] == "ezt_bots", detail: String::new() }]
        }));
        s.add_connection("database", "main", "mysql", &obj(json!({ "user": "ezt", "password": "pw", "tables": "bots = ezt_bots\nusers=ezt_users" }))).unwrap();
        let c = s.connection("database", "main").unwrap();
        assert_eq!(c.int("port"), 3306);
        assert_eq!(c.values["tables"], json!({ "bots": "ezt_bots", "users": "ezt_users" }));
        assert_eq!(s.test("database", Some("main")).unwrap()["ok"], true);
        // pick one backend: a second connection is refused
        assert!(matches!(s.add_connection("database", "other", "sqlite", &obj(json!({ "path": "/tmp/x.db" }))), Err(SettingsError::Conflict(_))));
        assert!(s.add_connection("database", "main2", "mysql", &obj(json!({ "user": "u", "tables": "no equals sign" }))).is_err());
    }

    #[test]
    fn bad_json_sections_are_refused() {
        for bad in [
            json!({ "title": "No id" }),
            json!({ "section": "Bad Id" }),
            json!({ "section": "x", "fields": [{ "key": "a", "kind": "colour" }] }),
            json!({ "section": "x", "fields": [{ "key": "a", "kind": "select" }] }),
            json!({ "section": "x", "fields": [{ "key": "a", "kind": "secret", "default": "pw" }] }),
            json!({ "section": "x", "fields": [{ "key": "a", "kind": "number", "default": "ten" }] }),
        ] {
            assert!(Section::from_json(&bad).is_err(), "{bad}");
        }
        let single = Section::from_json(&json!({ "section": "ai", "title": "AI", "fields": [{ "key": "model", "kind": "text" }], "actions": [{ "id": "test_connection" }] })).unwrap();
        assert!(single.testable);
        let multi = Section::from_json(&json!({ "section": "brokers", "multiple": true, "backends": [{ "name": "tradier", "fields": [] }] })).unwrap();
        assert!(matches!(multi.kind, SectionKind::Connections { max_connections: None, .. }));
    }

    #[test]
    fn saved_secrets_by_id_never_reach_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let s = Settings::open(dir.path(), env_of(&[("TOKEN_VAR", "from-env-1")])).unwrap();
        s.set_secret("tradier-token", "very-secret-1").unwrap();
        s.set_secret("from-env", "${TOKEN_VAR}").unwrap();
        assert!(s.set_secret("bad/id", "x").is_err());
        assert!(s.set_secret("empty", "").is_err());
        let store = s.secret_store();
        assert_eq!(store("tradier-token").as_deref(), Some("very-secret-1"));
        assert_eq!(store("from-env").as_deref(), Some("from-env-1"));
        assert_eq!(store("missing"), None);
        let view = s.view().to_string();
        assert!(view.contains("tradier-token") && !view.contains("very-secret-1"), "{view}");
        // kept across restarts, in the owner-only file only
        let again = Settings::open(dir.path(), env_of(&[])).unwrap();
        assert_eq!(again.secret("tradier-token").as_deref(), Some("very-secret-1"));
        assert!(!std::fs::read_to_string(dir.path().join("settings.toml")).unwrap_or_default().contains("very-secret-1"));
        again.remove_secret("tradier-token").unwrap();
        assert_eq!(again.secret("tradier-token"), None);
        assert!(again.remove_secret("tradier-token").is_err());
    }

    #[test]
    fn brokerage_schema_with_dotted_keys() {
        let s = Settings::in_memory(env_of(&[]));
        s.register_json(&json!({
            "section": "brokers", "title": "Brokerage accounts", "key": "mapping", "multiple": true,
            "backends": [{ "name": "tradier", "label": "Tradier", "fields": [
                { "key": "credentials.token", "label": "Access token", "kind": "secret", "required": true, "sources": ["env", "file", "store"] }
            ], "environments": [], "capabilities": {} }],
            "common": [
                { "key": "name", "label": "Connection name", "kind": "text", "required": true },
                { "key": "environment", "label": "Environment", "kind": "select", "required": true, "default": "paper", "options": ["paper", "live"] },
                { "key": "limits.max_order_value", "label": "Largest order", "kind": "number", "required_for_live": true }
            ],
            "actions": [{ "id": "test_connection", "label": "Test connection" }]
        })).unwrap();
        s.add_connection("brokers", "sandbox", "tradier", &obj(json!({ "credentials.token": "tok-12345", "limits.max_order_value": 2000 }))).unwrap();
        s.add_connection("brokers", "second", "tradier", &obj(json!({ "credentials.token": "tok-2" }))).unwrap();
        let j = s.connection("brokers", "sandbox").unwrap().to_json("mapping");
        assert_eq!((j["name"].clone(), j["mapping"].clone(), j["environment"].clone()), (json!("sandbox"), json!("tradier"), json!("paper")));
        assert_eq!((j["credentials"]["token"].clone(), j["limits"]["max_order_value"].clone()), (json!("tok-12345"), json!(2000.0)));
        assert!(!s.view().to_string().contains("tok-12345"));
        assert!(Field::from_json(&json!({ "key": "a..b" })).is_err());
    }

    #[derive(Clone, Default)]
    struct SharedStore(Arc<Mutex<Stored>>);
    impl SettingsStore for SharedStore {
        fn load(&self) -> Result<Stored, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn save(&self, st: &Stored) -> Result<(), String> {
            *self.0.lock().unwrap() = st.clone();
            Ok(())
        }
        fn describe(&self) -> String {
            "a test store".into()
        }
    }

    struct NoKeyStore;
    impl SettingsStore for NoKeyStore {
        fn load(&self) -> Result<Stored, String> {
            Ok(Stored::default())
        }
        fn save(&self, _: &Stored) -> Result<(), String> {
            Ok(())
        }
        fn describe(&self) -> String {
            "a store without a key".into()
        }
        fn warning(&self) -> Option<String> {
            Some("secrets can't be saved: set a master key".into())
        }
    }

    #[test]
    fn a_store_warning_reaches_the_page() {
        let s = Settings::with_store(Box::new(NoKeyStore), env_of(&[])).unwrap();
        assert_eq!(s.view()["storage_warning"], "secrets can't be saved: set a master key");
        assert!(Settings::in_memory(env_of(&[])).view()["storage_warning"].is_null());
    }

    #[test]
    fn any_store_can_hold_the_settings() {
        let store = SharedStore::default();
        let s = Settings::with_store(Box::new(store.clone()), env_of(&[])).unwrap();
        sample(&s);
        s.update("limits", &obj(json!({ "max_running": 4, "token": "tok-1234" }))).unwrap();
        let st = store.0.lock().unwrap().clone();
        assert!(!st.settings.to_string().contains("tok-1234") && st.secrets.to_string().contains("tok-1234"));
        let again = Settings::with_store(Box::new(store), env_of(&[])).unwrap();
        sample(&again);
        assert_eq!((again.int("limits", "max_running"), again.str("limits", "token")), (4, "tok-1234".to_owned()));
        assert_eq!(again.storage(), "a test store");
    }

    #[test]
    fn export_leaves_secrets_out_and_import_is_all_or_nothing() {
        let s = Settings::in_memory(env_of(&[("KEY", "from-env")]));
        sample(&s);
        s.update("limits", &obj(json!({ "max_running": 5, "token": "tok-1234" }))).unwrap();
        s.add_connection("data", "td", "rest", &obj(json!({ "base_url": "https://a.example", "api_key": "${KEY}" }))).unwrap();
        s.add_connection("data", "ws1", "ws", &obj(json!({ "url": "wss://w.example", "api_key": "k-5678" }))).unwrap();
        let doc = s.export();
        let text = doc.to_string();
        assert!(!text.contains("tok-1234") && !text.contains("k-5678") && !text.contains("from-env"), "{text}");
        assert!(text.contains("${KEY}"));

        let t = Settings::in_memory(env_of(&[("KEY", "from-env")]));
        sample(&t);
        let r = t.import(&doc).unwrap();
        assert_eq!(r["added"], json!(["data/td", "data/ws1"]));
        assert_eq!(t.int("limits", "max_running"), 5);
        assert_eq!(t.connection("data", "td").unwrap().str("api_key"), "from-env");
        // importing again edits by name; an unknown section is skipped
        let mut again = doc.clone();
        again["sections"]["limits"]["values"]["max_running"] = json!(6);
        again["sections"]["nope"] = json!({ "values": {} });
        let r = t.import(&again).unwrap();
        assert_eq!((t.int("limits", "max_running"), r["skipped"].clone()), (6, json!(["nope"])));
        // one bad value: nothing changes
        let bad = json!({ "sections": {
            "limits": { "values": { "max_running": 7 } },
            "data": { "connections": [{ "name": "new", "type": "rest", "values": { "base_url": "not a url" } }] } } });
        assert!(t.import(&bad).is_err());
        assert_eq!(t.int("limits", "max_running"), 6);
        assert!(t.connection("data", "new").is_none());
        assert!(t.import(&json!({ "format": "other/9", "sections": {} })).is_err());
    }
}
