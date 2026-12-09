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
