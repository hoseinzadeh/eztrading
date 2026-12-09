//! Reads the example import files in `examples/brokers/` (`eztrading-config` documents).
#![allow(dead_code)]

use serde_json::{json, Map, Value};

pub fn file(name: &str) -> Value {
    let text = std::fs::read_to_string(format!("{}/../../examples/brokers/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn record(file_name: &str, kind: &str, name: &str) -> Value {
    file(file_name)["configs"].as_array().unwrap().iter().find(|r| r["kind"] == kind && r["name"] == name).unwrap_or_else(|| panic!("{file_name} has no {kind} `{name}`"))["body"].clone()
}

/// The mapping `api`, from `examples/brokers/<api>.json`.
pub fn mapping(api: &str) -> Value {
    record(&format!("{api}.json"), "broker_mapping", api)
}

/// A connection from an example file, as a connection document (`{"name", "mapping", ...}`):
/// its settings values (`limits.max_orders`, `credentials.token`, ...) nested again.
pub fn connection(file_name: &str, name: &str) -> Value {
    let body = record(file_name, "brokers", name);
    let mut doc = json!({ "name": name, "mapping": body["type"] });
    for (k, v) in body["values"].as_object().cloned().unwrap_or_default() {
        match k.split_once('.') {
            Some((group, key)) => {
                let g = doc.as_object_mut().unwrap().entry(group).or_insert_with(|| Value::Object(Map::new()));
                g[key] = v;
            }
            None => doc[k] = v,
        }
    }
    doc
}
