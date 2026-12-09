//! MySQL and MariaDB, with the `mysql` crate.

use std::{collections::HashMap, time::Duration};

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use mysql::{consts::ColumnType, prelude::Queryable, Conn, OptsBuilder, Params, SslOpts};

use crate::{
    db::{
        config::DbConfig,
        sql::{SqlDriver, SqlStore},
        store::DbResult,
        value::{Params as DbParams, Row, Value},
        Store,
    },
    failed,
    status::{ErrorCode, Status},
};

fn err(e: impl ToString) -> Status {
    failed!(e.to_string(), ErrorCode::Database)
}

pub struct MySql {
    conn: Conn,
}

/// Connect as the config says. Extra `options` go to the driver as URL options would
/// (e.g. `socket`, `compress`, `stmt_cache_size`).
pub fn connect(cfg: &DbConfig) -> DbResult<MySql> {
    let extra: HashMap<String, String> = cfg.options.clone().into_iter().collect();
    let mut b = OptsBuilder::new()
        .from_hash_map(&extra)
        .map_err(|e| err(format!("invalid MySQL option: {e}")))?
        .ip_or_hostname(Some(cfg.host.clone().unwrap_or_else(|| "localhost".into())))
        .tcp_port(cfg.port.unwrap_or(3306))
        .user(cfg.user.clone())
        .pass(cfg.password()?)
        .db_name(cfg.database.clone())
        .tcp_connect_timeout(cfg.connect_timeout.map(Duration::from_secs));
    if cfg.tls.as_deref() == Some("require") {
        b = b.ssl_opts(SslOpts::default());
    }
    let conn = Conn::new(b).map_err(|e| err(format!("could not connect to MySQL at {cfg}: {e}")))?;
    Ok(MySql { conn })
}

pub fn open(cfg: &DbConfig) -> DbResult<Box<dyn Store>> {
    let c = cfg.clone();
    Ok(Box::new(SqlStore::open(cfg, Box::new(move || Ok(Box::new(connect(&c)?) as Box<dyn SqlDriver>)))?))
}

fn to_mysql(v: &Value) -> mysql::Value {
    use mysql::Value as M;
    match v {
        Value::Null => M::NULL,
        Value::Int(i) => M::Int(*i),
        Value::Float(f) => M::Double(*f),
        Value::Text(s) => M::Bytes(s.clone().into_bytes()),
        Value::Bytes(b) => M::Bytes(b.clone()),
        Value::Bool(b) => M::Int(*b as i64),
        Value::Date(d) => {
            use chrono::Datelike;
            M::Date(d.year() as u16, d.month() as u8, d.day() as u8, 0, 0, 0, 0)
        }
        Value::DateTime(d) => {
            use chrono::{Datelike, Timelike};
            M::Date(
                d.year() as u16,
                d.month() as u8,
                d.day() as u8,
                d.hour() as u8,
                d.minute() as u8,
                d.second() as u8,
                d.nanosecond() / 1000,
            )
        }
    }
}

fn params(p: &DbParams) -> Params {
    if p.is_empty() {
        Params::Empty
    } else {
        Params::Named(p.iter().map(|(k, v)| (k.as_bytes().to_vec(), to_mysql(v))).collect())
    }
}

fn from_mysql(v: &mysql::Value, ty: ColumnType) -> Value {
    use mysql::Value as M;
    match v {
        M::NULL => Value::Null,
        M::Bytes(b) => match ty {
            ColumnType::MYSQL_TYPE_BLOB
            | ColumnType::MYSQL_TYPE_LONG_BLOB
            | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
            | ColumnType::MYSQL_TYPE_TINY_BLOB => Value::Bytes(b.clone()),
            _ => String::from_utf8(b.clone()).map(Value::Text).unwrap_or_else(|e| Value::Bytes(e.into_bytes())),
        },
        M::Int(i) => Value::Int(*i),
        M::UInt(u) => Value::Int(*u as i64),
        M::Float(f) => Value::Float(*f as f64),
        M::Double(f) => Value::Float(*f),
        M::Date(y, mo, d, h, mi, s, us) => {
            let date = NaiveDate::from_ymd_opt(*y as i32, *mo as u32, *d as u32);
            match (date, ty) {
                (Some(date), ColumnType::MYSQL_TYPE_DATE) => Value::Date(date),
                (Some(date), _) => NaiveTime::from_hms_micro_opt(*h as u32, *mi as u32, *s as u32, *us)
                    .map(|t| Value::DateTime(NaiveDateTime::new(date, t)))
                    .unwrap_or(Value::Date(date)),
                (None, _) => Value::Null, // 0000-00-00
            }
        }
        M::Time(neg, days, h, m, s, _) => {
            let hours = *days as u64 * 24 + *h as u64;
            Value::Text(format!("{}{hours:02}:{m:02}:{s:02}", if *neg { "-" } else { "" }))
        }
    }
}

impl SqlDriver for MySql {
    fn execute(&mut self, sql: &str, p: &DbParams) -> DbResult<u64> {
        self.conn.exec_drop(sql, params(p)).map_err(err)?;
        Ok(self.conn.affected_rows())
    }

    fn query(&mut self, sql: &str, p: &DbParams) -> DbResult<Vec<Row>> {
        let rows: Vec<mysql::Row> = self.conn.exec(sql, params(p)).map_err(err)?;
        Ok(rows
            .iter()
            .map(|r| {
                let cols = r.columns_ref();
                Row::new(
                    cols.iter().map(|c| c.name_str().into_owned()).collect(),
                    (0..cols.len())
                        .map(|i| r.as_ref(i).map(|v| from_mysql(v, cols[i].column_type())).unwrap_or(Value::Null))
                        .collect(),
                )
            })
            .collect())
    }

    fn insert(&mut self, sql: &str, p: &DbParams) -> DbResult<i64> {
        self.conn.exec_drop(sql, params(p)).map_err(err)?;
        Ok(self.conn.last_insert_id() as i64)
    }

    fn batch(&mut self, sql: &str) -> DbResult<()> {
        self.conn.query_drop(sql).map_err(err)
    }
}
