//! Bar sizes ("1min", "4h", "1day", "1month"...). Nothing here fixes which sizes
//! exist: any count of seconds, minutes, hours, days, weeks or months parses, and
//! each provider mapping says which ones its API serves.

use chrono::{Datelike, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Unit {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
}

impl Unit {
    fn secs(self) -> i64 {
        match self {
            Unit::Second => 1,
            Unit::Minute => 60,
            Unit::Hour => 3_600,
            Unit::Day => 86_400,
            Unit::Week => 7 * 86_400,
            // Calendar months vary; this is only used where an approximate length is enough.
            Unit::Month => 30 * 86_400,
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Unit::Second => "s",
            Unit::Minute => "min",
            Unit::Hour => "h",
            Unit::Day => "day",
            Unit::Week => "week",
            Unit::Month => "month",
        }
    }
}

/// A bar length: `count` units. Written as `30s`, `1min`, `4h`, `1day`, `1week`, `3month`
/// (also `daily`, `weekly`, `monthly`, `hourly`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BarSize {
    pub count: u32,
    pub unit: Unit,
}

impl BarSize {
    pub const fn new(count: u32, unit: Unit) -> Self {
        Self { count, unit }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let t = s.trim().to_ascii_lowercase();
        match t.as_str() {
            "hourly" => return Some(Self::new(1, Unit::Hour)),
            "daily" => return Some(Self::new(1, Unit::Day)),
            "weekly" => return Some(Self::new(1, Unit::Week)),
            "monthly" => return Some(Self::new(1, Unit::Month)),
            _ => (),
        }
        let digits = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
        let count: u32 = if digits == 0 { 1 } else { t[..digits].parse().ok()? };
        let unit = match t[digits..].trim() {
            "s" | "sec" | "secs" | "second" | "seconds" => Unit::Second,
            "m" | "min" | "mins" | "minute" | "minutes" => Unit::Minute,
            "h" | "hr" | "hour" | "hours" => Unit::Hour,
            "d" | "day" | "days" => Unit::Day,
            "w" | "wk" | "week" | "weeks" => Unit::Week,
            "mo" | "mon" | "month" | "months" => Unit::Month,
            _ => return None,
        };
        (count > 0).then_some(Self { count, unit })
    }

    /// Length in seconds (months count as 30 days).
    /// The size that lasts this long, in the largest unit that fits.
    pub fn from_secs(secs: f64) -> Option<Self> {
        let unit = [Unit::Week, Unit::Day, Unit::Hour, Unit::Minute, Unit::Second].into_iter().find(|u| secs % u.secs() as f64 == 0.0)?;
        let count = secs / unit.secs() as f64;
        (count >= 1.0 && count <= u32::MAX as f64).then_some(Self { count: count as u32, unit })
    }

    pub fn secs(&self) -> i64 {
        self.count as i64 * self.unit.secs()
    }

    pub fn is_calendar(&self) -> bool {
        self.unit == Unit::Month
    }

    /// Start of the bar that contains `t` (unix seconds, UTC). Weeks start on Monday,
    /// months on the 1st; everything else is aligned to the epoch.
    pub fn floor(&self, t: i64) -> i64 {
        match self.unit {
            Unit::Month => {
                let d = Utc.timestamp_opt(t, 0).single().map(|d| d.date_naive()).unwrap_or_default();
                let idx = d.year() as i64 * 12 + d.month0() as i64;
                let idx = idx - idx.rem_euclid(self.count as i64);
                let (y, m) = (idx.div_euclid(12) as i32, idx.rem_euclid(12) as u32 + 1);
                NaiveDate::from_ymd_opt(y, m, 1).and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| d.and_utc().timestamp()).unwrap_or(t)
            }
            Unit::Week => {
                // 1970-01-01 was a Thursday; shift so buckets start on Monday.
                let s = self.secs();
                let shift = 3 * 86_400;
                (t + shift).div_euclid(s) * s - shift
            }
            _ => t.div_euclid(self.secs()) * self.secs(),
        }
    }

    /// Start of the bar after the one starting at `start`.
    pub fn next(&self, start: i64) -> i64 {
        match self.unit {
            Unit::Month => self.floor(start + 32 * 86_400 * self.count as i64 - 1).max(start + 1),
            _ => start + self.secs(),
        }
    }

    /// True if bars of this size can be built by merging bars of `smaller`.
    pub fn is_multiple_of(&self, smaller: &BarSize) -> bool {
        if self == smaller {
            return true;
        }
        match (self.unit, smaller.unit) {
            (Unit::Month, Unit::Month) => self.count % smaller.count == 0,
            (Unit::Month, Unit::Day) => smaller.count == 1,
            (Unit::Month, _) => smaller.secs() <= 86_400 && 86_400 % smaller.secs() == 0,
            (_, Unit::Month) => false,
            (Unit::Week, Unit::Week) => self.count % smaller.count == 0,
            (Unit::Week, _) => self.secs() % smaller.secs() == 0 && 86_400 % smaller.secs().min(86_400) == 0 && smaller.secs() <= 86_400,
            _ => self.secs() % smaller.secs() == 0,
        }
    }
}

impl fmt::Display for BarSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.count, self.unit.suffix())
    }
}

impl std::str::FromStr for BarSize {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("`{s}` is not a bar size (examples: 30s, 1min, 15min, 4h, 1day, 1week, 1month)"))
    }
}

impl Serialize for BarSize {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for BarSize {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl schemars::JsonSchema for BarSize {
    fn schema_name() -> String {
        "BarSize".into()
    }
    fn json_schema(_: &mut schemars::gen::SchemaGenerator) -> schemars::schema::Schema {
        let mut s = schemars::schema::SchemaObject {
            instance_type: Some(schemars::schema::InstanceType::String.into()),
            ..Default::default()
        };
        s.string().pattern = Some(r"^\s*(\d+\s*(s|sec|secs|second|seconds|m|min|mins|minute|minutes|h|hr|hour|hours|d|day|days|w|wk|week|weeks|mo|mon|month|months)|hourly|daily|weekly|monthly)\s*$".into());
        s.metadata().description = Some("A bar length such as 1min, 15min, 4h, 1day, 1week or 1month".into());
        s.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &str) -> BarSize {
        s.parse().unwrap()
    }

    #[test]
    fn parses_and_prints() {
        assert_eq!(b("1min").to_string(), "1min");
        assert_eq!(b("5m").to_string(), "5min");
        assert_eq!(b("daily").to_string(), "1day");
        assert_eq!(b("1h"), b("hourly"));
        assert_eq!(b("3mo").to_string(), "3month");
        assert_eq!(b("30s").secs(), 30);
        assert!(BarSize::parse("0min").is_none());
        assert!(BarSize::parse("1fortnight").is_none());
        assert_eq!(serde_json::to_string(&b("4h")).unwrap(), "\"4h\"");
        assert_eq!(serde_json::from_str::<BarSize>("\"1week\"").unwrap(), b("weekly"));
    }

    #[test]
    fn from_a_number_of_seconds() {
        for size in ["30s", "1min", "15min", "4h", "1day", "1week"] {
            assert_eq!(BarSize::from_secs(b(size).secs() as f64), Some(b(size)));
        }
        assert_eq!((BarSize::from_secs(0.0), BarSize::from_secs(f64::NAN)), (None, None));
    }

    #[test]
    fn floors_to_bar_starts() {
        let t = Utc.with_ymd_and_hms(2026, 12, 9, 14, 37, 12).unwrap().timestamp();
        let at = |y, mo, d, h, mi| Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap().timestamp();
        assert_eq!(b("15min").floor(t), at(2026, 12, 9, 14, 30));
        assert_eq!(b("4h").floor(t), at(2026, 12, 9, 12, 0));
        assert_eq!(b("1day").floor(t), at(2026, 12, 9, 0, 0));
        assert_eq!(b("1week").floor(t), at(2026, 12, 7, 0, 0)); // a Monday
        assert_eq!(b("1month").floor(t), at(2026, 12, 1, 0, 0));
        assert_eq!(b("3month").floor(t), at(2026, 10, 1, 0, 0));
        assert_eq!(b("1month").next(at(2026, 12, 1, 0, 0)), at(2027, 1, 1, 0, 0));
        assert_eq!(b("1month").next(at(2027, 1, 1, 0, 0)), at(2027, 2, 1, 0, 0));
    }

    #[test]
    fn multiples() {
        assert!(b("1h").is_multiple_of(&b("15min")));
        assert!(!b("1h").is_multiple_of(&b("45min")));
        assert!(b("1week").is_multiple_of(&b("1day")));
        assert!(b("1month").is_multiple_of(&b("1day")));
        assert!(!b("1month").is_multiple_of(&b("1week")));
        assert!(!b("1day").is_multiple_of(&b("1month")));
    }
}
