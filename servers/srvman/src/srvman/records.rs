//! What a trusted Studio asks about users' records (market-data providers, for now). Saved key
//! values are used here and never sent back.

use com::db::{DataConfig, DbConfig};
use com::net::RecordsReq;
use ezt_data::remote::{ProviderOp, Scope};
use ezt_data::{Keys, Registry, SecretStore};
use std::sync::Arc;

const NO_TOKEN: &str = "this cluster takes no requests about users' records: set studio_token_file in [system] of system.toml";

/// Whether `given` is the token in `file`. Read every time, so the token can be changed.
fn check_token(file: Option<&str>, given: &str) -> Result<(), String> {
    let file = file.ok_or(NO_TOKEN)?;
    let token = std::fs::read_to_string(file).map_err(|e| format!("the cluster cannot read its Studio token file: {e}"))?;
    let token = token.trim();
    if token.len() < 16 {
        return Err("the cluster's Studio token is shorter than 16 characters".into());
    }
    // Every byte is compared, so the time taken says nothing about where they differ.
    let differs = token.len() != given.len() || token.bytes().zip(given.bytes()).fold(0, |d, (a, b)| d | (a ^ b)) != 0;
    if differs {
        return Err("the cluster token is wrong (Settings > Server cluster)".into());
    }
    Ok(())
}

fn run(db: &DbConfig, owner: u32, op: &str) -> Result<String, String> {
    // Not the parser's message: it can quote the request, which may hold a key.
    let op: ProviderOp = serde_json::from_str(op).map_err(|_| "the request is not understood; is Studio newer than the cluster?".to_string())?;
    let open = |owner| DataConfig::open_for(db, owner).map_err(|e| format!("the cluster cannot open its database: {e}"));
    let master = open(0)?;
    let admin = Registry::with_config(master.clone());
    let shared = master.shared()?;
    let share = |name: &str, on: bool| master.set_shared(name, on);
    let now = chrono::Utc::now().timestamp();
    let result = if owner == 0 {
        ezt_data::remote::run(&Scope { own: &admin, admin: None, shared }, op, &share, now)
    } else {
        // A user's providers see none of this server's variables, and call public addresses only.
        let config = open(owner)?;
        let own = Registry::new(config.clone(), Keys::new(Arc::new(|_: &str| None)).with_store(SecretStore::new(config))).public_only();
        ezt_data::remote::run(&Scope { own: &own, admin: Some((&admin, shared)), shared: vec![] }, op, &share, now)
    };
    result.map(|v| v.to_string())
}

/// Answers one request. Blocks (testing a provider calls it).
pub fn answer(db: &DbConfig, token_file: Option<&str>, req: &RecordsReq) -> Result<String, String> {
    check_token(token_file, &req.token)?;
    run(db, req.owner, &req.op)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_need_the_token_and_stay_with_their_owner() {
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "0123456789abcdef0123\n").unwrap();
        let file = token.to_str().unwrap();
        let db = DbConfig::from_url(&format!("sqlite://{}/ez.db", dir.path().display())).unwrap().normalized().unwrap();
        let req = |token: &str, owner, op: &str| RecordsReq { id: 1, token: token.into(), owner, op: op.into() };
        let good = |owner, op: &str| answer(&db, Some(file), &req("0123456789abcdef0123", owner, op));

        assert!(answer(&db, None, &req("x", 0, r#"{"op":"list"}"#)).unwrap_err().contains("studio_token_file"));
        for wrong in ["", "0123456789abcdef012", "0123456789abcdef0124"] {
            assert!(answer(&db, Some(file), &req(wrong, 0, r#"{"op":"list"}"#)).unwrap_err().contains("token is wrong"));
        }
        let save = r#"{"op":"save","mapping":{"name":"feed","base_url":"https://api.example.com","quote":{"path":"/q","map":{"last":"price"}}}}"#;
        good(0, save).unwrap();
        assert!(good(7, r#"{"op":"list"}"#).unwrap().contains(r#""providers":[]"#));
        good(0, r#"{"op":"share","name":"feed","shared":true}"#).unwrap();
        let seen = good(7, r#"{"op":"list"}"#).unwrap();
        assert!(seen.contains(r#""name":"feed""#) && seen.contains(r#""mine":false"#), "{seen}");
        assert!(good(7, r#"{"op":"remove","name":"feed"}"#).unwrap_err().contains("shared by the admin"));
        let e = good(7, r#"{"op":"set_key","name":"feed","key":"K","source":{"store":"s3cret"},"x""#).unwrap_err();
        assert!(!e.contains("s3cret"), "{e}");
        assert!(!format!("{:?}", req("tok", 0, "s3cret")).contains("s3cret"));
    }
}
