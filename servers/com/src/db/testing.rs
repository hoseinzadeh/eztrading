//! A check that a [`Store`] behaves as EZTrading expects. Every backend that ships runs it (MySQL
//! and PostgreSQL only when a test server is given, see below); a backend written elsewhere can run
//! it too: `com::db::testing::conformance(&mut *store)` on an empty database.

use chrono::NaiveDate;

use super::{transaction, Plan, Plugin, Store, StoredBot, Subscription, User};
use crate::{data::Contents, status::Status};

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
