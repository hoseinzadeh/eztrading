//! A check that a [`Store`] behaves as EZTrading expects. Every backend that ships runs it (MySQL
//! and PostgreSQL only when a test server is given, see below); a backend written elsewhere can run
//! it too: `com::db::testing::conformance(&mut *store)` on an empty database.

use chrono::NaiveDate;

use super::{transaction, Plan, Plugin, Store, StoredBot, Subscription, User};
use crate::{data::Contents, status::Status};
use super::vault::{MasterKey, Vault};

fn check(cond: bool, what: &str) -> Result<(), Status> {
    if cond {
        Ok(())
    } else {
        Err(crate::failed!(format!("conformance: {what}"), crate::status::ErrorCode::Database))
    }
}

/// Exercise every operation on an empty database. Uses e-mail addresses with `tag` in them so it
/// can run against a shared test server more than once.
pub fn conformance(db: &mut dyn Store, tag: &str) -> Result<(), Status> {
    db.ping()?;

    // Users and their plans
    let before = db.users()?.len();
    let alice = User::new("Alice".into(), None, format!("alice-{tag}@example.com"), "555".into(), None)
        .upload(db)?;
    let bob = User::new(
        "Bob".into(),
        Some("Builder".into()),
        format!("bob-{tag}@example.com"),
        "".into(),
        Some(Plan { follow: 1, simulate: 0, develop: 1, earn: 1 }),
    )
    .upload(db)?;
    check(alice.id() != bob.id() && alice.id() > 0, "users get distinct ids")?;
    let users = db.users()?;
    check(users.len() == before + 2, "two users were added")?;
    let b = users.iter().find(|u| u.id() == bob.id()).unwrap();
    check(b.plan() == bob.plan() && b.lastname() == Some("Builder"), "a user's plan and name round-trip")?;
    check(!b.joined().is_empty(), "joined is filled in")?;

    // A failed transaction leaves nothing behind
    let n = db.users()?.len();
    let r: Result<(), Status> = transaction(db, |db| {
        db.add_user(&User::new("Tmp".into(), None, format!("tmp-{tag}@example.com"), "".into(), None))?;
        Err(crate::failed!("roll back"))
    });
    check(r.is_err() && db.users()?.len() == n, "a rolled-back transaction leaves no user")?;

    // Plugins
    let mut p = transaction(db, |db| Plugin::new(db, alice.id(), "Momentum".into(), "machine M {}".into(), "1.0.0".into()))?;
    check(p.id > 0, "a new plugin gets an id")?;
    let got = Plugin::by_id(db, p.id)?;
    check(got.name == "Momentum" && got.source == "machine M {}" && !got.published, "a plugin round-trips")?;
    check(got.date.is_some(), "a new plugin gets today's date")?;
    let lib = vec![0u8, 1, 2, 255, 0, 7];
    p.lib = Some(lib.clone());
    p.published = true;
    p.price = Some(9.5);
    p.machines = Some(Contents::new());
    p.date = Some(NaiveDate::from_ymd_opt(2026, 1, 2).unwrap());
    p.clone().upload(db)?;
    let got = Plugin::by_user(db, alice.id(), "Momentum".into())?;
    check(got.lib.as_deref() == Some(&lib[..]), "a library (binary) round-trips")?;
    check(got.published && got.price == Some(9.5) && got.machines.is_some(), "saved plugin fields round-trip")?;
    check(got.date == p.date, "a plugin's date round-trips")?;
    p.date = None;
    p.clone().upload(db)?;
    check(Plugin::by_id(db, p.id)?.date == NaiveDate::from_ymd_opt(2026, 1, 2), "saving without a date keeps it")?;
    check(db.plugin(p.id + 100_000)?.is_none(), "a missing plugin is None")?;
    check(db.plugin_by_name(alice.id(), "x' OR '1'='1")?.is_none(), "names are parameters, not SQL")?;
    check(db.plugin_name(p.id)?.as_deref() == Some("Momentum"), "plugin name")?;
    check(db.plugin_lib(p.id)? == Some(("Momentum".into(), Some(lib.clone()))), "plugin lib")?;
    check(db.plugins()?.iter().any(|x| x.id == p.id), "all plugins")?;
    let l = db.plugin_listings()?;
    let l = l.iter().find(|x| x.id == p.id).unwrap();
    check(
        l.owner_id == alice.id() && l.owner_name == "Alice" && l.owner_email == alice.email() && l.published,
        "a listing shows the owner",
    )?;

    // Subscriptions
    let expire = NaiveDate::from_ymd_opt(2027, 3, 4).unwrap();
    db.subscribe(&Subscription { user_id: bob.id(), plugin_id: p.id, renew: true, expire })?;
    check(db.subscribers(p.id)? == vec![(bob.id(), expire)], "subscribers")?;
    db.unsubscribe(bob.id(), p.id)?;
    check(db.subscribers(p.id)?.is_empty(), "unsubscribe")?;

    // Bots, by job server (None = started without srvman)
    let bot = |server| StoredBot {
        id: 0,
        user_id: bob.id(),
        plugin_id: p.id,
        plugin_name: None,
        machine: "{\"name\":\"M\"}".into(),
        server_id: server,
    };
    let a = db.add_bot(&bot(Some(3)))?;
    let b2 = db.add_bot(&bot(None))?;
    check(a != b2, "bots get distinct ids")?;
    check(db.bot_plugins(Some(3))? == vec![p.id], "plugins with bots on server 3")?;
    check(db.bot_plugins(None)? == vec![p.id], "NULL server ids compare equal")?;
    check(db.bot_plugins(Some(4))?.is_empty(), "no bots on server 4")?;
    let on3 = db.server_bots(p.id, Some(3))?;
    check(db.bot(a)?.map(|b| b.server_id) == Some(Some(3)), "a bot by id")?;
    check(db.bot(b2)?.map(|b| b.server_id) == Some(None), "a bot without a server")?;
    check(on3.len() == 1 && on3[0].id == a && on3[0].server_id == Some(3), "bots of a plugin on a server")?;
    let all = db.bots()?;
    let mine: Vec<_> = all.iter().filter(|x| x.plugin_id == p.id).collect();
    check(mine.len() == 2 && mine[0].plugin_name.as_deref() == Some("Momentum"), "all bots with plugin names")?;
    check(mine[0].id < mine[1].id, "bots come by id")?;

    // A rolled-back insert leaves no bot (job servers insert, launch, then commit)
    db.begin()?;
    db.add_bot(&bot(Some(9)))?;
    db.rollback()?;
    check(db.bot_plugins(Some(9))?.is_empty(), "a rolled-back bot is gone")?;

    db.remove_bot(a)?;
    db.remove_bot(b2)?;
    check(db.server_bots(p.id, Some(3))?.is_empty(), "remove a bot")?;
    db.ping()?;
    configs_conformance(db, tag)
}

/// Configuration records, secrets, import/export and migrations.
pub fn configs_conformance(db: &mut dyn Store, tag: &str) -> Result<(), Status> {
    use super::{configs::secret_ref, Configs, ImportMode, MasterKey, Vault};
    use crate::status::ErrorCode;
    use serde_json::json;

    check(db.migrate()?.is_empty(), "migrations already applied are not applied again")?;

    let kind = "test_provider";
    let name = format!("feed {tag} (ünïcode)");
    let body = json!({ "base_url": "https://example.com/v1", "symbols": ["AAPL", "BTC/USD"], "limits": { "rpm": 8 } });
    let r = db.config_put(kind, &name, &body, None)?;
    check(r.version == 1 && r.body == body, "a new record is version 1 with its body")?;
    check(r.created_at.is_some() && r.updated_at.is_some(), "a record has timestamps")?;
    check(db.config_get(kind, &name)?.as_ref() == Some(&r), "get returns the stored record")?;
    let body2 = json!({ "base_url": "https://example.com/v2" });
    let r2 = db.config_put(kind, &name, &body2, Some(1))?;
    check(r2.version == 2 && r2.body == body2 && r2.created_at == r.created_at, "an update bumps the version")?;
    let stale = db.config_put(kind, &name, &body, Some(1));
    check(matches!(&stale, Err(e) if e.code() == Some(ErrorCode::Conflict)), "a stale version is refused")?;
    let exists = db.config_put(kind, &name, &body, Some(0));
    check(matches!(&exists, Err(e) if e.code() == Some(ErrorCode::Conflict)), "create-only refuses an existing record")?;
    check(db.config_get(kind, &name)?.map(|r| r.version) == Some(2), "refused writes change nothing")?;
    let other = format!("other {tag}");
    db.config_put("test_broker", &other, &json!({}), None)?;
    check(db.config_list(Some(kind))?.iter().all(|r| r.kind == kind), "list by kind")?;
    check(db.config_list(None)?.iter().any(|r| r.kind == "test_broker" && r.name == other), "list all")?;
    transaction(db, |db| {
        db.config_put(kind, &format!("rolled back {tag}"), &json!(1), None)?;
        Err::<(), _>(crate::failed!("roll back", ErrorCode::Database))
    })
    .ok();
    check(db.config_get(kind, &format!("rolled back {tag}"))?.is_none(), "a rolled-back record is gone")?;
    check(db.config_delete("test_broker", &other)?, "delete a record")?;
    check(!db.config_delete("test_broker", &other)?, "delete a missing record")?;

    // Secrets
    let key = MasterKey::from_bytes([7; 32]);
    let vault = Vault::new(key.clone());
    let secret = format!("feed.{tag}.token");
    check(vault.put(db, &secret, "s3cret-value")? == 1, "a new secret is version 1")?;
    check(vault.get(db, &secret)?.as_deref() == Some("s3cret-value"), "a secret round-trips")?;
    let sealed = db.secret_get(&secret)?.unwrap();
    check(!sealed.ciphertext.windows(12).any(|w| w == b"s3cret-value"), "a secret is stored encrypted")?;
    check(sealed.key_id == key.id(), "a secret keeps its key id")?;
    check(vault.put(db, &secret, "new-value")? == 2, "replacing a secret bumps its version")?;
    let info = db.secret_list()?.into_iter().find(|s| s.name == secret).unwrap();
    check(info.version == 2, "secrets are listed without values")?;

    // Rotation
    let new = Vault::new(MasterKey::from_bytes([8; 32])).with_previous(vec![key]);
    check(new.rotate(db)?.contains(&secret), "rotation re-seals old secrets")?;
    check(new.get(db, &secret)?.as_deref() == Some("new-value"), "a rotated secret still opens")?;
    check(vault.get(db, &secret).is_err(), "the old key alone can't open a rotated secret")?;

    // Import, resolve, export
    let mut cfgs = Configs::with_vault(db, new.clone());
    let feed = format!("import {tag}");
    let tok = format!("import.{tag}.key");
    let file = json!({
        "format": "eztrading-config",
        "version": 1,
        "configs": [
            { "kind": kind, "name": feed, "body": { "url": "wss://example.com", "key": secret_ref(&tok) } },
            { "kind": kind, "name": format!("{feed} b"), "body": { "missing": secret_ref(&format!("nope.{tag}")) } }
        ],
        "secrets": { tok.clone(): "imported-key" }
    });
    let dry = cfgs.import(&file, ImportMode::Replace, true)?;
    check(dry.created.len() == 2 && cfgs.get(kind, &feed)?.is_none(), "a dry run changes nothing")?;
    let rep = cfgs.import(&file, ImportMode::Replace, false)?;
    check(rep.created.len() == 2 && rep.secrets == vec![tok.clone()], "import creates records and secrets")?;
    check(rep.missing_secrets == vec![format!("nope.{tag}")], "import names missing secrets")?;
    check(cfgs.import(&file, ImportMode::Replace, false)?.unchanged.len() == 2, "re-import changes nothing")?;
    let mut changed = file.clone();
    changed["configs"][0]["body"]["url"] = json!("wss://example.org");
    check(cfgs.import(&changed, ImportMode::Keep, false)?.kept.len() == 1, "keep mode keeps existing records")?;
    let up = cfgs.import(&changed, ImportMode::Replace, false)?;
    check(up.updated.len() == 1 && cfgs.get(kind, &feed)?.unwrap().version == 2, "replace mode updates")?;
    let resolved = cfgs.resolved(kind, &feed)?.unwrap();
    check(resolved["key"] == "imported-key" && resolved["url"] == "wss://example.org", "resolve fills in secrets")?;
    check(cfgs.resolved(kind, &format!("{feed} b")).is_err(), "resolving a missing secret fails")?;
    let export = cfgs.export(Some(kind))?.to_string();
    check(!export.contains("imported-key") && !export.contains("new-value"), "export never holds secret values")?;
    check(export.contains(&tok), "export names the secrets it refers to")?;
    let reimport: serde_json::Value = serde_json::from_str(&export).unwrap();
    check(Configs::new(cfgs.store()).import(&reimport, ImportMode::Replace, false)?.updated.is_empty(), "an export imports back unchanged")?;

    for n in [feed.clone(), format!("{feed} b"), name] {
        cfgs.delete(kind, &n)?;
    }
    cfgs.delete_secret(&tok)?;
    check(cfgs.delete_secret(&secret)? && !cfgs.delete_secret(&secret)?, "delete a secret")?;
    answers_conformance(db, tag)
}

/// Records and secrets belong to their owner: users don't see, change or overwrite each other's
/// or the admin's, and learn only the names of what the admin shares.
pub fn owners_conformance(db: &mut dyn Store, tag: &str) -> Result<(), Status> {
    let kind = "owner_test";
    let (name, secret) = (format!("p{tag}"), format!("owner_test/{tag}"));
    let body = |who: &str| serde_json::json!({ "who": who });
    let vault = Vault::new(MasterKey::from_bytes([3; 32]));
    let owned = |db: &mut dyn Store, owner| -> Result<(Option<serde_json::Value>, usize, Option<String>), Status> {
        db.set_owner(owner)?;
        Ok((db.config_get(kind, &name)?.map(|r| r.body), db.config_list(Some(kind))?.len(), vault.get(db, &secret)?))
    };

    db.set_owner(0)?;
    let before = db.config_list(Some(kind))?.len();
    db.config_put(kind, &name, &body("admin"), None)?;
    vault.put(db, &secret, "admin-key")?;
    check(owned(db, 7)? == (None, 0, None), "a user sees nothing of the admin's")?;
    db.config_put(kind, &name, &body("seven"), Some(0))?;
    vault.put(db, &secret, "seven-key")?;
    check(owned(db, 8)? == (None, 0, None), "a user sees nothing of another user's")?;
    check(!db.config_delete(kind, &name)? && !db.secret_delete(&secret)?, "nor deletes it")?;
    check(owned(db, 7)? == (Some(body("seven")), 1, Some("seven-key".into())), "a user's own record and secret")?;
    check(db.secret_list()?.iter().map(|s| s.name.as_str()).eq([secret.as_str()]), "a user's secrets, by their own names")?;
    check(owned(db, 0)? == (Some(body("admin")), before + 1, Some("admin-key".into())), "the admin's are unchanged")?;
    check(db.secret_list()?.iter().all(|s| !s.name.starts_with('@')), "the admin's list has no one else's")?;
    check(vault.put(db, &format!("@7/{secret}"), "x").is_err(), "no writing into a user's names")?;

    check(!db.config_shared(kind)?.contains(&name), "nothing is shared to start with")?;
    check(db.config_set_shared(kind, &name, true)? && db.config_set_shared(kind, &name, true)?, "share, twice")?;
    check(!db.config_set_shared(kind, "nothing", true)?, "sharing what is not there")?;
    db.set_owner(8)?;
    check(db.config_shared(kind)?.contains(&name), "everyone learns what is shared")?;
    check(db.config_set_shared(kind, &name, false).is_err(), "only the admin shares")?;
    db.set_owner(0)?;
    db.config_set_shared(kind, &name, false)?;
    check(!db.config_shared(kind)?.contains(&name), "sharing can be stopped")?;

    for owner in [7, 0] {
        db.set_owner(owner)?;
        check(db.config_delete(kind, &name)? && db.secret_delete(&secret)?, "clean up")?;
    }
    Ok(())
}

/// AI answers saved for replay.
pub fn answers_conformance(db: &mut dyn Store, tag: &str) -> Result<(), Status> {
    use super::StoredAnswer;
    let source = format!("bot {tag}");
    let conn = format!("brain-{tag}");
    let call = |q: &str, answer: Option<&str>, error: Option<&str>| StoredAnswer {
        id: 0,
        source: source.clone(),
        conn: conn.clone(),
        question_key: q.to_owned(),
        answer: answer.map(str::to_owned),
        error: error.map(str::to_owned),
        created_at: None,
    };
    check(db.ai_answer_find(&conn, "q1")?.is_none(), "no answer before one is saved")?;
    let a = db.ai_answer_add(&call("q1", Some("buy"), None))?;
    let b = db.ai_answer_add(&call("q2", None, Some("timed out")))?;
    let c = db.ai_answer_add(&call("q1", Some("sell ünïcode"), None))?;
    check(a > 0 && b > a && c > b, "answers get increasing ids")?;
    check(db.ai_answer_find(&conn, "q1")?.as_deref() == Some("sell ünïcode"), "the newest answer wins")?;
    check(db.ai_answer_find(&conn, "q2")?.is_none(), "a failed call is no answer")?;
    check(db.ai_answer_find("other", "q1")?.is_none(), "answers belong to their connection")?;
    let all = db.ai_answers_for(&source)?;
    check(all.len() == 3 && all.iter().map(|x| x.id).collect::<Vec<_>>() == vec![a, b, c], "a source's calls, oldest first")?;
    check(all[1].error.as_deref() == Some("timed out") && all[1].answer.is_none(), "a failure keeps its reason")?;
    check(all[0].created_at.is_some(), "an answer has a time")?;
    check(db.ai_answers_for(&format!("none {tag}"))?.is_empty(), "another source has none")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{open, DbConfig};

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_memory() {
        let mut db = open(&DbConfig::from_url("sqlite::memory:").unwrap()).unwrap();
        conformance(&mut *db, "mem").unwrap();
        owners_conformance(&mut *db, "mem").unwrap();
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_file_with_renamed_tables() {
        let dir = std::env::temp_dir().join(format!("ez-sqlite-{}", std::process::id()));
        let path = dir.join("sub/ez.db");
        let url = format!("sqlite://{}?table.users=ez_users&table.bots=ez_bots&journal_mode=WAL", path.display());
        {
            let mut db = open(&DbConfig::from_url(&url).unwrap()).unwrap();
            conformance(&mut *db, "file").unwrap();
            owners_conformance(&mut *db, "file").unwrap();
        }
        // The data is in the file, under the configured names.
        let mut db = open(&DbConfig::from_url(&url).unwrap()).unwrap();
        assert!(db.users().unwrap().iter().any(|u| u.email() == "alice-file@example.com"));
        let conn = rusqlite::Connection::open(&path).unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM ez_users", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unknown_backend_is_explained() {
        let e = open(&DbConfig::from_url("duckdb:///tmp/x").unwrap()).err().unwrap().to_string();
        assert!(e.contains("no database backend 'duckdb'"), "{e}");
    }

    #[test]
    fn settings_schema_lists_backends() {
        let s = crate::db::settings_schema();
        let names: Vec<&str> = s["backends"].as_array().unwrap().iter().map(|b| b["name"].as_str().unwrap()).collect();
        #[cfg(feature = "mysql")]
        assert!(names.contains(&"mysql"));
        #[cfg(feature = "sqlite")]
        assert!(names.contains(&"sqlite"));
        assert_eq!(s["actions"][0]["id"], "test_connection");
        let mysql = s["backends"].as_array().unwrap().iter().find(|b| b["name"] == "mysql");
        if let Some(m) = mysql {
            let pw = m["fields"].as_array().unwrap().iter().find(|f| f["key"] == "password").unwrap();
            assert_eq!(pw["kind"], "secret");
        }
    }

    /// Runs against a real server when one is given, e.g.
    /// `EZTRADING_TEST_MYSQL_URL=mysql://root@127.0.0.1:3306/eztrading_test` (password in
    /// EZTRADING_DB_PASSWORD). The database must exist; the tables are created.
    fn on_server(var: &str) {
        let Ok(url) = std::env::var(var) else {
            eprintln!("{var} is not set; skipped");
            return;
        };
        let mut cfg = DbConfig::from_url(&url).unwrap();
        cfg.init_schema = Some(true);
        let mut db = open(&cfg).unwrap();
        let tag = format!("{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        conformance(&mut *db, &tag).unwrap();
        owners_conformance(&mut *db, &tag).unwrap();
    }

    /// A database from before records had owners keeps them, as the admin's.
    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_records_get_an_owner_on_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE configs (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, name TEXT NOT NULL,
               version INTEGER NOT NULL DEFAULT 1, body TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
               UNIQUE (kind, name));
             CREATE TABLE schema_migrations (id INTEGER NOT NULL PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);
             INSERT INTO schema_migrations VALUES (1, 'a', '2026-01-01 00:00:00');
             INSERT INTO configs (kind, name, version, body, created_at, updated_at)
               VALUES ('k', 'n', 4, '{\"a\":1}', '2026-01-01 00:00:00', '2026-01-02 00:00:00');",
        )
        .unwrap();
        drop(conn);
        let mut db = open(&DbConfig::from_url(&format!("sqlite://{}", path.display())).unwrap()).unwrap();
        let r = db.config_get("k", "n").unwrap().unwrap();
        assert_eq!((r.version, r.body), (4, serde_json::json!({ "a": 1 })));
        db.set_owner(2).unwrap();
        db.config_put("k", "n", &serde_json::json!({}), Some(0)).unwrap();
        assert!(db.config_shared("k").unwrap().is_empty());
    }

    #[cfg(feature = "mysql")]
    #[test]
    fn mysql_server() {
        on_server("EZTRADING_TEST_MYSQL_URL");
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn postgres_server() {
        on_server("EZTRADING_TEST_POSTGRES_URL");
    }
}
