//! The one-click services in Settings: a button for each well-known AI service, broker,
//! market-data provider and database. Nothing here is a connection by itself. Each entry is a short guide
//! (`gallery/<id>.json`) and an ordinary setup file from `examples/`, the same file a person can
//! import by hand. Pressing a button fills in the form from the setup file, and saving it goes
//! through the same import and settings calls as anything else, into the person's own records.

use serde_json::{json, Value};

/// A guide, and the setup file it goes with.
struct Entry {
    guide: &'static str,
    setup: &'static str,
}

macro_rules! entry {
    ($id:literal, $setup:literal) => {
        Entry { guide: include_str!(concat!("../gallery/", $id, ".json")), setup: include_str!(concat!("../../../examples/", $setup)) }
    };
}

/// In the order the buttons are shown, by group.
const ENTRIES: &[Entry] = &[
    // The first eight AI services show at once; the rest wait behind "Show all".
    entry!("claude", "connections/claude.json"),
    entry!("openai", "connections/openai.json"),
    entry!("gemini", "connections/gemini.json"),
    entry!("muse", "connections/muse.json"),
    entry!("grok", "connections/grok.json"),
    entry!("deepseek", "deepseek-connection.json"),
    entry!("mistral", "connections/mistral.json"),
    entry!("openrouter", "connections/openrouter.json"),
    entry!("qwen", "connections/qwen.json"),
    entry!("kimi", "connections/kimi.json"),
    entry!("glm", "connections/glm.json"),
    entry!("minimax", "connections/minimax.json"),
    entry!("groq", "connections/groq.json"),
    entry!("cerebras", "connections/cerebras.json"),
    entry!("together", "connections/together.json"),
    entry!("fireworks", "connections/fireworks.json"),
    entry!("huggingface", "connections/huggingface.json"),
    entry!("ollama", "connections/ollama.json"),
    entry!("tradier", "brokers/tradier.json"),
    entry!("alpaca", "brokers/alpaca.json"),
    entry!("robinhood", "brokers/robinhood.json"),
    entry!("twelvedata", "data-providers/twelvedata.json"),
    entry!("alpaca-data", "data-providers/alpaca.json"),
    entry!("tradier-data", "data-providers/tradier.json"),
    entry!("massive", "data-providers/massive.json"),
    entry!("tiingo", "data-providers/tiingo.json"),
    entry!("eodhd", "data-providers/eodhd.json"),
    entry!("coinbase", "data-providers/coinbase.json"),
    entry!("binanceus", "data-providers/binanceus.json"),
    entry!("postgresql", "connections/postgresql.json"),
    entry!("mysql", "connections/mysql.json"),
    entry!("mariadb", "connections/mariadb.json"),
    entry!("sqlite", "connections/sqlite.json"),
    entry!("supabase", "connections/supabase.json"),
    entry!("neon", "connections/neon.json"),
    entry!("amazon-rds", "connections/amazon-rds.json"),
    entry!("google-cloud-sql", "connections/google-cloud-sql.json"),
    entry!("digitalocean", "connections/digitalocean.json"),
    entry!("planetscale", "connections/planetscale.json"),
];

macro_rules! logos {
    ($($file:literal),* $(,)?) => {
        &[$(($file, include_bytes!(concat!("../gallery/logos/", $file)))),*]
    };
}

/// The services' own logo files, unaltered (see `gallery/logos/README.md` for where each comes
/// from and what its owner asks). A guide names its file as `logo`; one without is shown by its
/// first letter.
const LOGOS: &[(&str, &[u8])] = logos![
    "alpaca.png",
    "amazon-rds.png",
    "cerebras.jpg",
    "claude.svg",
    "coinbase.svg",
    "cursor.svg",
    "deepseek.svg",
    "digitalocean.svg",
    "eodhd.png",
    "fireworks.svg",
    "gemini.svg",
    "glm.svg",
    "google-cloud-sql.svg",
    "groq.png",
    "huggingface.svg",
    "kimi.png",
    "mariadb.svg",
    "massive.svg",
    "meta.svg",
    "minimax.svg",
    "mistral.png",
    "mysql.png",
    "neon.png",
    "ollama.svg",
    "openai.svg",
    "openrouter.png",
    "planetscale.svg",
    "postgresql.png",
    "qwen.jpg",
    "sqlite.svg",
    "supabase.png",
    "together.svg",
    "tradier.png",
    "twelvedata.png",
];

/// Every entry: its guide, with its setup file under `setup`.
pub fn catalog() -> Value {
    let read = |text: &str| serde_json::from_str::<Value>(text).expect("the gallery's files are checked by a test");
    let entries: Vec<Value> = ENTRIES
        .iter()
        .map(|e| {
            let mut v = read(e.guide);
            v["setup"] = read(e.setup);
            v
        })
        .collect();
    json!({ "entries": entries })
}

/// The `trading_hours` part of the setup file for the same API as `saved`, a mapping of this kind
/// that was saved before there was one: the file with the same addresses, or else the same name
/// (an address can be changed, from a provider's sandbox to its real one for example).
pub fn trading_hours_for(kind: &str, saved: &Value) -> Option<Value> {
    let addresses = |m: &Value| -> Vec<Value> {
        let environments = m["environments"].as_object().into_iter().flatten().map(|(_, e)| e["base_url"].clone());
        std::iter::once(m["base_url"].clone()).chain(environments).filter(|a| !a.is_null()).collect()
    };
    let name = |m: &Value| m["name"].as_str().or(m["api"].as_str()).map(str::to_owned);
    let setups = ENTRIES.iter().filter(|e| e.setup.contains("\"trading_hours\"")).filter_map(|e| serde_json::from_str::<Value>(e.setup).ok());
    let bodies: Vec<Value> = setups.flat_map(|s| s["configs"].as_array().cloned().unwrap_or_default()).filter(|c| c["kind"] == kind && !c["body"]["trading_hours"].is_null()).map(|c| c["body"].clone()).collect();
    let same = bodies.iter().find(|b| addresses(b) == addresses(saved)).or_else(|| bodies.iter().find(|b| name(b) == name(saved)))?;
    Some(same["trading_hours"].clone())
}

/// A logo file and its content type.
pub fn logo(name: &str) -> Option<(&'static str, &'static [u8])> {
    let (name, bytes) = LOGOS.iter().find(|(n, _)| *n == name)?;
    let kind = match name.rsplit('.').next() {
        Some("svg") => "image/svg+xml",
        Some("jpg") => "image/jpeg",
        _ => "image/png",
    };
    Some((kind, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn entries() -> Vec<Value> {
        catalog()["entries"].as_array().unwrap().clone()
    }

    fn records<'a>(e: &'a Value, kind: &str) -> Vec<&'a Value> {
        e["setup"]["configs"].as_array().unwrap().iter().filter(|c| c["kind"] == kind).collect()
    }

    #[test]
    fn every_guide_is_complete() {
        let mut ids = BTreeSet::new();
        for e in entries() {
            let id = e["id"].as_str().unwrap();
            assert!(ids.insert(id.to_owned()), "{id} is there twice");
            assert!(["ai", "broker", "data", "database"].contains(&e["group"].as_str().unwrap()), "{id}");
            assert!(!e["name"].as_str().unwrap().is_empty() && !e["about"].as_str().unwrap().is_empty(), "{id}");
            assert!(e["steps"].as_array().unwrap().iter().all(|s| s.as_str().is_some_and(|s| !s.is_empty())), "{id}");
            if let Some(page) = e.get("page") {
                assert!(page["url"].as_str().unwrap().starts_with("https://") && !page["label"].as_str().unwrap().is_empty(), "{id}");
            }
            if let Some(l) = e.get("logo") {
                assert!(logo(l.as_str().unwrap()).is_some(), "{id}");
            }
        }
    }

    #[test]
    fn every_logo_is_a_picture_that_is_used() {
        let app = include_str!("../assets/app.js");
        let readme = include_str!("../gallery/logos/README.md");
        for (name, bytes) in LOGOS {
            let (kind, _) = logo(name).unwrap();
            let is_kind = match kind {
                "image/png" => bytes.starts_with(b"\x89PNG"),
                "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
                _ => {
                    let svg = std::str::from_utf8(bytes).unwrap().to_lowercase();
                    // Nothing that runs, and nothing fetched from elsewhere.
                    assert!(["<script", "<foreignobject", "onload=", "href=\"http", "url(http", "@import"].iter().all(|s| !svg.contains(s)), "{name}");
                    svg.contains("<svg") && svg.trim_end().ends_with("</svg>")
                }
            };
            assert!(is_kind, "{name} is not {kind}");
            // The list of AI apps in Settings names a few that have no button.
            assert!(entries().iter().any(|e| e["logo"] == *name) || app.contains(&format!("'{name}'")), "{name} is not used");
            assert!(readme.contains(&format!("`{name}`")), "{name} has no source in the README");
        }
        assert!(logo("../claude.json").is_none());
    }

    #[test]
    fn no_setup_file_holds_a_secret() {
        for e in entries() {
            assert!(e["setup"].get("secrets").is_none(), "{}", e["id"]);
            for c in e["setup"]["sections"]["database"]["connections"].as_array().into_iter().flatten() {
                assert!(c["values"].get("password").is_none(), "{}", e["id"]);
            }
        }
    }

    #[test]
    fn every_ai_setup_imports_and_waits_for_its_key() {
        // All in one place, so two services can't claim the same name or environment variable.
        let reg = ezt_inference::Registry::in_memory(std::sync::Arc::new(|_: &str| None));
        let mut n = 0;
        for e in entries().iter().filter(|e| e["group"] == "ai") {
            let got = reg.import(&e["setup"]).unwrap_or_else(|err| panic!("{}: {err}", e["id"]));
            assert_eq!((got.providers.len(), got.connections.len()), (1, 1), "{}", e["id"]);
            let c = reg.get(&got.connections[0]).unwrap();
            assert!(reg.view(&c)["host"].is_string(), "{}", e["id"]);
            let mapping = reg.provider(&got.providers[0]).unwrap();
            assert!(mapping.chat.is_some(), "{}: the strategy assistant can't use it", e["id"]);
            assert_eq!(mapping.key.required, e["id"] != "ollama", "{}", e["id"]);
            n += 1;
        }
        assert_eq!((n, reg.connections().len()), (18, 18));
    }

    #[test]
    fn every_broker_setup_starts_on_paper_money_or_says_it_cannot() {
        for e in entries().iter().filter(|e| e["group"] == "broker") {
            let (mapping, account) = (records(e, "broker_mapping"), records(e, "brokers"));
            assert_eq!((mapping.len(), account.len()), (1, 1), "{}", e["id"]);
            let m = ezt_broker::mapping::Mapping::parse(&mapping[0]["body"]).unwrap();
            assert_eq!(account[0]["body"]["type"], m.api.as_str());
            let values = &account[0]["body"]["values"];
            if m.env(ezt_broker::Environment::Paper).is_some() {
                assert_eq!(values["environment"], "paper");
            } else {
                // Real money: the button says so, and the limits a live account needs are there.
                assert!(e["about"].as_str().unwrap().contains("real money"), "{}", e["id"]);
                assert!(values["limits.max_order_value"].is_number() && values["limits.max_position_value"].is_number(), "{}", e["id"]);
            }
            let schema = ezt_broker::mapping::settings_schema(std::slice::from_ref(&m)).to_string();
            for f in e["fields"].as_array().unwrap() {
                assert!(schema.contains(&format!("\"{}\"", f.as_str().unwrap())), "{}: no field {f}", e["id"]);
            }
        }
    }

    #[test]
    fn every_data_setup_imports_and_waits_only_for_its_keys() {
        use ezt_data::{keys::Keys, MemoryConfig, Registry};
        // All in one place, so two services can't claim the same name.
        let reg = Registry::new(MemoryConfig::new(), Keys::new(std::sync::Arc::new(|_: &str| None)));
        let mut n = 0;
        for e in entries().iter().filter(|e| e["group"] == "data") {
            let id = e["id"].as_str().unwrap();
            assert_eq!((records(e, "data_provider").len(), e["setup"]["configs"].as_array().unwrap().len()), (1, 1), "{id}");
            let names = reg.import(&e["setup"].to_string()).unwrap_or_else(|err| panic!("{id}: {err}"));
            let spec = reg.spec(&names[0]).unwrap();
            assert!(spec.quote.is_some() && spec.bar_sizes.contains_key("1day"), "{id}: bots and backtests need prices and daily bars");
            assert!(!e["test_symbol"].as_str().unwrap().is_empty(), "{id}");
            // Each key has a label for its box, and a service that needs none says so.
            assert!(spec.keys.iter().all(|k| !k.label.is_empty()), "{id}");
            assert_eq!(spec.keys.is_empty(), e["about"].as_str().unwrap().contains("No key"), "{id}");
            assert_eq!(spec.keys.is_empty(), e.get("page").is_none(), "{id}: where to get a key");
            n += 1;
        }
        assert_eq!((n, reg.list().len()), (8, 8));
    }

    #[test]
    fn every_database_setup_fits_the_settings_form() {
        let s = crate::settings::Settings::in_memory(std::sync::Arc::new(|_: &str| None));
        crate::db_settings::register(&s).unwrap();
        let view = s.view();
        let types = view["schema"].as_array().unwrap().iter().find(|x| x["id"] == crate::db_settings::DATABASE).unwrap()["types"].as_array().unwrap().clone();
        for e in entries().iter().filter(|e| e["group"] == "database") {
            let c = &e["setup"]["sections"]["database"]["connections"][0];
            let t = types.iter().find(|t| t["id"] == c["type"]).unwrap_or_else(|| panic!("{}: no type {}", e["id"], c["type"]));
            let has = |k: &str| t["fields"].as_array().unwrap().iter().any(|f| f["key"] == k);
            for k in c["values"].as_object().unwrap().keys().map(String::as_str).chain(e["fields"].as_array().unwrap().iter().filter_map(Value::as_str)) {
                assert!(has(k), "{}: no field {k}", e["id"]);
            }
            // A database over the internet must be reached encrypted.
            if c["values"]["host"] == "" {
                assert_eq!(c["values"]["tls"], "require", "{}", e["id"]);
            }
        }
    }
}
