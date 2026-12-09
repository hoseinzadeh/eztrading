//! Building larger bars from smaller ones.

use crate::barsize::BarSize;
use crate::source::Bar;

/// Merges bars (oldest first) into bars of `size`. Each output bar starts at
/// `size.floor()` of its first input; open is the first open, close the last close.
pub fn merge(bars: &[Bar], size: &BarSize) -> Vec<Bar> {
    let mut out: Vec<Bar> = Vec::new();
    for b in bars {
        let start = size.floor(b.time);
        match out.last_mut() {
            Some(cur) if cur.time == start => {
                cur.high = cur.high.max(b.high);
                cur.low = cur.low.min(b.low);
                cur.close = b.close;
                cur.volume += b.volume;
            }
            _ => out.push(Bar { time: start, ..*b }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(time: i64, o: f64, h: f64, l: f64, c: f64, v: f64) -> Bar {
        Bar { time, open: o, high: h, low: l, close: c, volume: v }
    }

    #[test]
    fn merges_minutes_into_hours() {
        let h = BarSize::parse("1h").unwrap();
        let t = 1_796_826_600; // 2026-12-09 14:30 UTC
        let bars = [bar(t, 10.0, 11.0, 9.5, 10.5, 1.0), bar(t + 60, 10.5, 12.0, 10.0, 11.5, 2.0), bar(t + 1800, 11.5, 11.6, 11.0, 11.1, 3.0)];
        let m = merge(&bars, &h);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0], bar(1_796_824_800, 10.0, 12.0, 9.5, 11.5, 3.0));
        assert_eq!(m[1], bar(1_796_828_400, 11.5, 11.6, 11.0, 11.1, 3.0));
    }

    #[test]
    fn merges_days_into_weeks_starting_monday() {
        let w = BarSize::parse("1week").unwrap();
        // 2026-12-04 (Fri), 12-07 (Mon), 12-09 (Wed)
        let bars = [bar(1_796_342_400, 1.0, 1.0, 1.0, 1.0, 1.0), bar(1_796_601_600, 2.0, 3.0, 2.0, 3.0, 1.0), bar(1_796_774_400, 3.0, 4.0, 1.5, 2.5, 1.0)];
        let m = merge(&bars, &w);
        assert_eq!(m.len(), 2);
        assert_eq!(m[1].time, 1_796_601_600);
        assert_eq!((m[1].open, m[1].high, m[1].low, m[1].close, m[1].volume), (2.0, 4.0, 1.5, 2.5, 2.0));
    }
}
