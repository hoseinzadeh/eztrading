//! SQLite, with `rusqlite` (SQLite is built in, nothing to install).

use std::time::Duration;

use rusqlite::{types::ValueRef, Connection, OpenFlags};

use crate::{
    db::{
        config::DbConfig,
        sql::{SqlDriver, SqlStore},
        store::DbResult,
        value::{Params, Row, Value},
        Store,
    },
    failed,
    status::{ErrorCode, Status},
};

fn err(e: impl ToString) -> Status {
    failed!(e.to_string(), ErrorCode::Database)
}

pub struct Sqlite {
    conn: Connection,
}

/// Open the database file (`path`, or `:memory:`). `options.mode=ro` opens it read-only.
pub fn connect(cfg: &DbConfig) -> DbResult<Sqlite> {
    let path = cfg.path.clone().or_else(|| cfg.database.clone()).ok_or_else(|| {
        err("SQLite needs the database file: set `path`, or use a URL like sqlite:///var/lib/eztrading.db")
    })?;
    let conn = if path == ":memory:" {
        Connection::open_in_memory()
    } else {
        if let Some(dir) = std::path::Path::new(&path).parent() {
            if !dir.as_os_str().is_empty() && cfg.options.get("mode").map(String::as_str) != Some("ro") {
                std::fs::create_dir_all(dir).map_err(|e| err(format!("could not create {}: {e}", dir.display())))?;
            }
        }
        let flags = if cfg.options.get("mode").map(String::as_str) == Some("ro") {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        };
        Connection::open_with_flags(&path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI)
    }
    .map_err(|e| err(format!("could not open the SQLite database {path}: {e}")))?;
    conn.busy_timeout(Duration::from_secs(cfg.connect_timeout.unwrap_or(5))).map_err(err)?;
    conn.execute_batch("PRAGMA foreign_keys = ON").map_err(err)?;
    if let Some(j) = cfg.options.get("journal_mode") {
        if !j.chars().all(|c| c.is_ascii_alphabetic()) {
            return Err(err("journal_mode must be a word such as WAL"));
        }
        conn.query_row(&format!("PRAGMA journal_mode = {j}"), [], |_| Ok(())).map_err(err)?;
    }
    Ok(Sqlite { conn })
}

pub fn open(cfg: &DbConfig) -> DbResult<Box<dyn Store>> {
    let c = cfg.clone();
    let shared_memory = cfg.path.as_deref() == Some(":memory:");
    let mut first = Some(connect(cfg)?);
    // An in-memory database lives as long as its connection: never "reconnect" to an empty one.
    let connector = Box::new(move || match first.take() {
        Some(conn) => Ok(Box::new(conn) as Box<dyn SqlDriver>),
        None if shared_memory => Err(err("the in-memory SQLite database is gone")),
        None => Ok(Box::new(connect(&c)?) as Box<dyn SqlDriver>),
    });
    Ok(Box::new(SqlStore::open(cfg, connector)?))
}

fn bind(stmt: &mut rusqlite::Statement, params: &Params) -> DbResult<()> {
    use rusqlite::types::Value as S;
    for i in 1..=stmt.parameter_count() {
        let Some(name) = stmt.parameter_name(i) else {
            return Err(err("SQLite statements must use :name parameters"));
        };
        let name = name.trim_start_matches([':', '@', '$']).to_owned();
        let v = match crate::db::sql::param(params, &name) {
            Value::Null => S::Null,
            Value::Int(i) => S::Integer(*i),
            Value::Float(f) => S::Real(*f),
            Value::Text(s) => S::Text(s.clone()),
            Value::Bytes(b) => S::Blob(b.clone()),
            Value::Bool(b) => S::Integer(*b as i64),
            Value::Date(d) => S::Text(d.format("%Y-%m-%d").to_string()),
            Value::DateTime(d) => S::Text(d.format("%Y-%m-%d %H:%M:%S").to_string()),
        };
        stmt.raw_bind_parameter(i, v).map_err(err)?;
    }
    Ok(())
}

impl SqlDriver for Sqlite {
    fn execute(&mut self, sql: &str, params: &Params) -> DbResult<u64> {
        let mut stmt = self.conn.prepare_cached(sql).map_err(err)?;
        bind(&mut stmt, params)?;
        Ok(stmt.raw_execute().map_err(err)? as u64)
    }

    fn query(&mut self, sql: &str, params: &Params) -> DbResult<Vec<Row>> {
        let mut stmt = self.conn.prepare_cached(sql).map_err(err)?;
        bind(&mut stmt, params)?;
        let cols: Vec<String> = stmt.column_names().iter().map(|c| c.to_string()).collect();
        let mut rows = stmt.raw_query();
        let mut out = vec![];
        while let Some(r) = rows.next().map_err(err)? {
            let mut values = Vec::with_capacity(cols.len());
            for i in 0..cols.len() {
                values.push(match r.get_ref(i).map_err(err)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(i) => Value::Int(i),
                    ValueRef::Real(f) => Value::Float(f),
                    ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
                    ValueRef::Blob(b) => Value::Bytes(b.to_vec()),
                });
            }
            out.push(Row::new(cols.clone(), values));
        }
        Ok(out)
    }

    fn insert(&mut self, sql: &str, params: &Params) -> DbResult<i64> {
        self.execute(sql, params)?;
        Ok(self.conn.last_insert_rowid())
    }

    fn batch(&mut self, sql: &str) -> DbResult<()> {
        self.conn.execute_batch(sql).map_err(err)
    }
}
