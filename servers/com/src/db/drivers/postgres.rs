//! PostgreSQL, with the `postgres` crate (TLS through native-tls).

use std::time::Duration;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use postgres::{
    config::SslMode,
    types::{ToSql, Type},
    Client, Config, Statement,
};
use postgres_native_tls::MakeTlsConnector;

use crate::{
    db::{
        config::DbConfig,
        sql::{named_to_numbered, param, SqlDriver, SqlStore},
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

/// A PostgreSQL error with the server's own message (the crate's Display only says "db error").
fn pg_err(e: postgres::Error) -> Status {
    match e.as_db_error() {
        Some(d) => {
            let mut m = format!("{}: {}", d.code().code(), d.message());
            if let Some(detail) = d.detail() {
                m += &format!(" ({detail})");
            }
            err(m)
        }
        None => err(e),
    }
}

/// The `postgres` crate drives its connection by blocking the thread it is called on, and tokio
/// refuses that (with a panic) on a thread that belongs to a runtime. Studio and the servers open
/// and use their database from such threads, so there the call is made on a thread of its own
/// while this one waits. Outside a runtime it is made directly.
fn off_runtime<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    if tokio::runtime::Handle::try_current().is_err() {
        return f();
    }
    std::thread::scope(|s| s.spawn(f).join()).unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

pub struct Postgres {
    /// `None` only while the value is dropped.
    client: Option<Client>,
}

impl Drop for Postgres {
    /// Closing the connection blocks too.
    fn drop(&mut self) {
        let client = self.client.take();
        off_runtime(move || drop(client));
    }
}

/// Connect as the config says. `tls` sets the SSL mode (default `prefer`); `options.application_name`
/// and `options.options` go to the server.
pub fn connect(cfg: &DbConfig) -> DbResult<Postgres> {
    let mut c = Config::new();
    c.host(cfg.host.as_deref().unwrap_or("localhost"));
    c.port(cfg.port.unwrap_or(5432));
    if let Some(u) = &cfg.user {
        c.user(u);
    }
    if let Some(p) = cfg.password()? {
        c.password(p);
    }
    if let Some(d) = &cfg.database {
        c.dbname(d);
    }
    if let Some(t) = cfg.connect_timeout {
        c.connect_timeout(Duration::from_secs(t));
    }
    if let Some(a) = cfg.options.get("application_name") {
        c.application_name(a);
    }
    if let Some(o) = cfg.options.get("options") {
        c.options(o);
    }
    c.ssl_mode(match cfg.tls.as_deref() {
        Some("disable") => SslMode::Disable,
        Some("require") => SslMode::Require,
        _ => SslMode::Prefer,
    });
    let tls = native_tls::TlsConnector::new().map_err(err)?;
    let client = off_runtime(|| c.connect(MakeTlsConnector::new(tls)))
        .map_err(|e| err(format!("could not connect to PostgreSQL at {cfg}: {}", pg_err(e))))?;
    Ok(Postgres { client: Some(client) })
}

pub fn open(cfg: &DbConfig) -> DbResult<Box<dyn Store>> {
    let c = cfg.clone();
    Ok(Box::new(SqlStore::open(cfg, Box::new(move || Ok(Box::new(connect(&c)?) as Box<dyn SqlDriver>)))?))
}

fn bad(name: &str, ty: &Type, v: &Value) -> Status {
    err(format!("parameter :{name} is {ty} in the database, but EZTrading has {v:?}"))
}

/// Convert a value to the Rust type PostgreSQL expects for this parameter.
fn to_pg(name: &str, ty: &Type, v: &Value) -> DbResult<Box<dyn ToSql + Sync>> {
    fn int(name: &str, ty: &Type, v: &Value) -> DbResult<Option<i64>> {
        match v {
            Value::Null => Ok(None),
            Value::Int(i) => Ok(Some(*i)),
            Value::Bool(b) => Ok(Some(*b as i64)),
            Value::Text(s) => s.parse().map(Some).map_err(|_| bad(name, ty, v)),
            _ => Err(bad(name, ty, v)),
        }
    }
    fn float(name: &str, ty: &Type, v: &Value) -> DbResult<Option<f64>> {
        match v {
            Value::Null => Ok(None),
            Value::Float(f) => Ok(Some(*f)),
            Value::Int(i) => Ok(Some(*i as f64)),
            _ => Err(bad(name, ty, v)),
        }
    }
    fn conv<T: TryFrom<i64>>(name: &str, ty: &Type, v: &Value) -> DbResult<Option<T>> {
        int(name, ty, v)?.map(|i| T::try_from(i).map_err(|_| bad(name, ty, v))).transpose()
    }
    Ok(match *ty {
        Type::INT2 => Box::new(conv::<i16>(name, ty, v)?),
        Type::INT4 => Box::new(conv::<i32>(name, ty, v)?),
        Type::INT8 => Box::new(int(name, ty, v)?),
        Type::FLOAT4 => Box::new(float(name, ty, v)?.map(|f| f as f32)),
        Type::FLOAT8 => Box::new(float(name, ty, v)?),
        Type::BOOL => Box::new(match v {
            Value::Null => None,
            Value::Bool(b) => Some(*b),
            Value::Int(i) => Some(*i != 0),
            _ => return Err(bad(name, ty, v)),
        }),
        Type::BYTEA => Box::new(match v {
            Value::Null => None,
            Value::Bytes(b) => Some(b.clone()),
            Value::Text(s) => Some(s.clone().into_bytes()),
            _ => return Err(bad(name, ty, v)),
        }),
        Type::DATE => Box::new(match v {
            Value::Null => None,
            Value::Date(d) => Some(*d),
            Value::DateTime(d) => Some(d.date()),
            Value::Text(s) => Some(NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| bad(name, ty, v))?),
            _ => return Err(bad(name, ty, v)),
        }),
        Type::TIMESTAMP => Box::new(match v {
            Value::Null => None,
            Value::DateTime(d) => Some(*d),
            Value::Date(d) => d.and_hms_opt(0, 0, 0),
            _ => return Err(bad(name, ty, v)),
        }),
        _ => Box::new(match v {
            Value::Null => None,
            Value::Text(s) => Some(s.clone()),
            Value::Bytes(b) => Some(String::from_utf8(b.clone()).map_err(|_| bad(name, ty, v))?),
            Value::Int(i) => Some(i.to_string()),
            Value::Float(f) => Some(f.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            Value::Date(d) => Some(d.format("%Y-%m-%d").to_string()),
            Value::DateTime(d) => Some(d.format("%Y-%m-%d %H:%M:%S").to_string()),
        }),
    })
}

fn from_pg(row: &postgres::Row, i: usize) -> DbResult<Value> {
    let ty = row.columns()[i].type_().clone();
    let e = |x: postgres::Error| err(format!("column {}: {x}", row.columns()[i].name()));
    Ok(match ty {
        Type::INT2 => row.try_get::<_, Option<i16>>(i).map_err(e)?.map(|v| Value::Int(v as i64)),
        Type::INT4 => row.try_get::<_, Option<i32>>(i).map_err(e)?.map(|v| Value::Int(v as i64)),
        Type::INT8 => row.try_get::<_, Option<i64>>(i).map_err(e)?.map(Value::Int),
        Type::FLOAT4 => row.try_get::<_, Option<f32>>(i).map_err(e)?.map(|v| Value::Float(v as f64)),
        Type::FLOAT8 => row.try_get::<_, Option<f64>>(i).map_err(e)?.map(Value::Float),
        Type::BOOL => row.try_get::<_, Option<bool>>(i).map_err(e)?.map(Value::Bool),
        Type::BYTEA => row.try_get::<_, Option<Vec<u8>>>(i).map_err(e)?.map(Value::Bytes),
        Type::DATE => row.try_get::<_, Option<NaiveDate>>(i).map_err(e)?.map(Value::Date),
        Type::TIMESTAMP => row.try_get::<_, Option<NaiveDateTime>>(i).map_err(e)?.map(Value::DateTime),
        Type::TIMESTAMPTZ => {
            row.try_get::<_, Option<DateTime<Utc>>>(i).map_err(e)?.map(|d| Value::DateTime(d.naive_utc()))
        }
        _ => row
            .try_get::<_, Option<String>>(i)
            .map_err(|x| err(format!("column {} has a type EZTrading can't read ({ty}); cast it to text in the statement: {x}", row.columns()[i].name())))?
            .map(Value::Text),
    }
    .unwrap_or(Value::Null))
}

/// Prepare a statement and convert the named parameters to the types it asks for.
fn prepare(client: &mut Client, sql: &str, params: &Params) -> DbResult<(Statement, Vec<Box<dyn ToSql + Sync>>)> {
    let (sql, names) = named_to_numbered(sql);
    let stmt = client.prepare(&sql).map_err(pg_err)?;
    let args = names
        .iter()
        .zip(stmt.params())
        .map(|(n, ty)| to_pg(n, ty, param(params, n)))
        .collect::<DbResult<_>>()?;
    Ok((stmt, args))
}

fn refs(args: &[Box<dyn ToSql + Sync>]) -> Vec<&(dyn ToSql + Sync)> {
    args.iter().map(|b| b.as_ref()).collect()
}

impl Postgres {
    /// Use the connection where blocking is allowed.
    fn with<T: Send>(&mut self, f: impl FnOnce(&mut Client) -> DbResult<T> + Send) -> DbResult<T> {
        let client = self.client.as_mut().ok_or_else(|| err("the PostgreSQL connection is closed"))?;
        off_runtime(move || f(client))
    }
}

impl SqlDriver for Postgres {
    fn execute(&mut self, sql: &str, params: &Params) -> DbResult<u64> {
        self.with(|c| {
            let (stmt, args) = prepare(c, sql, params)?;
            c.execute(&stmt, &refs(&args)).map_err(pg_err)
        })
    }

    fn query(&mut self, sql: &str, params: &Params) -> DbResult<Vec<Row>> {
        self.with(|c| {
            let (stmt, args) = prepare(c, sql, params)?;
            c.query(&stmt, &refs(&args)).map_err(pg_err)
        })?
        .iter()
        .map(|r| {
            Ok(Row::new(
                r.columns().iter().map(|c| c.name().to_owned()).collect(),
                (0..r.len()).map(|i| from_pg(r, i)).collect::<DbResult<_>>()?,
            ))
        })
        .collect()
    }

    fn insert(&mut self, sql: &str, params: &Params) -> DbResult<i64> {
        let rows = self.query(sql, params)?;
        rows.first()
            .map(|r| r.i64("#0"))
            .transpose()?
            .ok_or_else(|| err("a PostgreSQL insert must end with RETURNING id"))
    }

    fn batch(&mut self, sql: &str) -> DbResult<()> {
        self.with(|c| c.batch_execute(sql).map_err(pg_err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Connecting blocks; on a runtime's thread that must come back as an answer, not a panic.
    #[test]
    fn connecting_from_a_runtime_thread_answers_instead_of_panicking() {
        // A port that was free a moment ago, so nothing answers there.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cfg = DbConfig { host: Some("127.0.0.1".into()), port: Some(port), connect_timeout: Some(5), ..Default::default() };
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let got = rt.block_on(async { connect(&cfg).map(|_| ()) });
        assert!(got.unwrap_err().to_string().contains("could not connect to PostgreSQL"));
        assert!(connect(&cfg).is_err()); // and the same outside a runtime
    }

    #[test]
    fn a_panic_on_the_other_thread_is_passed_on() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let got = std::panic::catch_unwind(|| rt.block_on(async { off_runtime(|| -> u8 { panic!("boom") }) }));
        assert_eq!(got.unwrap_err().downcast_ref::<&str>(), Some(&"boom"));
    }
}
