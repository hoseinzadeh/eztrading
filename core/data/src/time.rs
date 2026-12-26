//! Reading and writing the many ways APIs write times.

use chrono::{DateTime, LocalResult, NaiveDate, NaiveDateTime, TimeZone};
pub use chrono_tz::Tz;
use serde_json::Value;

const NAIVE: [&str; 6] = ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M"];

fn localize(n: NaiveDateTime, tz: Tz) -> Option<i64> {
    match tz.from_local_datetime(&n) {
        LocalResult::Single(t) => Some(t.timestamp()),
        LocalResult::Ambiguous(a, _) => Some(a.timestamp()),
        LocalResult::None => Some(n.and_utc().timestamp()),
    }
}

/// A date names a day, not an instant: its bar starts at midnight UTC whatever the time zone.
fn day(d: NaiveDate) -> Option<i64> {
    Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp())
}

/// Unix seconds from a number (seconds or milliseconds) or text. `fmt` may be `unix`,
/// `unix_ms` or a strftime pattern; without it the format is detected. Text without an
/// offset is read in `tz`; a plain date is that day at midnight UTC. `utc_date` detects the
/// format too, and keeps only the UTC date.
pub fn parse(v: &Value, fmt: Option<&str>, tz: Tz) -> Option<i64> {
    if fmt == Some("utc_date") {
        return parse(v, None, tz).map(|t| t.div_euclid(86_400) * 86_400);
    }
    let from_number = |x: f64| -> Option<i64> {
        if !x.is_finite() {
            return None;
        }
        Some(match fmt {
            Some("unix_ms") => (x / 1000.0) as i64,
            Some("unix") => x as i64,
            _ if x.abs() > 1e11 => (x / 1000.0) as i64,
            _ => x as i64,
        })
    };
    match v {
        Value::Number(n) => from_number(n.as_f64()?),
        Value::String(s) => {
            let s = s.trim();
            if let Some(f) = fmt.filter(|f| !matches!(*f, "unix" | "unix_ms")) {
                if let Ok(t) = DateTime::parse_from_str(s, f) {
                    return Some(t.timestamp());
                }
                if let Ok(n) = NaiveDateTime::parse_from_str(s, f) {
                    return localize(n, tz);
                }
                if let Ok(d) = NaiveDate::parse_from_str(s, f) {
                    return day(d);
                }
                return None;
            }
            if let Ok(x) = s.parse::<f64>() {
                return from_number(x);
            }
            if let Ok(t) = DateTime::parse_from_rfc3339(s) {
                return Some(t.timestamp());
            }
            for f in NAIVE {
                if let Ok(n) = NaiveDateTime::parse_from_str(s, f) {
                    return localize(n, tz);
                }
            }
            NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().and_then(day)
        }
        _ => None,
    }
}

/// Writes `t` for a request: `unix` (default), `unix_ms` or a strftime pattern in `tz`.
pub fn format(t: i64, fmt: Option<&str>, tz: Tz) -> String {
    match fmt {
        None | Some("unix") => t.to_string(),
        Some("unix_ms") => (t * 1000).to_string(),
        Some(f) => tz.timestamp_opt(t, 0).single().map(|d| d.format(f).to_string()).unwrap_or_else(|| t.to_string()),
    }
}

/// Seconds from a number or `HH:MM:SS` / `D:HH:MM:SS`.
pub fn duration(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_f64().map(|x| x as i64),
        Value::String(s) => {
            let parts: Vec<i64> = s.trim().split(':').map(|p| p.trim().parse().ok()).collect::<Option<_>>()?;
            Some(match parts.as_slice() {
                [s] => *s,
                [m, s] => m * 60 + s,
                [h, m, s] => h * 3600 + m * 60 + s,
                [d, h, m, s] => d * 86_400 + h * 3600 + m * 60 + s,
                _ => return None,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_formats() {
        let utc: Tz = "UTC".parse().unwrap();
        let ny: Tz = "America/New_York".parse().unwrap();
        assert_eq!(parse(&json!(1_700_000_000), None, utc), Some(1_700_000_000));
        assert_eq!(parse(&json!(1_700_000_000_123i64), None, utc), Some(1_700_000_000));
        assert_eq!(parse(&json!("1700000000"), None, utc), Some(1_700_000_000));
        assert_eq!(parse(&json!("2026-12-09"), None, utc), Some(1_796_774_400));
        assert_eq!(parse(&json!("2026-12-09 14:30:00"), None, utc), Some(1_796_826_600));
        assert_eq!(parse(&json!("2026-12-09T09:30:00"), None, ny), Some(1_796_826_600));
        assert_eq!(parse(&json!("2026-12-09T14:30:00Z"), None, ny), Some(1_796_826_600));
        assert_eq!(parse(&json!("09/12/2026"), Some("%d/%m/%Y"), utc), Some(1_796_774_400));
        assert_eq!(parse(&json!("2026-12-09"), None, ny), Some(1_796_774_400), "dates are days, not New York midnights");
        for midnight_in_new_york in [json!("2026-12-09T05:00:00Z"), json!(1_796_792_400_000i64), json!("2026-12-09")] {
            assert_eq!(parse(&midnight_in_new_york, Some("utc_date"), ny), Some(1_796_774_400));
        }
        assert_eq!(format(1_796_826_600, Some("%Y-%m-%d %H:%M"), ny), "2026-12-09 09:30");
        assert_eq!(format(5, Some("unix_ms"), utc), "5000");
        assert_eq!(duration(&json!("01:02:03")), Some(3723));
    }
}
