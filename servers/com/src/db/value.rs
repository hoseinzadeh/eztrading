//! Values passed to and read from a database, independent of the driver.

use chrono::{NaiveDate, NaiveDateTime};

use crate::{
    failed,
    status::{ErrorCode, Status},
};

/// A value bound to a statement parameter or read from a result column.
///
/// Drivers convert to and from their own types; [`Row`]'s getters are lenient about the
/// representation (a MySQL string arrives as bytes, a SQLite date as text, a boolean as 0/1, ...).
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
    Bool(bool),
    Date(NaiveDate),
    DateTime(NaiveDateTime),
}

macro_rules! from_int {
    ($($t:ty),*) => {$(
        impl From<$t> for Value {
            fn from(v: $t) -> Self { Value::Int(v as i64) }
        }
    )*};
}
from_int!(i8, i16, i32, i64, u8, u16, u32);

impl From<f32> for Value {
    fn from(v: f32) -> Self {
        Value::Float(v as f64)
    }
}
impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Value::Float(v)
    }
}
impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}
impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::Text(v)
    }
}
impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::Text(v.to_owned())
    }
}
impl From<&String> for Value {
    fn from(v: &String) -> Self {
        Value::Text(v.clone())
    }
}
impl From<Vec<u8>> for Value {
    fn from(v: Vec<u8>) -> Self {
        Value::Bytes(v)
    }
}
impl From<NaiveDate> for Value {
    fn from(v: NaiveDate) -> Self {
        Value::Date(v)
    }
}
impl From<NaiveDateTime> for Value {
    fn from(v: NaiveDateTime) -> Self {
        Value::DateTime(v)
    }
}
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map(Into::into).unwrap_or(Value::Null)
    }
}
impl<T: Clone + Into<Value>> From<&Option<T>> for Value {
    fn from(v: &Option<T>) -> Self {
        v.clone().into()
    }
}

/// Named statement parameters, written `:name` in statements.
pub type Params = Vec<(&'static str, Value)>;

/// Build [`Params`]: `params! { "id" => 3, "name" => &name }`.
#[macro_export]
macro_rules! db_params {
    () => { Vec::<(&'static str, $crate::db::Value)>::new() };
    ($($k:expr => $v:expr),+ $(,)?) => {
        vec![$(($k, $crate::db::Value::from($v))),+]
    };
}

/// One result row with its column names.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub columns: Vec<String>,
    pub values: Vec<Value>,
}

fn bad(col: &str, want: &str, v: &Value) -> Status {
    failed!(format!("column '{col}': expected {want}, got {v:?}"), ErrorCode::Database)
}

fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::Text(s) => Some(s.clone()),
        Value::Bytes(b) => String::from_utf8(b.clone()).ok(),
        Value::Int(i) => Some(i.to_string()),
        Value::Float(f) => Some(f.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Date(d) => Some(d.format("%Y-%m-%d").to_string()),
        Value::DateTime(d) => Some(d.format("%Y-%m-%d %H:%M:%S").to_string()),
        Value::Null => None,
    }
}

impl Row {
    pub fn new(columns: Vec<String>, values: Vec<Value>) -> Self {
        Self { columns, values }
    }

    /// The value of a column, by name (case-insensitive) or, failing that, `#<index>`.
    pub fn value(&self, col: &str) -> Result<&Value, Status> {
        if let Some(i) = self.columns.iter().position(|c| c.eq_ignore_ascii_case(col)) {
            return Ok(&self.values[i]);
        }
        if let Some(i) = col.strip_prefix('#').and_then(|i| i.parse::<usize>().ok()) {
            if let Some(v) = self.values.get(i) {
                return Ok(v);
            }
        }
        Err(failed!(
            format!("the statement did not return a column named '{col}' (it returned {:?})", self.columns),
            ErrorCode::Database
        ))
    }

    pub fn opt_i64(&self, col: &str) -> Result<Option<i64>, Status> {
        let v = self.value(col)?;
        Ok(match v {
            Value::Null => None,
            Value::Int(i) => Some(*i),
            Value::Bool(b) => Some(*b as i64),
            Value::Float(f) if f.fract() == 0.0 => Some(*f as i64),
            other => Some(
                text_of(other)
                    .and_then(|s| s.trim().parse().ok())
                    .ok_or_else(|| bad(col, "an integer", other))?,
            ),
        })
    }

    pub fn i64(&self, col: &str) -> Result<i64, Status> {
        self.opt_i64(col)?.ok_or_else(|| bad(col, "an integer", &Value::Null))
    }

    pub fn u32(&self, col: &str) -> Result<u32, Status> {
        let i = self.i64(col)?;
        u32::try_from(i).map_err(|_| bad(col, "an unsigned 32-bit integer", &Value::Int(i)))
    }

    pub fn opt_u32(&self, col: &str) -> Result<Option<u32>, Status> {
        self.opt_i64(col)?
            .map(|i| u32::try_from(i).map_err(|_| bad(col, "an unsigned 32-bit integer", &Value::Int(i))))
            .transpose()
    }

    pub fn u8(&self, col: &str) -> Result<u8, Status> {
        let i = self.i64(col)?;
        u8::try_from(i).map_err(|_| bad(col, "a value from 0 to 255", &Value::Int(i)))
    }

    pub fn opt_f64(&self, col: &str) -> Result<Option<f64>, Status> {
        let v = self.value(col)?;
        Ok(match v {
            Value::Null => None,
            Value::Float(f) => Some(*f),
            Value::Int(i) => Some(*i as f64),
            other => Some(
                text_of(other)
                    .and_then(|s| s.trim().parse().ok())
                    .ok_or_else(|| bad(col, "a number", other))?,
            ),
        })
    }

    pub fn opt_f32(&self, col: &str) -> Result<Option<f32>, Status> {
        Ok(self.opt_f64(col)?.map(|f| f as f32))
    }

    pub fn bool(&self, col: &str) -> Result<bool, Status> {
        let v = self.value(col)?;
        match v {
            Value::Bool(b) => Ok(*b),
            Value::Int(i) => Ok(*i != 0),
            other => match text_of(other).as_deref().map(str::trim) {
                Some("1") | Some("t") | Some("true") | Some("TRUE") => Ok(true),
                Some("0") | Some("f") | Some("false") | Some("FALSE") => Ok(false),
                _ => Err(bad(col, "a boolean", other)),
            },
        }
    }

    pub fn opt_string(&self, col: &str) -> Result<Option<String>, Status> {
        let v = self.value(col)?;
        match v {
            Value::Null => Ok(None),
            other => text_of(other).map(Some).ok_or_else(|| bad(col, "text", other)),
        }
    }

    pub fn string(&self, col: &str) -> Result<String, Status> {
        self.opt_string(col)?.ok_or_else(|| bad(col, "text", &Value::Null))
    }

    pub fn opt_bytes(&self, col: &str) -> Result<Option<Vec<u8>>, Status> {
        Ok(match self.value(col)? {
            Value::Null => None,
            Value::Bytes(b) => Some(b.clone()),
            Value::Text(s) => Some(s.clone().into_bytes()),
            other => return Err(bad(col, "bytes", other)),
        })
    }

    pub fn opt_date(&self, col: &str) -> Result<Option<NaiveDate>, Status> {
        let v = self.value(col)?;
        Ok(match v {
            Value::Null => None,
            Value::Date(d) => Some(*d),
            Value::DateTime(d) => Some(d.date()),
            other => {
                let s = text_of(other).ok_or_else(|| bad(col, "a date", other))?;
                let s = s.trim();
                Some(
                    NaiveDate::parse_from_str(s.get(..10).unwrap_or(s), "%Y-%m-%d")
                        .map_err(|_| bad(col, "a date (YYYY-MM-DD)", other))?,
                )
            }
        })
    }

    pub fn date(&self, col: &str) -> Result<NaiveDate, Status> {
        self.opt_date(col)?.ok_or_else(|| bad(col, "a date", &Value::Null))
    }

    pub fn opt_datetime(&self, col: &str) -> Result<Option<NaiveDateTime>, Status> {
        let v = self.value(col)?;
        Ok(match v {
            Value::Null => None,
            Value::DateTime(d) => Some(*d),
            Value::Date(d) => d.and_hms_opt(0, 0, 0),
            other => {
                let s = text_of(other).ok_or_else(|| bad(col, "a date and time", other))?;
                let s = s.trim().replace('T', " ");
                let s = s.trim_end_matches('Z');
                Some(
                    NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
                        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S"))
                        .map_err(|_| bad(col, "a date and time (YYYY-MM-DD HH:MM:SS)", other))?,
                )
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_getters() {
        let r = Row::new(
            vec!["id".into(), "name".into(), "on".into(), "day".into(), "price".into(), "none".into()],
            vec![
                Value::Bytes(b"42".to_vec()),
                Value::Bytes(b"abc".to_vec()),
                Value::Int(1),
                Value::Text("2026-12-09 10:11:12".into()),
                Value::Text("1.5".into()),
                Value::Null,
            ],
        );
        assert_eq!(r.u32("ID").unwrap(), 42);
        assert_eq!(r.string("name").unwrap(), "abc");
        assert!(r.bool("on").unwrap());
        assert_eq!(r.date("day").unwrap(), NaiveDate::from_ymd_opt(2026, 12, 9).unwrap());
        assert_eq!(r.opt_f32("price").unwrap(), Some(1.5));
        assert_eq!(r.opt_u32("none").unwrap(), None);
        assert_eq!(r.u32("#0").unwrap(), 42);
        assert!(r.string("missing").is_err());
        assert_eq!(r.opt_datetime("day").unwrap().unwrap().to_string(), "2026-12-09 10:11:12");
    }
}
