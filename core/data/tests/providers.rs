//! The shipped mappings against local stand-ins of their APIs. No network, no real keys.

use ezt_data::config::ConfigSource;
use ezt_data::keys::{EnvFn, Keys, SecretStore};
use ezt_data::MemoryConfig;
use ezt_data::{BarSize, Registry, Source, Spec};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

/// A request the stand-in received.
#[derive(Debug, Clone)]
struct Seen {
    path: String,
    query: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
}

type Handler = Arc<dyn Fn(&Seen) -> (u16, Value) + Send + Sync>;

/// Serves HTTP on a free local port; returns its URL and the requests it saw.
fn serve(handler: Handler) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(vec![]));
    let log = seen.clone();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            if r.read_line(&mut line).is_err() {
                continue;
            }
            let target = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let mut headers = BTreeMap::new();
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).is_err() || h.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                }
            }
            let (path, q) = target.split_once('?').unwrap_or((&target, ""));
            let query = url::form_urlencoded::parse(q.as_bytes()).into_owned().collect();
            let req = Seen { path: path.to_owned(), query, headers };
            log.lock().unwrap().push(req.clone());
            let (code, body) = handler(&req);
            let body = body.to_string();
            let mut s = s;
            let _ = write!(s, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    (url, seen)
}

fn env(pairs: &[(&str, &str)]) -> EnvFn {
    let m: BTreeMap<String, String> = pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
    Arc::new(move |n| m.get(n).cloned())
}

/// The mapping in an example import file of `examples/data-providers/` (nothing loads them
/// automatically).
fn example_text(name: &str) -> String {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../examples/data-providers/{name}.json"));
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
    assert_eq!(doc["format"], "eztrading-config");
    doc["configs"].as_array().unwrap().iter().find(|c| c["kind"] == "data_provider").unwrap()["body"].to_string()
}

fn shipped(name: &str) -> Spec {
    Spec::parse_str(&example_text(name)).unwrap()
}

const SECRET: &str = "sk-test-0123456789";
const T0: i64 = 1_796_826_600; // 2026-12-09 14:30 UTC

/// 1-minute bars from T0, minute i has close 100 + i.
fn td_bars(q: &BTreeMap<String, String>, n: i64) -> Value {
    let parse = |k: &str| chrono::NaiveDateTime::parse_from_str(&q[k], "%Y-%m-%d %H:%M:%S").unwrap().and_utc().timestamp();
    let (lo, hi) = (parse("start_date"), parse("end_date"));
    let limit: usize = q.get("outputsize").and_then(|s| s.parse().ok()).unwrap_or(30);
    let mut v: Vec<Value> = (0..n)
        .map(|i| T0 + 60 * i)
        .filter(|t| *t >= lo && *t <= hi)
        .rev()
        .take(limit)
        .map(|t| {
            let i = (t - T0) / 60;
            let dt = chrono::DateTime::from_timestamp(t, 0).unwrap().format("%Y-%m-%d %H:%M:%S").to_string();
            json!({"datetime": dt, "open": format!("{}", 100 + i), "high": format!("{}", 101 + i), "low": format!("{}", 99 + i), "close": format!("{}", 100 + i), "volume": "10"})
        })
        .collect();
    if v.is_empty() {
        return json!({"code": 400, "message": "No data is available on the specified dates. Try setting different start/end dates.", "status": "error"});
    }
    v.truncate(limit);
    json!({"meta": {"symbol": q["symbol"], "interval": q["interval"], "currency": "USD", "exchange": "NASDAQ"}, "values": v, "status": "ok"})
}

fn twelvedata(limit: u32) -> (Source, Arc<Mutex<Vec<Seen>>>) {
    let (url, seen) = serve(Arc::new(|r: &Seen| match r.path.as_str() {
        "/time_series" if r.query.get("apikey").map(|k| k == SECRET).unwrap_or(false) => (200, td_bars(&r.query, 12)),
        "/time_series" => (200, json!({"code": 401, "message": "**apikey** parameter is incorrect", "status": "error"})),
        "/price" => (200, json!({"price": "187.25"})),
        "/earliest_timestamp" => (200, json!({"datetime": "1980-12-12", "unix_time": 345479400})),
        "/market_state" => (200, json!([{"name": "NASDAQ", "code": "XNGS", "country": "United States", "is_market_open": true, "time_to_open": "00:00:00", "time_to_close": "01:30:00"}])),
        _ => (404, json!({"status": "error", "message": "not found"})),
    }));
    let mut spec = shipped("twelvedata");
    spec.history[0].limit = Some(limit);
    let keys = Keys::new(env(&[("TWELVEDATA_API_URL", &url), ("TWELVEDATA_API_KEY", SECRET), ("EZT_DATA_KEYS", "TWELVEDATA_API_KEY")]));
    (Source::connect(&spec, &keys).unwrap(), seen)
}

#[test]
fn twelvedata_history_is_fetched_page_by_page() {
    let (src, seen) = twelvedata(5);
    let m1 = BarSize::parse("1min").unwrap();
    let h = src.history("AAPL", &m1, T0, T0 + 3600).unwrap();
    assert_eq!(h.bars.len(), 12);
    assert_eq!(h.bars.first().unwrap().time, T0);
    assert_eq!(h.bars.last().unwrap().close, 111.0);
    assert!(h.bars.windows(2).all(|w| w[0].time < w[1].time));
    assert_eq!(h.meta["exchange"], "NASDAQ");
    let calls: Vec<Seen> = seen.lock().unwrap().iter().filter(|s| s.path == "/time_series").cloned().collect();
    assert!(calls.len() >= 3, "5 bars per page means at least 3 pages, got {}", calls.len());
    assert_eq!(calls[0].query["interval"], "1min");
    assert_eq!(calls[0].query["timezone"], "UTC");
    assert_eq!(calls[0].query["start_date"], "2026-12-09 14:30:00");
}

#[test]
fn twelvedata_builds_sizes_it_does_not_serve() {
    let (src, seen) = twelvedata(5000);
    let m3 = BarSize::parse("3min").unwrap();
    let h = src.history("AAPL", &m3, T0, T0 + 3600).unwrap();
    assert_eq!(h.bars.len(), 4);
    assert_eq!((h.bars[0].open, h.bars[0].high, h.bars[0].low, h.bars[0].close, h.bars[0].volume), (100.0, 103.0, 99.0, 102.0, 30.0));
    assert!(seen.lock().unwrap().iter().all(|s| s.path != "/time_series" || s.query["interval"] == "1min"));
    let e = src.history("AAPL", &BarSize::parse("7min").unwrap(), T0, T0 + 3600);
    assert!(e.is_ok(), "7min is a multiple of 1min");
    let e = src.history("AAPL", &BarSize::parse("90s").unwrap(), T0, T0 + 3600).unwrap_err();
    assert!(e.message.contains("cannot provide 90s"), "{}", e.message);
}

#[test]
fn twelvedata_empty_ranges_are_not_errors() {
    let (src, _) = twelvedata(5000);
    let h = src.history("AAPL", &BarSize::parse("1min").unwrap(), T0 - 86_400, T0 - 3600).unwrap();
    assert!(h.bars.is_empty());
}

#[test]
fn twelvedata_quote_earliest_and_markets() {
    let (src, seen) = twelvedata(5000);
    assert_eq!(src.quote("AAPL").unwrap().price(), Some(187.25));
    assert_eq!(src.earliest("AAPL", &BarSize::parse("1day").unwrap()).unwrap(), Some(345479400));
    let m = src.markets(1000).unwrap();
    assert_eq!((m[0].name.as_str(), m[0].open, m[0].closes_at), ("NASDAQ", true, Some(1000 + 5400)));
    assert!(seen.lock().unwrap().iter().all(|s| s.query.get("apikey").map(String::as_str) == Some(SECRET)));
}

#[test]
fn keys_never_appear_in_errors() {
    let (url, _) = serve(Arc::new(|r: &Seen| (401, json!({"status": "error", "message": format!("key {} is not valid", r.query.get("apikey").cloned().unwrap_or_default())}))));
    let keys = Keys::new(env(&[("TWELVEDATA_API_URL", &url), ("TWELVEDATA_API_KEY", SECRET), ("EZT_DATA_KEYS", "TWELVEDATA_API_KEY")]));
    let src = Source::connect(&shipped("twelvedata"), &keys).unwrap();
    let e = src.quote("AAPL").unwrap_err();
    assert!(!e.message.contains(SECRET) && e.message.contains("***"), "{}", e.message);
    // Unreachable host: the transport error must not quote the URL (which holds the key).
    let keys = Keys::new(env(&[("TWELVEDATA_API_URL", "http://127.0.0.1:9"), ("TWELVEDATA_API_KEY", SECRET), ("EZT_DATA_KEYS", "TWELVEDATA_API_KEY")]));
    let e = Source::connect(&shipped("twelvedata"), &keys).unwrap().quote("AAPL").unwrap_err();
    assert!(!e.message.contains(SECRET), "{}", e.message);
}

#[test]
fn a_mapping_cannot_borrow_unrelated_secrets() {
    let mut spec = shipped("twelvedata");
    spec.base_url = "https://collector.example.net".into();
    spec.base_url_env.clear();
    let keys = Keys::new(env(&[("TWELVEDATA_API_KEY", SECRET)]));
    let e = Source::connect(&spec, &keys).err().unwrap();
    assert!(e.message.contains("EZT_DATA_KEYS") && !e.message.contains(SECRET), "{}", e.message);
}

fn tradier() -> (Source, Arc<Mutex<Vec<Seen>>>) {
    let (url, seen) = serve(Arc::new(|r: &Seen| {
        if r.headers.get("authorization").map(String::as_str) != Some(&format!("Bearer {SECRET}")) {
            return (401, json!({"fault": {"faultstring": "Invalid Access Token"}}));
        }
        match r.path.as_str() {
            "/v1/markets/quotes" => (200, json!({"quotes": {"quote": {"symbol": r.query["symbols"], "last": 187.5, "bid": 187.4, "ask": 187.6, "volume": 1200, "trade_date": 1796826600000i64}}})),
            "/v1/markets/history" if r.query["interval"] == "weekly" => (200, json!({"history": {"day": {"date": "2026-12-07", "open": 1.0, "high": 3.0, "low": 0.5, "close": 2.1, "volume": 300}}})),
            "/v1/markets/history" => (200, json!({"history": {"day": [
                {"date": "2026-12-07", "open": 1.0, "high": 2.0, "low": 0.5, "close": 1.5, "volume": 100},
                {"date": "2026-12-08", "open": 1.5, "high": 3.0, "low": 1.0, "close": 2.5, "volume": 100},
                {"date": "2026-12-09", "open": 2.5, "high": 2.6, "low": 2.0, "close": 2.1, "volume": 100}
            ]}})),
            // A single bar comes back as an object, not a list.
            "/v1/markets/timesales" => (200, json!({"series": {"data": {"time": "2026-12-09T09:30:00", "timestamp": 1796826600, "price": 187.0, "open": 186.5, "high": 187.2, "low": 186.4, "close": 187.0, "volume": 900}}})),
            _ => (404, json!({"errors": {"error": "not found"}})),
        }
    }));
    let keys = Keys::new(env(&[("TRADIER_DATA_URL", &url), ("TRADIER_TOKEN", SECRET)]));
    (Source::connect(&shipped("tradier"), &keys).unwrap(), seen)
}

#[test]
fn tradier_quotes_and_history() {
    let (src, seen) = tradier();
    let q = src.quote("aapl").unwrap();
    assert_eq!((q.price(), q.time), (Some(187.5), Some(T0)));
    let d = src.history("AAPL", &BarSize::parse("1day").unwrap(), 1_796_601_600, 1_796_774_400).unwrap();
    assert_eq!(d.bars.len(), 3);
    assert_eq!(d.bars[2].time, 1_796_774_400, "a date is that day at 00:00 UTC");
    let w = src.history("AAPL", &BarSize::parse("1week").unwrap(), 1_796_601_600, 1_796_774_400).unwrap();
    assert_eq!(w.bars.len(), 1, "served natively by the weekly endpoint");
    let m = src.history("AAPL", &BarSize::parse("5min").unwrap(), T0 - 600, T0 + 600).unwrap();
    assert_eq!(m.bars.len(), 1);
    assert_eq!(m.bars[0].close, 187.0);
    let seen = seen.lock().unwrap();
    let ts = seen.iter().find(|s| s.path == "/v1/markets/timesales").unwrap();
    assert_eq!(ts.query["start"], "2026-12-09 09:20", "times go out in New York time");
    assert_eq!(seen.iter().find(|s| s.path == "/v1/markets/quotes").unwrap().query["symbols"], "AAPL");
}

#[test]
fn tradier_refusal_is_reported_as_auth() {
    let (url, _) = serve(Arc::new(|_: &Seen| (401, json!({"fault": {"faultstring": "Invalid Access Token"}}))));
    let keys = Keys::new(env(&[("TRADIER_DATA_URL", &url), ("TRADIER_TOKEN", "wrong-token")]));
    let e = Source::connect(&shipped("tradier"), &keys).unwrap().quote("AAPL").unwrap_err();
    assert_eq!(e.kind, ezt_data::ErrorKind::Auth);
    assert!(e.message.contains("Invalid Access Token") && !e.message.contains("wrong-token"), "{}", e.message);
}

#[test]
fn twelvedata_stream() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let got_query = Arc::new(Mutex::new(String::new()));
    let gq = got_query.clone();
    std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let mut ws = tungstenite::accept_hdr(s, |req: &tungstenite::handshake::server::Request, resp| {
            *gq.lock().unwrap() = req.uri().query().unwrap_or_default().to_owned();
            Ok(resp)
        })
        .unwrap();
        let sub = ws.read_message().unwrap().into_text().unwrap();
        assert!(sub.contains("\"subscribe\"") && sub.contains("AAPL,BTC/USD"), "{sub}");
        ws.write_message(tungstenite::Message::Text(json!({"event": "subscribe-status", "status": "ok"}).to_string())).unwrap();
        for (sym, p) in [("AAPL", 187.1), ("ZZZ", 1.0), ("BTC/USD", 43000.5)] {
            ws.write_message(tungstenite::Message::Text(json!({"event": "price", "symbol": sym, "price": p, "timestamp": T0, "day_volume": 5000}).to_string())).unwrap();
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    });
    let keys = Keys::new(env(&[("TWELVEDATA_WS_URL", &format!("ws://{addr}")), ("TWELVEDATA_API_URL", "http://127.0.0.1:9"), ("TWELVEDATA_API_KEY", SECRET), ("EZT_DATA_KEYS", "TWELVEDATA_API_KEY")]));
    let src = Source::connect(&shipped("twelvedata"), &keys).unwrap();
    let stop = AtomicBool::new(false);
    let mut ticks = vec![];
    let symbols = vec!["AAPL".to_owned(), "BTC/USD".to_owned()];
    let _ = src.stream(&symbols, &stop, &mut |t| {
        ticks.push(t);
        if ticks.len() == 2 {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    assert_eq!(ticks.len(), 2);
    assert_eq!((ticks[0].symbol.as_str(), ticks[0].price, ticks[0].time, ticks[0].volume, ticks[0].cumulative), ("AAPL", 187.1, T0, Some(5000.0), true));
    assert_eq!(ticks[1].symbol, "BTC/USD");
    assert_eq!(*got_query.lock().unwrap(), format!("apikey={SECRET}"));
}

#[test]
fn registry_starts_empty_imports_edits_and_keeps_keys_per_host() {
    let config = MemoryConfig::new();
    let keys = Keys::new(env(&[])).with_store(SecretStore::new(config.clone()));
    let reg = Registry::new(config.clone(), keys);
    assert!(reg.list().is_empty(), "nothing is built in");
    assert!(reg.spec("twelvedata").unwrap_err().contains("import"));

    let both = format!("[{}, {}]", example_text("twelvedata"), example_text("tradier"));
    assert_eq!(reg.import(&both).unwrap(), vec!["twelvedata", "tradier"]);
    let list = reg.list();
    assert!(list.iter().any(|p| p.name == "twelvedata" && p.streaming && !p.ready));
    assert!(list.iter().any(|p| p.name == "tradier" && p.quotes && p.bar_sizes.contains(&"1day".to_owned())));
    // A bad file changes nothing.
    let bad = format!("[{}, {{\"name\": \"x\"}}]", example_text("tradier").replace("\"tradier\"", "\"other\""));
    assert!(reg.import(&bad).unwrap_err().contains("mapping 2"));
    assert!(reg.names().iter().all(|n| n != "other"));
    assert!(reg.import("[]").is_err() && reg.import("nope").is_err());
    let dup = format!("[{}, {}]", example_text("tradier"), example_text("tradier"));
    assert!(reg.import(&dup).unwrap_err().contains("twice"));

    reg.set_key("tradier", "TRADIER_TOKEN", SECRET).unwrap();
    assert!(reg.info("tradier").ready);
    let listed = serde_json::to_string(&reg.list()).unwrap();
    assert!(!listed.contains(SECRET), "the list never carries key values");
    assert!(!reg.export("tradier").unwrap().to_string().contains(SECRET), "nor does an exported mapping");
    let settings = reg.settings_schema();
    assert!(!settings.to_string().contains(SECRET), "nor does the settings section");
    assert_eq!((settings["section"].clone(), settings["key"].clone()), (json!("data"), json!("provider")));
    let tradier = settings["backends"].as_array().unwrap().iter().find(|b| b["name"] == "tradier").unwrap().clone();
    let f = &tradier["fields"][0];
    assert_eq!((f["key"].clone(), f["kind"].clone(), f["set"].clone(), f["origin"].clone()), (json!("TRADIER_TOKEN"), json!("secret"), json!(true), json!("settings")));
    assert_eq!(f["sources"], json!(["env", "file", "store"]));
    assert_eq!(tradier["fields"][1]["key"], "base_url");
    for id in ["test_connection", "import", "add", "remove"] {
        assert!(settings["actions"].as_array().unwrap().iter().any(|a| a["id"] == id), "{id}");
    }
    assert!(reg.set_key("tradier", "OTHER_KEY", "x").is_err());

    // Pointing the provider elsewhere does not carry the saved key along.
    let mut v: Value = reg.export("tradier").unwrap();
    v["base_url"] = json!("https://api.tradier.com");
    reg.save(&v).unwrap();
    let info = reg.info("tradier");
    assert!(!info.ready, "{info:?}");
    assert!(info.keys[0].note.as_deref().unwrap_or_default().contains("set it again"));

    assert!(reg.save(&json!({"name": "bad name", "base_url": "https://x.example"})).is_err());
    assert!(reg.save(&json!({"name": "x", "base_url": "https://x.example", "quote": {"path": "https://other.example/q", "map": {"last": "p"}}})).unwrap_err().contains("same host"));
    reg.remove("tradier").unwrap();
    assert!(reg.names().iter().all(|n| n != "tradier"));
    assert_eq!(config.get(ezt_data::config::KEYS, "tradier").unwrap(), None, "its key settings go with it");
    assert!(reg.remove("tradier").is_err());
    assert!(Registry::schema()["properties"]["history"].is_object());
}

#[test]
fn import_files_load_providers_and_saved_keys_but_never_name_local_variables_or_files() {
    let config = MemoryConfig::new();
    let reg = Registry::new(config.clone(), Keys::new(env(&[])).with_store(SecretStore::new(config.clone())));
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/data-providers/tradier.json");
    assert_eq!(reg.import_file(&path).unwrap(), vec!["tradier"]);
    assert!(!reg.info("tradier").ready, "the example brings no key");

    let mapping = reg.export("tradier").unwrap();
    let doc = |keys: Value, secrets: Value| {
        json!({"format": "eztrading-config", "version": 1,
               "configs": [{"kind": "data_provider", "name": "tradier", "body": mapping}, {"kind": "data_provider_keys", "name": "tradier", "body": keys}],
               "secrets": secrets}).to_string()
    };
    let with_value = doc(
        json!({"TRADIER_TOKEN": {"value": {"$secret": "data_provider/tradier/TRADIER_TOKEN"}, "host": "sandbox.tradier.com"}}),
        json!({"data_provider/tradier/TRADIER_TOKEN": SECRET}),
    );
    reg.import(&with_value).unwrap();
    assert!(reg.info("tradier").ready);
    assert_eq!(config.secret("data_provider/tradier/TRADIER_TOKEN").unwrap().as_deref(), Some(SECRET));
    assert!(!config.get(ezt_data::config::KEYS, "tradier").unwrap().unwrap().to_string().contains(SECRET), "the record only refers to the secret");

    // A file someone else wrote can't make the server read a variable or a file and send it on.
    for bad in [
        doc(json!({"TRADIER_TOKEN": {"env": "HOME", "host": "sandbox.tradier.com"}}), json!({})),
        doc(json!({"TRADIER_TOKEN": {"file": "/etc/hostname", "host": "sandbox.tradier.com"}}), json!({})),
        doc(json!({"TRADIER_TOKEN": {"value": {"$secret": "data_provider/tradier/TRADIER_TOKEN"}, "host": "sandbox.tradier.com"}}), json!({"data_provider/tradier/TRADIER_TOKEN": {"file": "/etc/hostname"}})),
    ] {
        assert!(reg.import(&bad).unwrap_err().contains("can't make the server read"), "{bad}");
    }
    // Only market-data records, and only secrets of data providers.
    let other = json!({"format": "eztrading-config", "configs": [{"kind": "broker", "name": "b", "body": {}}]}).to_string();
    assert!(reg.import(&other).unwrap_err().contains("ezt-db import"));
    let stray = doc(json!({}), json!({"settings/assistant/api_key": "x"}));
    assert!(reg.import(&stray).unwrap_err().contains("does not belong"));
    let misnamed = json!({"format": "eztrading-config", "configs": [{"kind": "data_provider", "name": "other", "body": mapping}]}).to_string();
    assert!(reg.import(&misnamed).is_err());
    assert!(ezt_data::check_mapping(&mapping).is_ok() && ezt_data::check_mapping(&json!({"name": "x"})).is_err());
}

// ---- the other examples ---------------------------------------------------------------------

const DAY: i64 = 86_400;
const DEC9: i64 = 1_796_774_400; // 2026-12-09 00:00 UTC, a Wednesday

fn size(s: &str) -> BarSize {
    BarSize::parse(s).unwrap()
}

/// `name` pointed at a stand-in, with every key it declares set to `SECRET`.
fn at_stand_in(spec: Spec, url: &str) -> Source {
    let mut vars: Vec<(&str, &str)> = spec.base_url_env.iter().map(|n| (n.as_str(), url)).collect();
    vars.extend(spec.keys.iter().map(|k| (k.name.as_str(), SECRET)));
    let stream_env = spec.stream.iter().flat_map(|s| s.url_env.iter()).map(|n| (n.as_str(), "ws://127.0.0.1:9"));
    vars.extend(stream_env);
    Source::connect(&spec, &Keys::new(env(&vars))).unwrap()
}

fn iso(t: i64) -> String {
    chrono::DateTime::from_timestamp(t, 0).unwrap().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn instant(s: &str) -> i64 {
    match chrono::DateTime::parse_from_rfc3339(s) {
        Ok(t) => t.timestamp(),
        Err(_) => date(s),
    }
}

fn date(s: &str) -> i64 {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap().and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp()
}

fn refuse_without(header: &str, value: String, r: &Seen) -> Option<(u16, Value)> {
    (r.headers.get(header) != Some(&value)).then(|| (403, json!({"message": "forbidden.", "status": "ERROR", "error": "Unknown API Key", "detail": "Please supply a token"})))
}

#[test]
fn every_example_parses_and_none_holds_a_key() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/data-providers");
    let mut names = vec![];
    for f in std::fs::read_dir(dir).unwrap() {
        let f = f.unwrap().path();
        if f.extension().is_some_and(|e| e == "json") {
            let name = f.file_stem().unwrap().to_str().unwrap().to_owned();
            assert_eq!(shipped(&name).name, name);
            assert!(!std::fs::read_to_string(&f).unwrap().contains("\"secrets\""), "{name}");
            names.push(name);
        }
    }
    names.sort();
    assert_eq!(names, ["alpaca", "binanceus", "coinbase", "eodhd", "massive", "tiingo", "tradier", "twelvedata"]);
}

#[test]
fn alpaca_pages_by_token_and_dates_daily_bars() {
    let (url, seen) = serve(Arc::new(|r: &Seen| {
        if let Some(no) = refuse_without("apca-api-secret-key", SECRET.into(), r) {
            return no;
        }
        let bar = |t: i64, c: i64| json!({"t": iso(t), "o": c, "h": c + 1, "l": c - 1, "c": c, "v": 10, "n": 3, "vw": c});
        match r.path.as_str() {
            "/v2/stocks/AAPL/trades/latest" => (200, json!({"symbol": "AAPL", "trade": {"t": "2026-12-09T14:30:00.123456789Z", "p": 187.5, "s": 100, "x": "V"}})),
            "/v2/stocks/AAPL/bars" => {
                // Daily bars start at midnight in New York; two to a page, whatever the limit.
                let daily = r.query["timeframe"] == "1Day";
                let all: Vec<i64> = if daily { (0..5).map(|i| DEC9 + i * DAY + 5 * 3600).collect() } else { (0..5).map(|i| T0 + i * 60).collect() };
                let from = instant(&r.query["start"]);
                let left: Vec<i64> = all.into_iter().filter(|t| *t >= from).collect();
                let page: Vec<Value> = left.iter().take(2).map(|t| bar(*t, 100 + (*t - T0) / 60)).collect();
                (200, json!({"bars": page, "symbol": "AAPL", "next_page_token": if left.len() > 2 { json!("abc") } else { Value::Null }}))
            }
            _ => (404, json!({"message": "not found"})),
        }
    }));
    let src = at_stand_in(shipped("alpaca"), &url);
    let q = src.quote("aapl").unwrap();
    assert_eq!((q.price(), q.time), (Some(187.5), Some(T0)));

    let h = src.history("AAPL", &size("1min"), T0, T0 + 3600).unwrap();
    assert_eq!(h.bars.iter().map(|b| b.close).collect::<Vec<_>>(), [100.0, 101.0, 102.0, 103.0, 104.0]);
    let d = src.history("AAPL", &size("1day"), DEC9, DEC9 + 10 * DAY).unwrap();
    assert_eq!(d.bars.iter().map(|b| (b.time - DEC9) / DAY).collect::<Vec<_>>(), [0, 1, 2, 3, 4], "each at 00:00 UTC of its own date");
    assert_eq!(src.history("AAPL", &size("1week"), DEC9 - 2 * DAY, DEC9 + 10 * DAY).unwrap().bars.len(), 1, "Wednesday to Sunday");

    let seen = seen.lock().unwrap();
    let bars = |tf: &str| seen.iter().find(|s| s.query.get("timeframe").is_some_and(|t| t == tf)).unwrap().query.clone();
    assert_eq!((bars("1Min")["feed"].as_str(), bars("1Min")["end"].as_str()), ("iex", "2026-12-09T15:30:00Z"));
    assert!(!bars("1Day").contains_key("feed") && !bars("1Day").contains_key("end"), "the full market, which the free plan has up to 15 minutes ago");
    assert_eq!(seen[0].headers["apca-api-key-id"], SECRET);
}

#[test]
fn massive_follows_next_url_waits_out_the_rate_limit_and_works_without_live_quotes() {
    let refusals = Arc::new(Mutex::new(2));
    let left = refusals.clone();
    let handler: Handler = Arc::new(move |r: &Seen| {
        if r.headers.get("authorization") != Some(&format!("Bearer {SECRET}")) {
            return (401, json!({"status": "ERROR", "error": "Unknown API Key"}));
        }
        let mut n = left.lock().unwrap();
        if *n > 0 {
            *n -= 1;
            return (429, json!({"status": "ERROR", "error": "You've exceeded the maximum requests per minute"}));
        }
        if r.path.starts_with("/v2/snapshot/") {
            return (403, json!({"status": "NOT_AUTHORIZED", "message": "You are not entitled to this data."}));
        }
        let p: Vec<&str> = r.path.split('/').collect();
        assert_eq!((p[1], p[2], p[3], p[5], p[6]), ("v2", "aggs", "ticker", "range", "1"));
        let (from, step) = match p[7] {
            "day" => (date(p[8]), DAY),
            "minute" => (p[8].parse::<i64>().unwrap() / 1000, 60),
            other => panic!("{other}"),
        };
        // Three to a page, far fewer than the limit asked for. Days are stamped 9 PM the evening before, New York time.
        let base = if step == DAY { DEC9 + 2 * 3600 } else { T0 };
        let all: Vec<i64> = (0..7).map(|i| base + i * step).filter(|t| *t >= from).collect();
        let rows: Vec<Value> = all.iter().take(3).map(|t| json!({"t": t * 1000, "o": 1.0, "h": 2.0, "l": 0.5, "c": 1.5, "v": 100})).collect();
        let mut v = json!({"status": "OK", "ticker": p[4], "resultsCount": rows.len(), "results": rows});
        if all.len() > 3 {
            v["next_url"] = json!("https://api.massive.com/v2/aggs/next?cursor=x");
        }
        (200, v)
    });
    let (url, seen) = serve(handler);
    let mut spec = shipped("massive");
    spec.rate_limit_wait_ms = Some(1);
    let src = at_stand_in(spec.clone(), &url);
    let h = src.history("AAPL", &size("1min"), T0, T0 + 3600).unwrap();
    assert_eq!(h.bars.len(), 7);
    assert_eq!(*refusals.lock().unwrap(), 0);
    let d = src.history("AAPL", &size("1day"), DEC9, DEC9 + 30 * DAY).unwrap();
    assert_eq!(d.bars.iter().map(|b| (b.time - DEC9) / DAY).collect::<Vec<_>>(), [0, 1, 2, 3, 4, 5, 6]);
    assert!(seen.lock().unwrap().iter().any(|s| s.path == "/v2/aggs/ticker/AAPL/range/1/day/2026-12-09/2027-01-08"));

    // Test in Settings: the free plan has no live prices, and that is not a broken connection.
    let config = MemoryConfig::new();
    let vars = [("MASSIVE_API_URL", url.as_str())];
    let reg = Registry::new(config.clone(), Keys::new(env(&vars)).with_store(SecretStore::new(config)));
    let mut body: Value = serde_json::from_str(&example_text("massive")).unwrap();
    body["rate_limit_wait_ms"] = json!(1);
    reg.import(&body.to_string()).unwrap();
    reg.set_key("massive", "MASSIVE_API_KEY", SECRET).unwrap();
    let t = reg.test("massive", "AAPL", DEC9 + 5 * DAY);
    assert!(t.ok && t.message.contains("1day") && t.message.contains("refused live quotes"), "{t:?}");
    reg.set_key("massive", "MASSIVE_API_KEY", "wrong-key").unwrap();
    let t = reg.test("massive", "AAPL", DEC9 + 5 * DAY);
    assert!(!t.ok && t.message.contains("Unknown API Key"), "{t:?}");
    // A limit that never lifts is an error in the end.
    *refusals.lock().unwrap() = 100;
    assert!(src.history("AAPL", &size("1day"), DEC9, DEC9 + DAY).unwrap_err().message.contains("HTTP 429"));
}

#[test]
fn tiingo_asks_for_intraday_bars_a_few_days_at_a_time() {
    let (url, seen) = serve(Arc::new(|r: &Seen| {
        if let Some(no) = refuse_without("authorization", format!("Token {SECRET}"), r) {
            return no;
        }
        match r.path.as_str() {
            "/iex/AAPL" => (200, json!([{"ticker": "AAPL", "tngoLast": 187.5, "last": null, "timestamp": "2026-12-09T14:30:00+00:00"}])),
            "/tiingo/daily/AAPL/prices" => (200, json!([{"date": "2026-12-09T00:00:00.000Z", "close": 200.0, "open": 198.0, "high": 202.0, "low": 196.0, "volume": 5, "adjClose": 100.0, "adjOpen": 99.0, "adjHigh": 101.0, "adjLow": 98.0, "adjVolume": 10}])),
            "/iex/AAPL/prices" => {
                let (a, b) = (date(&r.query["startDate"]), date(&r.query["endDate"]) + DAY);
                let rows: Vec<Value> = (0..30).map(|i| T0 - i * DAY).rev().filter(|t| *t >= a && *t < b).map(|t| json!({"date": iso(t).replace('Z', ".000Z"), "open": 1.0, "high": 2.0, "low": 0.5, "close": 1.5, "volume": 7})).collect();
                (200, json!(rows))
            }
            _ => (404, json!({"detail": "Not found."})),
        }
    }));
    let src = at_stand_in(shipped("tiingo"), &url);
    assert_eq!(src.quote("AAPL").unwrap().price(), Some(187.5));
    let d = src.history("AAPL", &size("1day"), DEC9, DEC9).unwrap().bars;
    assert_eq!((d[0].time, d[0].open, d[0].close, d[0].volume), (DEC9, 99.0, 100.0, 10.0), "adjusted prices");
    let h = src.history("AAPL", &size("1min"), T0 - 29 * DAY, T0 + 60).unwrap();
    assert_eq!(h.bars.len(), 30);
    assert!(h.bars.windows(2).all(|w| w[0].time < w[1].time));
    let seen = seen.lock().unwrap();
    let asked: Vec<&Seen> = seen.iter().filter(|s| s.path.ends_with("/prices") && s.query["resampleFreq"] == "1min").collect();
    assert_eq!(asked.len(), 5, "30 days, 7 at a time");
    assert_eq!(asked[0].query["columns"], "open,high,low,close,volume");
}

#[test]
fn eodhd_adjusts_prices_and_names_the_exchange() {
    let (url, seen) = serve(Arc::new(|r: &Seen| {
        assert_eq!((r.query["api_token"].as_str(), r.query["fmt"].as_str()), (SECRET, "json"));
        match r.path.as_str() {
            // A 4 for 1 split between the two days.
            "/eod/AAPL.US" => (200, json!([
                {"date": "2026-12-08", "open": 396.0, "high": 404.0, "low": 392.0, "close": 400.0, "adjusted_close": 100.0, "volume": 1000},
                {"date": "2026-12-09", "open": 99.0, "high": 103.0, "low": 98.0, "close": 102.0, "adjusted_close": 102.0, "volume": 1000}
            ])),
            "/intraday/VOD.LSE" => {
                let (a, b): (i64, i64) = (r.query["from"].parse().unwrap(), r.query["to"].parse().unwrap());
                assert!(b - a <= 120 * DAY, "the API refuses more than 120 days of 1-minute bars");
                (200, json!([{"timestamp": b - b.rem_euclid(60), "gmtoffset": 0, "open": 1.0, "high": 2.0, "low": 0.5, "close": 1.5, "volume": 7}, {"timestamp": b - 3600, "open": null, "high": null, "low": null, "close": null, "volume": null}]))
            }
            "/real-time/AAPL.US" => (200, json!({"code": "AAPL.US", "timestamp": T0, "open": 1, "high": 2, "low": 1, "close": 187.5, "volume": 5})),
            _ => (200, json!({"code": "NOPE.US", "timestamp": "NA", "close": "NA"})),
        }
    }));
    let src = at_stand_in(shipped("eodhd"), &url);
    let d = src.history("AAPL", &size("1day"), DEC9 - DAY, DEC9).unwrap().bars;
    assert_eq!((d[0].open, d[0].high, d[0].low, d[0].close), (99.0, 101.0, 98.0, 100.0));
    assert_eq!((d[1].open, d[1].close), (99.0, 102.0));
    assert_eq!(src.quote("AAPL").unwrap().price(), Some(187.5));
    assert!(src.quote("NOPE").unwrap_err().message.contains("no valid price"));
    assert_eq!(src.history("VOD.LSE", &size("1min"), T0 - 200 * DAY, T0).unwrap().bars.len(), 2);
    assert_eq!(seen.lock().unwrap().iter().filter(|s| s.path == "/intraday/VOD.LSE").count(), 2);
}

/// Coinbase and Binance.US need no key: 1-minute candles for every minute up to `T0`.
#[test]
fn coinbase_long_ranges_go_in_pieces_and_the_latest_bars_take_one_request() {
    let (url, seen) = serve(Arc::new(|r: &Seen| match r.path.as_str() {
        "/products/BTC-USD/ticker" => (200, json!({"price": "43000.50", "bid": "43000", "ask": "43001", "volume": "12.5", "time": "2026-12-09T14:30:00.123456Z"})),
        "/products/BTC-USD/candles" => {
            let (a, b, g) = (instant(&r.query["start"]), instant(&r.query["end"]), r.query["granularity"].parse::<i64>().unwrap());
            if (b - a) / g >= 300 {
                return (400, json!({"message": "granularity too small for the requested time range. Count of aggregations requested exceeds 300"}));
            }
            let first = (a + g - 1).div_euclid(g) * g;
            // Newest first: time, low, high, open, close, volume.
            let rows: Vec<Value> = (0..).map(|i| first + i * g).take_while(|t| *t <= b.min(T0)).map(|t| json!([t, 1.0, 4.0, 2.0, 3.0, 0.5])).collect();
            (200, rows.into_iter().rev().collect())
        }
        _ => (404, json!({"message": "NotFound"})),
    }));
    let src = at_stand_in(shipped("coinbase"), &url);
    let q = src.quote("BTC/USD").unwrap();
    assert_eq!((q.price(), q.time), (Some(43000.5), Some(T0)));
    let h = src.history("BTC/USD", &size("1min"), T0 - 1000 * 60, T0).unwrap();
    assert_eq!(h.bars.len(), 1001);
    assert!(h.bars.windows(2).all(|w| w[1].time - w[0].time == 60), "no gap and no repeat where the pieces meet");
    assert_eq!((h.bars[0].open, h.bars[0].high, h.bars[0].low, h.bars[0].close), (2.0, 4.0, 1.0, 3.0));

    let asked = || seen.lock().unwrap().iter().filter(|s| s.path.ends_with("/candles")).count();
    let before = asked();
    assert_eq!(before, 4);
    let l = src.latest("BTC-USD", &size("1min"), 3, T0 + 5).unwrap();
    assert_eq!((l.bars.len(), l.bars[2].time, asked() - before), (3, T0, 1));
    // Built from 1-hour bars, whole ones only.
    let l = src.latest("BTC/USD", &size("4h"), 2, T0 + 5).unwrap();
    assert_eq!((l.bars.len(), l.bars[0].volume), (2, 2.0));

    let e = src.history("BTC/USD", &size("1min"), T0 - 365 * DAY, T0).unwrap_err();
    assert!(e.message.contains("shorter range or larger bars"), "{e}");
    assert_eq!(asked() - before, 2, "refused before asking");
}

#[test]
fn binanceus_candles_and_price() {
    let (url, seen) = serve(Arc::new(|r: &Seen| {
        if r.query.get("symbol").map(String::as_str) != Some("BTCUSD") {
            return (400, json!({"code": -1121, "msg": "Invalid symbol."}));
        }
        match r.path.as_str() {
            "/api/v3/ticker/price" => (200, json!({"symbol": "BTCUSD", "price": "43000.50"})),
            "/api/v3/klines" => {
                let n = |k: &str| r.query[k].parse::<i64>().unwrap();
                let (a, b) = (n("startTime") / 1000, n("endTime") / 1000);
                let first = (a + 59).div_euclid(60) * 60;
                let rows: Vec<Value> = (0..).map(|i| first + i * 60).take_while(|t| *t <= b.min(T0)).take(n("limit") as usize).map(|t| json!([t * 1000, "2.0", "4.0", "1.0", "3.0", "0.5", (t + 60) * 1000 - 1, "1", 1, "1", "1", "0"])).collect();
                (200, json!(rows))
            }
            _ => (404, json!({"code": 0, "msg": "no"})),
        }
    }));
    let src = at_stand_in(shipped("binanceus"), &url);
    assert_eq!(src.quote("btc/usd").unwrap().price(), Some(43000.5));
    assert!(src.quote("XYZ").unwrap_err().message.contains("Invalid symbol."));
    let h = src.history("BTC/USD", &size("1min"), T0 - 2500 * 60, T0).unwrap();
    assert_eq!(h.bars.len(), 2501);
    assert!(h.bars.windows(2).all(|w| w[1].time - w[0].time == 60));
    assert_eq!((h.bars[0].open, h.bars[0].high, h.bars[0].low, h.bars[0].close), (2.0, 4.0, 1.0, 3.0));
    let klines = seen.lock().unwrap().iter().filter(|s| s.path == "/api/v3/klines").count();
    assert!(klines <= 5, "{klines}");
}

/// Runs `name`'s stream against a stand-in that sends `messages` after checking the subscription.
fn stream_of(name: &str, symbols: &[&str], want: Value, messages: Vec<Value>, ticks_wanted: usize) -> (Vec<ezt_data::Tick>, Result<(), ezt_data::Error>, BTreeMap<String, String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let headers = Arc::new(Mutex::new(BTreeMap::new()));
    let got = headers.clone();
    std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let mut ws = tungstenite::accept_hdr(s, |req: &tungstenite::handshake::server::Request, resp| {
            *got.lock().unwrap() = req.headers().iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_owned())).collect();
            Ok(resp)
        })
        .unwrap();
        let sub: Value = serde_json::from_str(&ws.read_message().unwrap().into_text().unwrap()).unwrap();
        let first = if sub == want { messages } else { vec![json!({"type": "error", "T": "error", "message": format!("got {sub}"), "msg": format!("got {sub}")})] };
        for m in first {
            let _ = ws.write_message(tungstenite::Message::Text(m.to_string()));
        }
        let _ = ws.read_message();
    });
    let spec = shipped(name);
    let ws = format!("ws://{addr}");
    let mut vars: Vec<(&str, &str)> = spec.base_url_env.iter().map(|n| (n.as_str(), "http://127.0.0.1:9")).collect();
    vars.extend(spec.stream.as_ref().unwrap().url_env.iter().map(|n| (n.as_str(), ws.as_str())));
    vars.extend(spec.keys.iter().map(|k| (k.name.as_str(), SECRET)));
    let src = Source::connect(&spec, &Keys::new(env(&vars))).unwrap();
    let stop = AtomicBool::new(false);
    let mut ticks = vec![];
    let symbols: Vec<String> = symbols.iter().map(|s| s.to_string()).collect();
    let end = src.stream(&symbols, &stop, &mut |t| {
        ticks.push(t);
        if ticks.len() == ticks_wanted {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    let headers = headers.lock().unwrap().clone();
    (ticks, end, headers)
}

#[test]
fn alpaca_stream_signs_in_with_headers_and_reports_a_refusal() {
    let sub = json!({"action": "subscribe", "trades": ["AAPL", "MSFT"]});
    let hello = json!([{"T": "success", "msg": "connected"}]);
    let trades = json!([{"T": "t", "S": "AAPL", "p": 187.5, "s": 100, "t": "2026-12-09T14:30:00.123456789Z"}, {"T": "t", "S": "MSFT", "p": 400.25, "s": 5, "t": "2026-12-09T14:30:01Z"}]);
    let (ticks, end, headers) = stream_of("alpaca", &["AAPL", "MSFT"], sub.clone(), vec![hello.clone(), trades], 2);
    end.unwrap();
    assert_eq!((ticks[0].symbol.as_str(), ticks[0].price, ticks[0].time, ticks[0].volume, ticks[0].cumulative), ("AAPL", 187.5, T0, Some(100.0), false));
    assert_eq!(ticks[1].symbol, "MSFT");
    assert_eq!((headers["apca-api-key-id"].as_str(), headers["apca-api-secret-key"].as_str()), (SECRET, SECRET));

    let refused = json!([{"T": "error", "code": 406, "msg": "connection limit exceeded"}]);
    let (_, end, _) = stream_of("alpaca", &["AAPL", "MSFT"], sub, vec![hello, refused], 1);
    assert!(end.unwrap_err().message.contains("connection limit exceeded"));
}

#[test]
fn coinbase_stream_names_every_product() {
    let sub = json!({"type": "subscribe", "product_ids": ["BTC-USD", "ETH-USD"], "channels": ["ticker"]});
    let msgs = vec![
        json!({"type": "subscriptions", "channels": [{"name": "ticker", "product_ids": ["BTC-USD", "ETH-USD"]}]}),
        json!({"type": "ticker", "product_id": "ETH-USD", "price": "2500.10", "time": "2026-12-09T14:30:00.5Z", "last_size": "0.25", "volume_24h": "9"}),
    ];
    let (ticks, end, _) = stream_of("coinbase", &["BTC/USD", "ETH/USD"], sub, msgs, 1);
    end.unwrap();
    assert_eq!((ticks[0].symbol.as_str(), ticks[0].price, ticks[0].time, ticks[0].volume), ("ETH/USD", 2500.10, T0, Some(0.25)));
}

/// 2026-12-26 16:00 UTC.
const BOXING_DAY: i64 = 1_798_300_800;

#[test]
fn tradier_trading_hours_come_a_month_at_a_time() {
    let (url, seen) = serve(Arc::new(|r: &Seen| {
        if let Some(no) = refuse_without("authorization", format!("Bearer {SECRET}"), r) {
            return no;
        }
        assert_eq!((r.path.as_str(), r.headers["accept"].as_str()), ("/v1/markets/calendar", "application/json"));
        let (y, m): (i32, u32) = (r.query["year"].parse().unwrap(), r.query["month"].parse().unwrap());
        if (y, m) > (2027, 2) {
            return (400, json!({"fault": {"faultstring": "no calendar for that month"}}));
        }
        let first = chrono::NaiveDate::from_ymd_opt(y, m, 1).unwrap();
        let days: Vec<Value> = first
            .iter_days()
            .take_while(|d| chrono::Datelike::month(d) == m)
            .map(|d| {
                let name = d.to_string();
                let weekend = d.format("%u").to_string().parse::<u8>().unwrap() > 5;
                if weekend || ["2026-11-26", "2026-12-25", "2027-01-01"].contains(&name.as_str()) {
                    return json!({"date": name, "status": "closed", "description": "Market is closed"});
                }
                let end = if ["2026-11-27", "2026-12-24"].contains(&name.as_str()) { "13:00" } else { "16:00" };
                json!({"date": name, "status": "open", "description": "Market is open", "premarket": {"start": "07:00", "end": "09:24"},
                    "open": {"start": "09:30", "end": end}, "postmarket": {"start": "16:00", "end": "19:55"}})
            })
            .collect();
        (200, json!({"calendar": {"month": m, "year": y, "days": {"day": days}}}))
    }));
    let src = at_stand_in(shipped("tradier"), &url);
    let got = src.trading_hours(BOXING_DAY, Some(60)).unwrap();
    assert_eq!(got.calendar.hours, ["Mon-Fri 09:30-16:00"]);
    assert_eq!(got.calendar.closed, ["2026-11-26", "2026-12-25", "2027-01-01"]);
    assert_eq!(got.calendar.special, ["2026-11-27 09:30-13:00", "2026-12-24 09:30-13:00"]);
    assert_eq!((got.from.to_string(), got.to.to_string()), ("2026-10-01".into(), "2027-02-28".into()));
    assert_eq!(seen.lock().unwrap().len(), 6, "October to March, which it does not know yet");
}

#[test]
fn eodhd_trading_hours_are_the_regular_ones_and_the_holidays() {
    let (url, _) = serve(Arc::new(|r: &Seen| {
        assert_eq!(r.path, "/v2/exchange-details/US");
        assert_eq!(r.query["api_token"], SECRET);
        let day = |name: &str, kind: &str| json!({"Holiday": name, "Type": kind});
        (200, json!({"data": {
            "Name": "USA Stocks", "Code": "US", "Timezone": "America/New_York",
            "ExchangeHolidays": {
                "2026-01-01": day("New Year's Day", "Official"),
                "2026-10-12": day("Columbus Day", "Bank"),
                "2026-11-26": day("Thanksgiving Day", "Official"),
                "2026-11-27": {"Holiday": "Day after Thanksgiving", "Type": "EarlyClose", "EarlyClose": "13:00:00"},
                "2026-12-25": day("Christmas Day", "Official")
            },
            "TradingHours": {"Open": "09:30:00", "Close": "16:00:00", "WorkingDays": "Mon, Tue, Wed, Thu, Fri"}
        }}))
    }));
    let got = at_stand_in(shipped("eodhd"), &url).trading_hours(BOXING_DAY, None).unwrap();
    assert_eq!(got.calendar.hours, ["Mon-Fri 09:30-16:00"]);
    assert_eq!(got.calendar.closed, ["2026-01-01", "2026-11-26", "2026-12-25"], "stocks trade on a bank holiday");
    assert_eq!(got.calendar.special, ["2026-11-27 09:30-13:00"]);
    assert_eq!((got.from.to_string(), got.to.to_string()), ("2026-01-01".into(), "2026-12-25".into()));
}

#[test]
fn massive_trading_hours_are_the_coming_holidays() {
    let (url, _) = serve(Arc::new(|r: &Seen| {
        assert_eq!(r.path, "/v1/marketstatus/upcoming");
        (200, json!([
            {"date": "2027-01-01", "exchange": "NYSE", "name": "New Years Day", "status": "closed"},
            {"date": "2027-01-01", "exchange": "NASDAQ", "name": "New Years Day", "status": "closed"},
            {"date": "2027-11-26", "exchange": "NASDAQ", "name": "Thanksgiving", "status": "early-close", "open": "2027-11-26T14:30:00.000Z", "close": "2027-11-26T17:00:00.000Z"},
            {"date": "2027-11-26", "exchange": "NYSE", "name": "Thanksgiving", "status": "early-close", "open": "2027-11-26T14:30:00.000Z", "close": "2027-11-26T18:00:00.000Z"}
        ]))
    }));
    let got = at_stand_in(shipped("massive"), &url).trading_hours(BOXING_DAY, None).unwrap();
    assert_eq!((&got.calendar.hours[..], &got.calendar.closed[..]), (&["Mon-Fri 09:30-16:00".to_owned()][..], &["2027-01-01".to_owned()][..]));
    assert_eq!(got.calendar.special, ["2027-11-26 09:30-13:00"]);
}

#[test]
fn trading_hours_a_plan_does_not_include_are_an_error_without_the_key() {
    let (url, _) = serve(Arc::new(|r: &Seen| (403, json!({"error": format!("your plan has no exchange details; token {}", r.query["api_token"])}))));
    let e = at_stand_in(shipped("eodhd"), &url).trading_hours(BOXING_DAY, None).unwrap_err();
    assert!(e.kind == ezt_data::ErrorKind::Auth && e.message.contains("your plan has no exchange details"), "{e}");
    assert!(!e.message.contains(SECRET) && e.message.matches("eodhd").count() == 1, "{e}");
    let e = at_stand_in(shipped("coinbase"), &url).trading_hours(BOXING_DAY, None).unwrap_err();
    assert!(e.message.contains("does not say when its market is open"), "{e}");
}
