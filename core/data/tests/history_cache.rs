//! Saved provider history for backtests, against a local stand-in of Twelve Data's
//! `/time_series`. No network, no real keys.

use ezt_data::config::ConfigSource;
use ezt_data::keys::{EnvFn, Keys};
use ezt_data::{BarSize, MemoryConfig, Registry, HISTORY_CACHE, RECENT_REUSE_SECS};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

const SECRET: &str = "sk-test-0123456789";
const DAY: i64 = 86_400;
/// 2026-01-01 00:00 UTC, a Thursday.
const JAN1: i64 = 1_767_225_600;

/// Weekday close: 100 + days since Jan 1.
fn close(t: i64) -> f64 {
    100.0 + ((t - JAN1) / DAY) as f64
}

fn weekday(t: i64) -> bool {
    // 1970-01-01 was a Thursday (0); Saturday is 2, Sunday 3.
    !matches!((t / DAY).rem_euclid(7), 2 | 3)
}

/// The query strings of the `/time_series` requests seen.
type Seen = Arc<Mutex<Vec<BTreeMap<String, String>>>>;

/// Daily weekday bars for 2026, newest first, `outputsize` at most, as Twelve Data sends them.
fn stand_in() -> (String, Seen) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen: Seen = Arc::new(Mutex::new(vec![]));
    let log = seen.clone();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            if r.read_line(&mut line).is_err() {
                continue;
            }
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
            }
            let target = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let (path, q) = target.split_once('?').unwrap_or((&target, ""));
            let q: BTreeMap<String, String> = url::form_urlencoded::parse(q.as_bytes()).into_owned().collect();
            let body = if path != "/time_series" {
                json!({"status": "error", "message": "not found"})
            } else if q.get("apikey").map(String::as_str) != Some(SECRET) {
                json!({"code": 401, "message": "**apikey** parameter is incorrect", "status": "error"})
            } else if q["symbol"] == "BAD" {
                json!({"code": 400, "message": "**symbol** BAD not found", "status": "error"})
            } else {
                log.lock().unwrap().push(q.clone());
                let at = |k: &str| chrono::NaiveDateTime::parse_from_str(&q[k], "%Y-%m-%d %H:%M:%S").unwrap().and_utc().timestamp();
                let (lo, hi) = (at("start_date"), at("end_date"));
                let limit: usize = q.get("outputsize").and_then(|s| s.parse().ok()).unwrap_or(30);
                let v: Vec<Value> = (0..365)
                    .map(|d| JAN1 + d * DAY)
                    .filter(|t| weekday(*t) && *t >= lo && *t <= hi)
                    .rev()
                    .take(limit)
                    .map(|t| {
                        let d = chrono::DateTime::from_timestamp(t, 0).unwrap().format("%Y-%m-%d").to_string();
                        let c = close(t);
                        json!({"datetime": d, "open": c.to_string(), "high": (c + 1.0).to_string(), "low": (c - 1.0).to_string(), "close": c.to_string(), "volume": "1000"})
                    })
                    .collect();
                if v.is_empty() {
                    json!({"code": 400, "message": "No data is available on the specified dates.", "status": "error"})
                } else {
                    json!({"meta": {"symbol": q["symbol"], "currency": "USD", "exchange": "NASDAQ"}, "values": v, "status": "ok"})
                }
            };
            let body = body.to_string();
            let mut s = s;
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    (url, seen)
}

fn env(pairs: Vec<(&'static str, String)>) -> EnvFn {
    let m: BTreeMap<String, String> = pairs.into_iter().map(|(a, b)| (a.to_owned(), b)).collect();
    Arc::new(move |n| m.get(n).cloned())
}

/// A registry with the Twelve Data example imported (as a user would), pointed at the stand-in.
fn registry(url: &str, key: bool, limit: u32) -> (Registry, Arc<MemoryConfig>) {
    let config = MemoryConfig::new();
    let mut vars = vec![("TWELVEDATA_API_URL", url.to_owned()), ("EZT_DATA_KEYS", "TWELVEDATA_API_KEY".to_owned())];
    if key {
        vars.push(("TWELVEDATA_API_KEY", SECRET.to_owned()));
    }
    let reg = Registry::new(config.clone(), Keys::new(env(vars)));
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/data-providers/twelvedata.json");
    reg.import_file(&file).unwrap();
    let mut m = reg.export("twelvedata").unwrap();
    m["history"][0]["limit"] = json!(limit);
    reg.save(&m).unwrap();
    (reg, config)
}

fn day() -> BarSize {
    "1day".parse().unwrap()
}

/// `y-m-d` at midnight UTC.
fn date(s: &str) -> i64 {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap().and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp()
}

/// Long after the test ranges, so they are settled.
const NOW: i64 = JAN1 + 360 * DAY;

#[test]
fn a_repeated_backtest_reads_the_saved_history_and_gets_the_same_bars() {
    let (url, seen) = stand_in();
    let (reg, config) = registry(&url, true, 5000);
    let (from, to) = (date("2026-02-02"), date("2026-02-27"));
    let first = reg.history_cached("twelvedata", "AAPL", &day(), from, to, NOW, false).unwrap();
    assert_eq!(first.bars.len(), 20, "four weeks of weekdays");
    assert_eq!((first.fetched, first.from_cache, first.requests), (20, 0, 1));
    assert_eq!(first.meta["exchange"], "NASDAQ");
    assert_eq!(seen.lock().unwrap().len(), 1);

    let again = reg.history_cached("twelvedata", "AAPL", &day(), from, to, NOW, false).unwrap();
    assert_eq!((again.fetched, again.from_cache, again.requests), (0, 20, 0));
    assert_eq!(again.bars, first.bars, "the same bars, in the same order");
    assert_eq!(again.meta["exchange"], "NASDAQ");
    assert_eq!(seen.lock().unwrap().len(), 1, "the provider was not asked again");

    // Saved in the configuration store, one record per provider, symbol and size.
    assert_eq!(config.list(HISTORY_CACHE).unwrap(), vec!["twelvedata/AAPL/1day"]);
    let rec = config.get(HISTORY_CACHE, "twelvedata/AAPL/1day").unwrap().unwrap();
    assert_eq!(rec["bars"].as_array().unwrap().len(), 20);
    assert!(!rec.to_string().contains(SECRET), "no key in the saved history");

    // A part of the saved range needs nothing either.
    let part = reg.history_cached("twelvedata", "AAPL", &day(), date("2026-02-09"), date("2026-02-13"), NOW, false).unwrap();
    assert_eq!((part.bars.len(), part.requests), (5, 0));
    assert_eq!(part.bars[0].close, close(date("2026-02-09")));
}

#[test]
fn a_wider_range_asks_only_for_what_is_missing() {
    let (url, seen) = stand_in();
    let (reg, _) = registry(&url, true, 5000);
    reg.history_cached("twelvedata", "AAPL", &day(), date("2026-02-02"), date("2026-02-27"), NOW, false).unwrap();
    let wide = reg.history_cached("twelvedata", "AAPL", &day(), date("2026-01-26"), date("2026-03-06"), NOW, false).unwrap();
    assert_eq!(wide.bars.len(), 30);
    assert_eq!((wide.from_cache, wide.fetched, wide.requests), (20, 10, 2));
    assert!(wide.bars.windows(2).all(|w| w[0].time < w[1].time));
    let asked: Vec<(String, String)> = seen.lock().unwrap()[1..].iter().map(|q| (q["start_date"].clone(), q["end_date"].clone())).collect();
    assert_eq!(asked, vec![("2026-01-26 00:00:00".into(), "2026-02-01 23:59:59".into()), ("2026-02-27 00:00:01".into(), "2026-03-06 00:00:00".into())]);
}

#[test]
fn a_range_with_no_bars_is_not_asked_for_again() {
    let (url, seen) = stand_in();
    let (reg, _) = registry(&url, true, 5000);
    let weekend = reg.history_cached("twelvedata", "AAPL", &day(), date("2026-02-07"), date("2026-02-08"), NOW, false).unwrap();
    assert!(weekend.bars.is_empty());
    let again = reg.history_cached("twelvedata", "AAPL", &day(), date("2026-02-07"), date("2026-02-08"), NOW, false).unwrap();
    assert!(again.bars.is_empty());
    assert_eq!((again.requests, seen.lock().unwrap().len()), (0, 1));
}

#[test]
fn recent_bars_are_reused_briefly_and_then_asked_for_again() {
    let (url, seen) = stand_in();
    let (reg, _) = registry(&url, true, 5000);
    // "Now" is Friday 2026-03-06 at noon: Thursday's and Friday's bars may still change.
    let now = date("2026-03-06") + 12 * 3600;
    let from = date("2026-02-23");
    let a = reg.history_cached("twelvedata", "AAPL", &day(), from, now, now, false).unwrap();
    assert_eq!(a.bars.len(), 10);
    // The next strategy of a comparison, a little later: the same bars, nothing asked.
    let b = reg.history_cached("twelvedata", "AAPL", &day(), from, now + 90, now + 90, false).unwrap();
    assert_eq!((b.requests, b.from_cache, b.fetched), (0, 10, 0));
    assert_eq!(b.bars, a.bars);
    assert_eq!(seen.lock().unwrap().len(), 1);
    // Later only the unsettled end is asked for again.
    let later = now + RECENT_REUSE_SECS;
    let c = reg.history_cached("twelvedata", "AAPL", &day(), from, later, later, false).unwrap();
    assert_eq!(c.bars, a.bars);
    assert_eq!(c.requests, 1);
    let q = &seen.lock().unwrap()[1];
    assert!(q["start_date"].as_str() > "2026-03-03", "{q:?}");
}

#[test]
fn refresh_editing_the_mapping_or_removing_it_drops_the_saved_history() {
    let (url, seen) = stand_in();
    let (reg, config) = registry(&url, true, 5000);
    let (from, to) = (date("2026-02-02"), date("2026-02-06"));
    reg.history_cached("twelvedata", "AAPL", &day(), from, to, NOW, false).unwrap();
    let r = reg.history_cached("twelvedata", "AAPL", &day(), from, to, NOW, true).unwrap();
    assert_eq!((r.requests, r.fetched, r.from_cache), (1, 5, 0), "refresh asks again");

    // A new description is not a new source of bars; a new history endpoint is.
    let mut m = reg.export("twelvedata").unwrap();
    m["description"] = json!("edited");
    reg.save(&m).unwrap();
    assert_eq!(reg.history_cached("twelvedata", "AAPL", &day(), from, to, NOW, false).unwrap().requests, 0);
    m["history"][0]["query"]["timezone"] = json!("Exchange");
    reg.save(&m).unwrap();
    assert_eq!(reg.history_cached("twelvedata", "AAPL", &day(), from, to, NOW, false).unwrap().requests, 1);
    assert_eq!(seen.lock().unwrap().len(), 3);

    reg.remove("twelvedata").unwrap();
    assert!(config.list(HISTORY_CACHE).unwrap().is_empty(), "its saved history went with it");
}

#[test]
fn saved_history_needs_no_key_but_new_history_does() {
    let (url, _) = stand_in();
    let (with_key, config) = registry(&url, true, 5000);
    let (from, to) = (date("2026-02-02"), date("2026-02-06"));
    with_key.history_cached("twelvedata", "AAPL", &day(), from, to, NOW, false).unwrap();
    // The same database, read without the key.
    let no_key = Registry::new(config.clone(), Keys::new(env(vec![("TWELVEDATA_API_URL", url.clone())])));
    assert_eq!(no_key.history_cached("twelvedata", "AAPL", &day(), from, to, NOW, false).unwrap().bars.len(), 5);
    let e = no_key.history_cached("twelvedata", "MSFT", &day(), from, to, NOW, false).unwrap_err();
    assert!(e.message.contains("TWELVEDATA_API_KEY"), "{}", e.message);
}

#[test]
fn errors_say_what_is_wrong() {
    let (url, _) = stand_in();
    let (reg, config) = registry(&url, true, 5000);
    let (from, to) = (date("2026-02-02"), date("2026-02-06"));
    let e = reg.history_cached("twelvedata", "BAD", &day(), from, to, NOW, false).unwrap_err();
    assert!(e.message.contains("BAD not found"), "{}", e.message);
    assert!(config.list(HISTORY_CACHE).unwrap().is_empty(), "nothing saved for a failed symbol");
    let e = reg.history_cached("twelvedata", "AAPL", &"90s".parse().unwrap(), from, to, NOW, false).unwrap_err();
    assert!(e.message.contains("cannot provide 90s"), "{}", e.message);
    let e = reg.history_cached("nope", "AAPL", &day(), from, to, NOW, false).unwrap_err();
    assert!(e.message.contains("no data provider called `nope`"), "{}", e.message);
    assert!(reg.history_cached("twelvedata", "AAPL", &day(), to, from, NOW, false).is_err());
}

#[test]
fn the_last_n_bars_widen_the_range_past_weekends_and_pages() {
    let (url, seen) = stand_in();
    // Three bars per page, so the provider's paging is used too.
    let (reg, _) = registry(&url, true, 3);
    let now = date("2026-03-09") + 15 * 3600; // a Monday afternoon
    let got = reg.last_bars_cached("twelvedata", "AAPL", &day(), 12, now, false).unwrap();
    assert_eq!(got.bars.len(), 12);
    assert_eq!(got.bars.last().unwrap().time, date("2026-03-06"), "the newest finished bar (Monday's is still forming)");
    assert_eq!(got.bars.first().unwrap().time, date("2026-02-19"));
    let asked = seen.lock().unwrap().len();
    let again = reg.last_bars_cached("twelvedata", "AAPL", &day(), 12, now, false).unwrap();
    assert_eq!(again.bars, got.bars);
    assert!(seen.lock().unwrap().len() - asked <= 1, "only the unsettled end is asked for again");
}
