//! Configuration records: every data provider, brokerage account, AI provider, server and so on
//! is a record in the database, not a file or a value in the code. The only settings outside the
//! database are the ones needed to reach it ([`super::DbConfig`]).
//!
//! A record is `kind` + `name` + a JSON `body`, with a `version` that goes up by one with every
//! change (see [`ConfigRecord`]). Records come in from a dashboard or from JSON files
//! ([`Configs::import`]) and go out the same way ([`Configs::export`]).
//!
//! A body never holds a secret value. It names the secret instead, anywhere in the JSON:
//!
//! ```json
//! { "base_url": "https://api.tradier.com/v1", "token": { "$secret": "tradier.live.token" } }
//! ```
//!
//! and the secret itself is stored encrypted (see [`super::vault`]). [`Configs::resolve`] swaps the
//! references for the values when an adapter needs them; nothing else ever returns a secret's
//! value.
//!
//! Code that owns a kind can register a check for its bodies with [`register_kind`], so a bad
//! record is refused when it is saved or imported, not when a trade is due.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use super::{
    store::{transaction, ConfigRecord, DbResult, SecretInfo},
    vault::Vault,
    Store,
};
use crate::{
    failed,
    status::{ErrorCode, Status},
};

/// The `format` of an export file.
pub const EXPORT_FORMAT: &str = "eztrading-config";
pub const EXPORT_VERSION: i64 = 1;
/// The key that marks a secret reference in a body: `{"$secret": "name"}`.
pub const SECRET_REF: &str = "$secret";

fn err(msg: impl ToString) -> Status {
    failed!(msg.to_string(), ErrorCode::Database)
}

fn invalid(msg: impl ToString) -> Status {
    failed!(msg.to_string(), ErrorCode::Data)
}

/// Kinds are lower-case words: `data_provider`, `broker`, `ai_provider`, `server`, ...
pub fn check_kind(kind: &str) -> DbResult<()> {
    let ok = !kind.is_empty()
        && kind.len() <= 64
        && kind.starts_with(|c: char| c.is_ascii_lowercase())
        && kind.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.'));
    ok.then_some(()).ok_or_else(|| {
        invalid(format!("invalid config kind '{kind}': use lower-case letters, digits, '_', '-' or '.', up to 64"))
    })
}

fn check_label(what: &str, name: &str, max: usize) -> DbResult<()> {
    let ok = !name.is_empty()
        && name.chars().count() <= max
        && name.trim() == name
        && !name.chars().any(|c| c.is_control());
    ok.then_some(()).ok_or_else(|| {
        invalid(format!("invalid {what} '{name}': 1 to {max} characters, no control characters or surrounding spaces"))
    })
}

pub fn check_name(name: &str) -> DbResult<()> {
    check_label("config name", name, 120)
}

pub fn check_secret_name(name: &str) -> DbResult<()> {
    check_label("secret name", name, 190)
}

/// Checks a body of one kind; returns what is wrong with it.
pub type Validator = Arc<dyn Fn(&Json) -> Result<(), String> + Send + Sync>;

/// A kind of record that some code understands.
#[derive(Clone)]
pub struct KindSpec {
    pub kind: String,
    /// For a dashboard, e.g. "Data providers".
    pub label: String,
    pub help: String,
    pub validate: Option<Validator>,
}

/// What a dashboard can list about a registered kind.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct KindInfo {
    pub kind: String,
    pub label: String,
    pub help: String,
}

static KINDS: Lazy<RwLock<BTreeMap<String, KindSpec>>> = Lazy::new(Default::default);

/// Register a kind, so its records are checked when saved or imported. Records of kinds nobody
/// registered are still stored; they are only checked for valid names and JSON.
pub fn register_kind(spec: KindSpec) -> DbResult<()> {
    check_kind(&spec.kind)?;
    KINDS.write().unwrap().insert(spec.kind.clone(), spec);
    Ok(())
}

/// The registered kinds.
pub fn kinds() -> Vec<KindInfo> {
    KINDS
        .read()
        .unwrap()
        .values()
        .map(|k| KindInfo { kind: k.kind.clone(), label: k.label.clone(), help: k.help.clone() })
        .collect()
}

fn validate(kind: &str, name: &str, body: &Json) -> DbResult<()> {
    check_kind(kind)?;
    check_name(name)?;
    for r in secret_refs(body) {
        check_secret_name(&r)?;
    }
    if let Some(Some(v)) = KINDS.read().unwrap().get(kind).map(|k| k.validate.clone()) {
        v(body).map_err(|e| invalid(format!("config {kind}/{name}: {e}")))?;
    }
    Ok(())
}

/// The secrets a body refers to.
pub fn secret_refs(body: &Json) -> BTreeSet<String> {
    fn walk(v: &Json, out: &mut BTreeSet<String>) {
        match v {
            Json::Object(o) => {
                if let (1, Some(Json::String(n))) = (o.len(), o.get(SECRET_REF)) {
                    out.insert(n.clone());
                } else {
                    o.values().for_each(|v| walk(v, out));
                }
            }
            Json::Array(a) => a.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = BTreeSet::new();
    walk(body, &mut out);
    out
}

/// A reference to a secret, to put in a body.
pub fn secret_ref(name: &str) -> Json {
    json!({ SECRET_REF: name })
}

/// How [`Configs::import`] treats records that already exist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImportMode {
    /// Replace them (the default).
    #[default]
    Replace,
    /// Leave them as they are.
    Keep,
}

/// What an import did (or would do, for a dry run).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ImportReport {
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub unchanged: Vec<String>,
    pub kept: Vec<String>,
    pub secrets: Vec<String>,
    /// Secrets the imported records refer to that are not stored.
    pub missing_secrets: Vec<String>,
}

#[derive(Deserialize)]
struct ImportRecord {
    kind: String,
    name: String,
    body: Json,
}

/// A value for a secret in an import file: the value itself, or where to read it at import time.
#[derive(Deserialize)]
#[serde(untagged)]
enum SecretSource {
    Value(String),
    Env { env: String },
    File { file: String },
}

/// Configuration records and secrets in one database.
pub struct Configs<'a> {
    store: &'a mut dyn Store,
    vault: Option<Vault>,
}

impl<'a> Configs<'a> {
    /// Records only: secrets can be listed, deleted and referred to, but not read or saved.
    pub fn new(store: &'a mut dyn Store) -> Self {
        Self { store, vault: None }
    }

    /// Records and secrets.
    pub fn with_vault(store: &'a mut dyn Store, vault: Vault) -> Self {
        Self { store, vault: Some(vault) }
    }

    fn vault(&self) -> DbResult<&Vault> {
        self.vault.as_ref().ok_or_else(|| {
            err("no master key is loaded, so secrets can't be read or saved (set EZTRADING_MASTER_KEY; see docs/database.md)")
        })
    }

    pub fn store(&mut self) -> &mut dyn Store {
        self.store
    }

    pub fn get(&mut self, kind: &str, name: &str) -> DbResult<Option<ConfigRecord>> {
        self.store.config_get(kind, name)
    }

    pub fn list(&mut self, kind: Option<&str>) -> DbResult<Vec<ConfigRecord>> {
        self.store.config_list(kind)
    }

    /// Create or replace a record after checking it. `expected_version`: see
    /// [`Store::config_put`].
    pub fn put(&mut self, kind: &str, name: &str, body: &Json, expected_version: Option<i64>) -> DbResult<ConfigRecord> {
        validate(kind, name, body)?;
        self.store.config_put(kind, name, body, expected_version)
    }

    pub fn delete(&mut self, kind: &str, name: &str) -> DbResult<bool> {
        self.store.config_delete(kind, name)
    }

    /// Save a secret's value, encrypted.
    pub fn set_secret(&mut self, name: &str, value: &str) -> DbResult<i64> {
        let vault = self.vault()?.clone();
        vault.put(self.store, name, value)
    }

    /// A secret's value. Only for the code that uses it: never show it or send it anywhere else.
    pub fn secret(&mut self, name: &str) -> DbResult<Option<String>> {
        let vault = self.vault()?.clone();
        vault.get(self.store, name)
    }

    /// Names and versions of the stored secrets, never their values.
    pub fn secrets(&mut self) -> DbResult<Vec<SecretInfo>> {
        self.store.secret_list()
    }

    pub fn delete_secret(&mut self, name: &str) -> DbResult<bool> {
        self.store.secret_delete(name)
    }

    /// A record's body with its secret references replaced by the secrets' values, for the
    /// adapter that uses it. Fails if a referenced secret isn't stored.
    pub fn resolved(&mut self, kind: &str, name: &str) -> DbResult<Option<Json>> {
        match self.get(kind, name)? {
            Some(r) => self.resolve(&r.body).map(Some),
            None => Ok(None),
        }
    }

    /// `body` with every `{"$secret": name}` replaced by that secret's value.
    pub fn resolve(&mut self, body: &Json) -> DbResult<Json> {
        let names = secret_refs(body);
        if names.is_empty() {
            return Ok(body.clone());
        }
        let mut values = BTreeMap::new();
        for n in names {
            let v = self.secret(&n)?.ok_or_else(|| err(format!("the secret '{n}' is not stored")))?;
            values.insert(n, v);
        }
        fn walk(v: &Json, values: &BTreeMap<String, String>) -> Json {
            match v {
                Json::Object(o) => {
                    if let (1, Some(Json::String(n))) = (o.len(), o.get(SECRET_REF)) {
                        return Json::String(values[n].clone());
                    }
                    Json::Object(o.iter().map(|(k, v)| (k.clone(), walk(v, values))).collect())
                }
                Json::Array(a) => Json::Array(a.iter().map(|v| walk(v, values)).collect()),
                other => other.clone(),
            }
        }
        Ok(walk(body, &values))
    }

    /// The records (of one kind, or all) as an export file. Secrets appear only as names: the
    /// bodies keep their references, and `secrets` lists the referenced names, never values.
    pub fn export(&mut self, kind: Option<&str>) -> DbResult<Json> {
        let records = self.list(kind)?;
        let mut refs = BTreeSet::new();
        let configs: Vec<Json> = records
            .iter()
            .map(|r| {
                refs.extend(secret_refs(&r.body));
                json!({ "kind": r.kind, "name": r.name, "version": r.version, "body": r.body })
            })
            .collect();
        let stored: BTreeSet<String> = self.secrets()?.into_iter().map(|s| s.name).collect();
        let secrets: Vec<Json> =
            refs.iter().map(|n| json!({ "name": n, "stored": stored.contains(n) })).collect();
        Ok(json!({
            "format": EXPORT_FORMAT,
            "version": EXPORT_VERSION,
            "configs": configs,
            "secrets": secrets,
        }))
    }

    /// Import records (and optionally secret values) in one transaction: all or nothing.
    ///
    /// Accepts an export file (`{"format": "eztrading-config", "configs": [...], "secrets": ...}`),
    /// a list of records, or one record (`{"kind", "name", "body"}`). In an import file, `secrets`
    /// may give values to store, by name: the value itself, `{"env": "VAR"}` or
    /// `{"file": "path"}`; storing them needs the master key. The `secrets` list of an export
    /// (names only) is accepted and stores nothing.
    pub fn import(&mut self, file: &Json, mode: ImportMode, dry_run: bool) -> DbResult<ImportReport> {
        let (records, secrets) = parse_import(file)?;
        for r in &records {
            validate(&r.kind, &r.name, &r.body)?;
        }
        let sealed = match &secrets {
            Some(s) if !s.is_empty() => {
                let vault = self.vault()?.clone();
                s.iter().map(|(n, v)| vault.seal(n, v)).collect::<DbResult<Vec<_>>>()?
            }
            _ => vec![],
        };
        let store: &mut dyn Store = &mut *self.store;
        let run = |store: &mut dyn Store| -> DbResult<ImportReport> {
            let mut rep = ImportReport::default();
            for r in &records {
                let label = format!("{}/{}", r.kind, r.name);
                match store.config_get(&r.kind, &r.name)? {
                    Some(cur) if cur.body == r.body => rep.unchanged.push(label),
                    Some(_) if mode == ImportMode::Keep => rep.kept.push(label),
                    Some(cur) => {
                        if !dry_run {
                            store.config_put(&r.kind, &r.name, &r.body, Some(cur.version))?;
                        }
                        rep.updated.push(label);
                    }
                    None => {
                        if !dry_run {
                            store.config_put(&r.kind, &r.name, &r.body, Some(0))?;
                        }
                        rep.created.push(label);
                    }
                }
            }
            for s in &sealed {
                if !dry_run {
                    store.secret_put(s)?;
                }
                rep.secrets.push(s.name.clone());
            }
            let mut stored: BTreeSet<String> = store.secret_list()?.into_iter().map(|s| s.name).collect();
            stored.extend(rep.secrets.iter().cloned());
            let wanted: BTreeSet<String> = records.iter().flat_map(|r| secret_refs(&r.body)).collect();
            rep.missing_secrets = wanted.difference(&stored).cloned().collect();
            Ok(rep)
        };
        transaction(store, run)
    }
}

type Parsed = (Vec<ImportRecord>, Option<Vec<(String, String)>>);

fn parse_import(file: &Json) -> DbResult<Parsed> {
    let bad = |e: serde_json::Error| invalid(format!("invalid config file: {e}"));
    match file {
        Json::Array(_) => Ok((serde_json::from_value(file.clone()).map_err(bad)?, None)),
        Json::Object(o) if o.contains_key("kind") => Ok((vec![serde_json::from_value(file.clone()).map_err(bad)?], None)),
        Json::Object(o) => {
            if let Some(f) = o.get("format") {
                if f != EXPORT_FORMAT {
                    return Err(invalid(format!("unknown config file format {f}")));
                }
            }
            if let Some(v) = o.get("version").and_then(Json::as_i64) {
                if v > EXPORT_VERSION {
                    return Err(invalid(format!(
                        "this config file is version {v}; this EZTrading reads up to {EXPORT_VERSION}"
                    )));
                }
            }
            let records = match o.get("configs") {
                Some(c) => serde_json::from_value(c.clone()).map_err(bad)?,
                None => vec![],
            };
            let secrets = match o.get("secrets") {
                // An export's list of names: nothing to store.
                None | Some(Json::Array(_)) => None,
                Some(Json::Object(m)) => {
                    let mut out = vec![];
                    for (name, src) in m {
                        check_secret_name(name)?;
                        let src: SecretSource = serde_json::from_value(src.clone())
                            .map_err(|_| invalid(format!("secret '{name}': give a value, {{\"env\": VAR}} or {{\"file\": path}}")))?;
                        let value = match src {
                            SecretSource::Value(v) => v,
                            SecretSource::Env { env } => std::env::var(&env)
                                .map_err(|_| invalid(format!("secret '{name}': the environment variable {env} is not set")))?,
                            SecretSource::File { file } => {
                                let path = super::config::expand_home(&file);
                                std::fs::read_to_string(&path)
                                    .map_err(|e| invalid(format!("secret '{name}': could not read {path}: {e}")))?
                                    .trim_end_matches(['\n', '\r'])
                                    .to_owned()
                            }
                        };
                        out.push((name.clone(), value));
                    }
                    Some(out)
                }
                Some(_) => return Err(invalid("`secrets` must map names to values")),
            };
            Ok((records, secrets))
        }
        _ => Err(invalid("a config file is an object or a list of records")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_refs() {
        assert!(check_kind("data_provider").is_ok());
        assert!(check_kind("Data").is_err());
        assert!(check_kind("").is_err());
        assert!(check_name("Twelve Data (live)").is_ok());
        assert!(check_name(" x").is_err());
        assert!(check_name("a\nb").is_err());
        let body = json!({ "token": secret_ref("t"), "list": [ { "k": secret_ref("u") } ], "other": { "$secret": "x", "y": 1 } });
        assert_eq!(secret_refs(&body).into_iter().collect::<Vec<_>>(), vec!["t", "u"]);
    }

    #[test]
    fn import_formats() {
        let (r, s) = parse_import(&json!({ "kind": "broker", "name": "a", "body": {} })).unwrap();
        assert_eq!((r.len(), s.is_none()), (1, true));
        let (r, _) = parse_import(&json!([{ "kind": "broker", "name": "a", "body": {} }])).unwrap();
        assert_eq!(r.len(), 1);
        std::env::set_var("EZT_TEST_IMPORT_SECRET", "from-env");
        let (_, s) = parse_import(&json!({ "configs": [], "secrets": { "a": "v", "b": { "env": "EZT_TEST_IMPORT_SECRET" } } })).unwrap();
        assert_eq!(s.unwrap(), vec![("a".into(), "v".into()), ("b".into(), "from-env".into())]);
        assert!(parse_import(&json!({ "format": "other" })).is_err());
        assert!(parse_import(&json!({ "version": 99 })).is_err());
        assert!(parse_import(&json!({ "secrets": { "a": 5 } })).is_err());
    }
}
