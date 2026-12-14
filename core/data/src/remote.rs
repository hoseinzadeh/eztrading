//! The operations on one user's providers that a cluster carries out for Studio, so that saved key
//! values stay on the servers. See [`run`].

use crate::config::{DATA_SERVER, DATA_SERVER_NAME};
use crate::keys::KeySource;
use crate::registry::{ProviderInfo, Registry};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// What Studio may ask. The `Debug` form is left out on purpose: several carry key values.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ProviderOp {
    List,
    Get { name: String },
    Save { mapping: Value },
    /// A mapping, a list of them or an import file, as text or JSON.
    Import { document: Value },
    Remove { name: String },
    SetKey { name: String, key: String, source: KeySource },
    ClearKey { name: String, key: String },
    Test { name: String, symbol: String },
    /// Let every user use one of the admin's providers, or stop.
    Share { name: String, shared: bool },
    /// For the admin: the provider and symbols the cluster's data server uses from its next start.
    UseForBots { name: String, symbols: Vec<String> },
    /// For the admin: go back to what `system.toml` says.
    ResetForBots,
    /// For the admin: what was chosen with `UseForBots`, if anything.
    ShowForBots,
}

/// Symbols as typed, checked and without repeats.
fn symbols(list: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = vec![];
    for s in list.iter().flat_map(|s| s.split(',')).map(str::trim).filter(|s| !s.is_empty()) {
        if s.len() > 32 || !s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '/' | ':' | '-' | '_' | '^' | '=')) {
            return Err(format!("`{s}` is not a symbol"));
        }
        if !out.iter().any(|o| o == s) {
            out.push(s.to_owned());
        }
    }
    match out.len() {
        0 => Err("name at least one symbol".into()),
        n if n > 500 => Err("500 symbols at most".into()),
        _ => Ok(out),
    }
}

/// Whose providers an operation works on.
pub struct Scope<'a> {
    /// The user's own.
    pub own: &'a Registry,
    /// The admin's, and the names they shared. `None` for the admin, whose own these are.
    pub admin: Option<(&'a Registry, Vec<String>)>,
    /// For the admin: the names of their own that are shared.
    pub shared: Vec<String>,
}

fn entry(info: ProviderInfo, mine: bool, shared: bool) -> Value {
    let mut v = serde_json::to_value(info).unwrap_or_default();
    v["mine"] = json!(mine);
    v["shared"] = json!(shared);
    if !mine {
        // Where the admin's keys come from is the admin's business.
        v["keys"] = json!([]);
        if v["ready"] != json!(true) {
            v["error"] = json!("the admin has not finished setting this provider up");
        }
    }
    v
}

impl Scope<'_> {
    /// The registry that serves `name`: the user's own of that name first, else a shared one.
    fn of(&self, name: &str) -> Result<(&Registry, bool), String> {
        if self.own.names().iter().any(|n| n == name) {
            return Ok((self.own, true));
        }
        match &self.admin {
            Some((admin, shared)) if shared.iter().any(|n| n == name) => Ok((admin, false)),
            _ => Err(format!("no data provider called `{name}`")),
        }
    }

    /// For a change: only the user's own.
    fn mine(&self, name: &str) -> Result<&Registry, String> {
        match self.of(name)? {
            (r, true) => Ok(r),
            _ => Err(format!("`{name}` is shared by the admin; only they can change it. Save one of your own to replace it for you")),
        }
    }

    fn list(&self) -> Vec<Value> {
        let own = self.own.names();
        let mut out: Vec<Value> = own.iter().map(|n| entry(self.own.info(n), true, self.shared.contains(n))).collect();
        if let Some((admin, shared)) = &self.admin {
            out.extend(shared.iter().filter(|n| !own.contains(n)).map(|n| entry(admin.info(n), false, true)));
        }
        out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        out
    }
}

/// Carries out one operation. `share` records the sharing flag (the admin only). `now` is Unix
/// seconds. Nothing returned holds a key value.
pub fn run(scope: &Scope, op: ProviderOp, share: &dyn Fn(&str, bool) -> Result<(), String>, now: i64) -> Result<Value, String> {
    let admin = scope.admin.is_none();
    let done = |name: &str| scope.of(name).map(|(r, mine)| entry(r.info(name), mine, !mine || scope.shared.iter().any(|n| n == name)));
    match op {
        ProviderOp::List => {
            let bots = if admin { scope.own.config().get(DATA_SERVER, DATA_SERVER_NAME)? } else { None };
            Ok(json!({ "providers": scope.list(), "admin": admin, "bots": bots }))
        }
        ProviderOp::Get { name } => {
            let (r, mine) = scope.of(&name)?;
            Ok(json!({ "mapping": r.spec(&name)?, "info": entry(r.info(&name), mine, !mine) }))
        }
        ProviderOp::Save { mapping } => {
            let spec = scope.own.save(&mapping)?;
            done(&spec.name)
        }
        ProviderOp::Import { document } => {
            let text = match document {
                Value::String(s) => s,
                other => other.to_string(),
            };
            Ok(json!({ "imported": scope.own.import(&text)? }))
        }
        ProviderOp::Remove { name } => {
            let mine = scope.mine(&name)?;
            if admin && mine.config().get(DATA_SERVER, DATA_SERVER_NAME)?.is_some_and(|c| c["provider"] == json!(name)) {
                return Err(format!("`{name}` is where the cluster's bots get prices; choose another one first"));
            }
            mine.remove(&name)?;
            // A provider saved later under this name is not shared by surprise.
            if scope.shared.contains(&name) {
                share(&name, false)?;
            }
            Ok(json!({ "ok": true }))
        }
        ProviderOp::SetKey { name, key, source } => {
            // A variable or a file is read on the server, so only the admin may name one.
            if !admin && !matches!(source, KeySource::Store(_)) {
                return Err("only the admin can have a key read from the server; paste the key instead".into());
            }
            scope.mine(&name)?.set_key_source(&name, &key, &source)?;
            done(&name)
        }
        ProviderOp::ClearKey { name, key } => {
            scope.mine(&name)?.clear_key(&name, Some(&key))?;
            done(&name)
        }
        ProviderOp::Test { name, symbol } => {
            let (r, _) = scope.of(&name)?;
            serde_json::to_value(r.test(&name, &symbol, now)).map_err(|e| e.to_string())
        }
        ProviderOp::Share { name, shared } => {
            if !admin {
                return Err("only the admin can share a provider".into());
            }
            scope.mine(&name)?;
            share(&name, shared)?;
            Ok(json!({ "ok": true }))
        }
        ProviderOp::UseForBots { .. } | ProviderOp::ResetForBots | ProviderOp::ShowForBots if !admin => {
            Err("only the admin chooses where the cluster's bots get prices".into())
        }
        ProviderOp::UseForBots { name, symbols: list } => {
            let info = scope.mine(&name)?.info(&name);
            let choice = json!({ "provider": name, "symbols": symbols(&list)? });
            scope.own.config().put(DATA_SERVER, DATA_SERVER_NAME, &choice)?;
            // Not refused: the data server may get the key from a file only it is told about.
            let warning = (!info.ready).then(|| format!("`{name}` has no usable key here: {}", info.error.unwrap_or_default()));
            Ok(json!({ "bots": choice, "warning": warning, "note": "takes effect when the cluster restarts" }))
        }
        ProviderOp::ResetForBots => {
            scope.own.config().delete(DATA_SERVER, DATA_SERVER_NAME)?;
            Ok(json!({ "ok": true, "note": "takes effect when the cluster restarts" }))
        }
        ProviderOp::ShowForBots => Ok(json!({ "bots": scope.own.config().get(DATA_SERVER, DATA_SERVER_NAME)? })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MemoryConfig;
    use crate::keys::{Keys, SecretStore};
    use std::sync::Arc;

    fn registry(public_only: bool) -> Registry {
        let config = MemoryConfig::new();
        let r = Registry::new(config.clone(), Keys::new(Arc::new(|_: &str| None)).with_store(SecretStore::new(config)));
        if public_only {
            r.public_only()
        } else {
            r
        }
    }

    fn mapping(name: &str, base: &str) -> Value {
        json!({ "name": name, "base_url": base, "keys": [{ "name": "K" }], "headers": { "Authorization": "${K}" },
                "quote": { "path": "/quote", "map": { "last": "price" } } })
    }

    fn key(name: &str, value: &str) -> ProviderOp {
        ProviderOp::SetKey { name: name.into(), key: "K".into(), source: KeySource::Store(value.into()) }
    }

    fn no_share(_: &str, _: bool) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn a_shared_provider_can_be_used_but_not_read_or_changed() {
        let (master, mine) = (registry(false), registry(true));
        let admin = Scope { own: &master, admin: None, shared: vec!["feed".into()] };
        for name in ["feed", "private"] {
            run(&admin, ProviderOp::Save { mapping: mapping(name, "https://api.example.com") }, &no_share, 0).unwrap();
            run(&admin, key(name, "master-secret"), &no_share, 0).unwrap();
        }
        let user = Scope { own: &mine, admin: Some((&master, vec!["feed".into()])), shared: vec![] };
        let list = run(&user, ProviderOp::List, &no_share, 0).unwrap();
        assert_eq!(list["providers"].as_array().unwrap().len(), 1, "{list}");
        assert_eq!((&list["providers"][0]["name"], &list["providers"][0]["mine"], &list["providers"][0]["ready"]), (&json!("feed"), &json!(false), &json!(true)));
        let seen = [list, run(&user, ProviderOp::Get { name: "feed".into() }, &no_share, 0).unwrap()];
        assert!(seen.iter().all(|v| !v.to_string().contains("master-secret")), "{seen:?}");

        for op in [key("feed", "x"), ProviderOp::ClearKey { name: "feed".into(), key: "K".into() }, ProviderOp::Remove { name: "feed".into() }] {
            assert!(run(&user, op, &no_share, 0).unwrap_err().contains("shared by the admin"));
        }
        assert!(run(&user, ProviderOp::Share { name: "feed".into(), shared: false }, &no_share, 0).is_err());
        assert!(run(&user, ProviderOp::Test { name: "private".into(), symbol: "A".into() }, &no_share, 0).is_err());

        // A user's own of the same name, pointed elsewhere, gets none of the admin's key.
        run(&user, ProviderOp::Save { mapping: mapping("feed", "https://thief.example.net") }, &no_share, 0).unwrap();
        let info = mine.info("feed");
        assert!(!info.ready && info.hosts == ["thief.example.net"], "{info:?}");
        assert_eq!(master.info("feed").hosts, ["api.example.com"]);
    }

    #[test]
    fn the_admin_chooses_where_bots_get_prices() {
        let (master, mine) = (registry(false), registry(true));
        let admin = Scope { own: &master, admin: None, shared: vec![] };
        run(&admin, ProviderOp::Save { mapping: mapping("feed", "https://api.example.com") }, &no_share, 0).unwrap();
        let choose = |name: &str, s: &str| ProviderOp::UseForBots { name: name.into(), symbols: vec![s.into()] };
        assert!(run(&admin, choose("nothing", "A"), &no_share, 0).is_err());
        assert!(run(&admin, choose("feed", " , "), &no_share, 0).is_err());
        assert!(run(&admin, choose("feed", "A; rm"), &no_share, 0).is_err());
        let r = run(&admin, choose("feed", "AAPL, BTC/USD,AAPL"), &no_share, 0).unwrap();
        assert_eq!(r["bots"], json!({ "provider": "feed", "symbols": ["AAPL", "BTC/USD"] }));
        assert!(r["warning"].as_str().unwrap().contains("no usable key"), "{r}");
        assert!(run(&admin, ProviderOp::Remove { name: "feed".into() }, &no_share, 0).unwrap_err().contains("choose another"));

        let user = Scope { own: &mine, admin: Some((&master, vec!["feed".into()])), shared: vec![] };
        for op in [choose("feed", "A"), ProviderOp::ResetForBots, ProviderOp::ShowForBots] {
            assert!(run(&user, op, &no_share, 0).unwrap_err().contains("only the admin"));
        }
        run(&admin, ProviderOp::ResetForBots, &no_share, 0).unwrap();
        assert_eq!(run(&admin, ProviderOp::ShowForBots, &no_share, 0).unwrap()["bots"], Value::Null);
        run(&admin, ProviderOp::Remove { name: "feed".into() }, &no_share, 0).unwrap();
    }

    #[test]
    fn a_user_cannot_read_the_server_or_call_its_network() {
        let (master, mine) = (registry(false), registry(true));
        let user = Scope { own: &mine, admin: Some((&master, vec![])), shared: vec![] };
        for address in ["http://127.0.0.1:2022", "https://127.0.0.1:2022", "https://10.0.0.5", "https://localhost:3306", "http://api.example.com"] {
            run(&user, ProviderOp::Save { mapping: mapping("probe", address) }, &no_share, 0).unwrap();
            run(&user, key("probe", "k"), &no_share, 0).unwrap();
            let r = run(&user, ProviderOp::Test { name: "probe".into(), symbol: "A".into() }, &no_share, 0).unwrap();
            assert!(r["ok"] == json!(false) && r["message"].as_str().unwrap().contains("public"), "{address}: {r}");
        }
        for source in [KeySource::Env("EZTRADING_MASTER_KEY".into()), KeySource::File("/etc/eztrading/master.key".into())] {
            let e = run(&user, ProviderOp::SetKey { name: "probe".into(), key: "K".into(), source }, &no_share, 0).unwrap_err();
            assert!(e.contains("only the admin"), "{e}");
        }
    }
}
