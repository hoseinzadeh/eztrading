//! Provider mappings: how one kind of inference API is called, as data.
//!
//! A mapping says where to send a request (`base_url` + `path`), which headers
//! and body to send, and where the answer and the token counts are in the
//! reply. Placeholders such as `{{prompt}}` are filled in per call. A string
//! that is exactly one placeholder takes the value's own type (so
//! `"{{max_tokens}}"` becomes a number); inside longer text it is spliced in.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Placeholders a mapping may use.
pub const PLACEHOLDERS: &[&str] = &["model", "system", "prompt", "max_tokens", "temperature", "key"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KeySpec {
    /// Environment variable that may hold the key. It is only used when the
    /// connection talks to this mapping's own `base_url` host (see `Registry`).
    #[serde(default)]
    pub env: Option<String>,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResponseSpec {
    /// Dot path to the answer text, e.g. `choices.0.message.content`.
    pub text: String,
    #[serde(default)]
    pub input_tokens: Option<String>,
    #[serde(default)]
    pub output_tokens: Option<String>,
    /// Dot path to an error message in a failed reply.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub base_url: String,
    pub path: String,
    #[serde(default = "no_key")]
    pub key: KeySpec,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub body: Value,
    pub response: ResponseSpec,
}

fn no_key() -> KeySpec {
    KeySpec { env: None, required: false }
}

/// Values for one request.
#[derive(Debug, Clone, Default)]
pub struct Vars<'a> {
    pub model: &'a str,
    pub system: &'a str,
    pub prompt: &'a str,
    pub max_tokens: u32,
    pub temperature: f64,
    pub key: Option<&'a str>,
}

impl Vars<'_> {
    fn get(&self, name: &str) -> Option<Value> {
        Some(match name {
            "model" => Value::from(self.model),
            "system" => Value::from(self.system),
            "prompt" => Value::from(self.prompt),
            "max_tokens" => Value::from(self.max_tokens),
            "temperature" => serde_json::Number::from_f64(self.temperature).map(Value::Number).unwrap_or(Value::Null),
            "key" => Value::from(self.key?),
            _ => return None,
        })
    }
}

impl ProviderSpec {
    pub fn parse(text: &str) -> Result<Self, String> {
        let spec: ProviderSpec = serde_json::from_str(text).map_err(|e| format!("not a valid provider mapping: {e}"))?;
        spec.validate()?;
        Ok(spec)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !crate::valid_name(&self.name) {
            return Err(format!("`{}` is not a valid provider name (letters, digits, - and _)", self.name));
        }
        crate::check_base_url(&self.base_url)?;
        if !self.path.starts_with('/') {
            return Err("`path` must start with /".into());
        }
        if self.response.text.trim().is_empty() {
            return Err("`response.text` must say where the answer is".into());
        }
        let mut used = vec![];
        placeholders_in(&self.path, &mut used);
        for v in self.headers.values() {
            placeholders_in(v, &mut used);
        }
        walk_strings(&self.body, &mut |s| placeholders_in(s, &mut used));
        for p in &used {
            if !PLACEHOLDERS.contains(&p.as_str()) {
                return Err(format!("unknown placeholder `{{{{{p}}}}}` (known: {})", PLACEHOLDERS.join(", ")));
            }
        }
        if !used.iter().any(|p| p == "prompt") {
            return Err("the mapping never sends `{{prompt}}`".into());
        }
        if self.body.to_string().contains("{{key}}") {
            return Err("`{{key}}` may only be used in headers, never in the body".into());
        }
        if self.path.contains("{{key}}") {
            return Err("`{{key}}` may only be used in headers, never in the URL".into());
        }
        Ok(())
    }

    /// The request path with placeholders filled in (each value URL-encoded).
    pub fn render_path(&self, vars: &Vars) -> String {
        splice(&self.path, &|name| vars.get(name).map(|v| encode_segment(&plain(&v))))
    }

    /// Headers with placeholders filled in. A header that uses `{{key}}` is
    /// left out when there is no key.
    pub fn render_headers(&self, vars: &Vars) -> Vec<(String, String)> {
        let mut out = vec![];
        for (k, v) in &self.headers {
            if v.contains("{{key}}") && vars.key.is_none() {
                continue;
            }
            out.push((k.clone(), splice(v, &|name| vars.get(name).map(|v| plain(&v)))));
        }
        out
    }

    pub fn render_body(&self, vars: &Vars) -> Value {
        render(&self.body, vars)
    }
}

fn plain(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn encode_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn placeholders_in(s: &str, out: &mut Vec<String>) {
    let mut rest = s;
    while let Some(i) = rest.find("{{") {
        let after = &rest[i + 2..];
        match after.find("}}") {
            Some(j) => {
                out.push(after[..j].trim().to_owned());
                rest = &after[j + 2..];
            }
            None => break,
        }
    }
}

fn splice(s: &str, get: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        match after.find("}}") {
            Some(j) => {
                out.push_str(&get(after[..j].trim()).unwrap_or_default());
                rest = &after[j + 2..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn walk_strings(v: &Value, f: &mut dyn FnMut(&str)) {
    match v {
        Value::String(s) => f(s),
        Value::Array(items) => items.iter().for_each(|i| walk_strings(i, f)),
        Value::Object(m) => {
            for (k, v) in m {
                f(k);
                walk_strings(v, f);
            }
        }
        _ => {}
    }
}

fn render(v: &Value, vars: &Vars) -> Value {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if t.starts_with("{{") && t.ends_with("}}") && t[2..t.len() - 2].find("{{").is_none() {
                if let Some(val) = vars.get(t[2..t.len() - 2].trim()) {
                    return val;
                }
            }
            Value::String(splice(s, &|name| vars.get(name).map(|v| plain(&v))))
        }
        Value::Array(items) => Value::Array(items.iter().map(|i| render(i, vars)).collect()),
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, v) in m {
                out.insert(k.clone(), render(v, vars));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Follows a dot path (`a.0.b`) into a JSON value.
pub fn pick<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    for part in path.split('.').filter(|p| !p.is_empty()) {
        cur = match cur {
            Value::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            Value::Object(m) => m.get(part)?,
            _ => return None,
        };
    }
    Some(cur)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec() -> ProviderSpec {
        ProviderSpec::parse(
            r#"{"name":"t","base_url":"https://api.example.com","path":"/v1/{{model}}/run",
                "key":{"env":"T_KEY","required":true},
                "headers":{"authorization":"Bearer {{key}}","x-fixed":"1"},
                "body":{"model":"{{model}}","n":"{{max_tokens}}","t":"{{temperature}}","msgs":[{"c":"Q: {{prompt}}"}]},
                "response":{"text":"out.0.text"}}"#,
        )
        .unwrap()
    }

    #[test]
    fn placeholders_keep_their_type_when_alone_and_are_spliced_otherwise() {
        let vars = Vars { model: "m/1", system: "s", prompt: "hi", max_tokens: 40, temperature: 0.0, key: Some("K") };
        let body = spec().render_body(&vars);
        assert_eq!(body, json!({"model":"m/1","n":40,"t":0.0,"msgs":[{"c":"Q: hi"}]}));
        assert_eq!(spec().render_path(&vars), "/v1/m%2F1/run");
        let h = spec().render_headers(&vars);
        assert!(h.contains(&("authorization".into(), "Bearer K".into())));
        let h = spec().render_headers(&Vars { key: None, ..vars });
        assert_eq!(h, vec![("x-fixed".to_string(), "1".to_string())]);
    }

    #[test]
    fn bad_mappings_are_refused() {
        let base = |body: &str| format!(r#"{{"name":"t","base_url":"https://a.b","path":"/x","body":{body},"response":{{"text":"a"}}}}"#);
        assert!(ProviderSpec::parse(&base(r#"{"p":"{{prompt}}","x":"{{nope}}"}"#)).unwrap_err().contains("unknown placeholder"));
        assert!(ProviderSpec::parse(&base(r#"{"p":"{{prompt}}","k":"{{key}}"}"#)).unwrap_err().contains("never in the body"));
        assert!(ProviderSpec::parse(&base(r#"{"p":"x"}"#)).unwrap_err().contains("never sends"));
        let http = r#"{"name":"t","base_url":"http://example.com","path":"/x","body":{"p":"{{prompt}}"},"response":{"text":"a"}}"#;
        assert!(ProviderSpec::parse(http).is_err());
    }

    #[test]
    fn every_example_mapping_is_valid() {
        for (name, text) in crate::EXAMPLE_FILES {
            let doc: serde_json::Value = serde_json::from_str(text).unwrap();
            assert_eq!((doc["format"].as_str(), doc["configs"][0]["kind"].as_str(), doc["configs"][0]["name"].as_str()), (Some("eztrading-config"), Some("inference_provider"), Some(*name)));
            let s = ProviderSpec::parse(&crate::example_mapping(name).to_string()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(&s.name, name);
        }
        let files = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/inference-providers")).unwrap();
        let json = files.flatten().filter(|e| e.path().extension().map_or(false, |x| x == "json")).count();
        assert_eq!(json, crate::EXAMPLE_FILES.len(), "list every example file in EXAMPLE_FILES");
    }

    #[test]
    fn dot_paths_reach_into_arrays_and_objects() {
        let v = json!({"choices":[{"message":{"content":"yes"}}]});
        assert_eq!(pick(&v, "choices.0.message.content"), Some(&json!("yes")));
        assert_eq!(pick(&v, "choices.1.message"), None);
    }
}
