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
    /// Dot path to the answer text, e.g. `choices.0.message.content`. A `*`
    /// stands for the first item of a list that has the rest of the path.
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
    /// How to hold a conversation with tool use (the strategy-writing
    /// assistant needs it). Without it the mapping serves single questions only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<ChatSpec>,
    /// Settings of the mapping's own that each connection fills in (shown in
    /// Studio's connection form), used in the request as `{{<key>}}`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<FieldSpec>,
}

/// Most fields one mapping may declare.
pub const MAX_FIELDS: usize = 20;

/// The kinds of value a mapping's own field takes. There is no secret kind:
/// the connection's key is the one secret, and it goes only in headers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum FieldKind {
    #[default]
    Text,
    Integer,
    Number,
    Bool,
    /// One of `options`.
    Select,
}

/// A setting a mapping declares for its connections, such as a model option
/// the service takes. A connection keeps its values under `params`; a request
/// gets them through `{{<key>}}` placeholders. A placeholder whose field has
/// no value (optional, no default) is left out of the body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FieldSpec {
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default)]
    pub kind: FieldKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
}

impl FieldSpec {
    pub fn label(&self) -> &str {
        if self.label.trim().is_empty() { &self.key } else { &self.label }
    }

    /// Checks one value for this field, returning it in its stored form.
    pub fn check(&self, v: &Value) -> Result<Value, String> {
        let label = self.label();
        let in_range = |x: f64| -> Result<(), String> {
            if let Some(min) = self.min.filter(|m| x < *m) {
                return Err(format!("{label} must be at least {min}"));
            }
            if let Some(max) = self.max.filter(|m| x > *m) {
                return Err(format!("{label} must be at most {max}"));
            }
            Ok(())
        };
        match self.kind {
            FieldKind::Text => match v {
                Value::String(s) if s.len() <= 4096 && !s.chars().any(char::is_control) => Ok(Value::String(s.trim().to_owned())),
                _ => Err(format!("{label} must be text of one line")),
            },
            FieldKind::Integer => match v.as_i64() {
                Some(i) => in_range(i as f64).map(|_| Value::from(i)),
                None => Err(format!("{label} must be a whole number")),
            },
            FieldKind::Number => match v.as_f64() {
                Some(x) => in_range(x).map(|_| v.clone()),
                None => Err(format!("{label} must be a number")),
            },
            FieldKind::Bool => match v {
                Value::Bool(_) => Ok(v.clone()),
                _ => Err(format!("{label} must be true or false")),
            },
            FieldKind::Select => match v.as_str() {
                Some(s) if self.options.iter().any(|o| o == s) => Ok(v.clone()),
                _ => Err(format!("{label} must be one of: {}", self.options.join(", "))),
            },
        }
    }
}

/// The wire format of a conversation with tool calls. These differ in shape,
/// not only in field names, so each is a small piece of code; which one a
/// provider speaks, and everything else about it, is data in its mapping.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ChatFormat {
    /// Messages with `tool_use` / `tool_result` content blocks.
    Anthropic,
    /// Chat Completions with `tool_calls` and `tool` messages (OpenAI and the
    /// many servers that copy its API).
    Openai,
    /// `generateContent` with `functionCall` / `functionResponse` parts.
    Gemini,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatSpec {
    pub format: ChatFormat,
    /// The request path for conversations; the mapping's `path` if empty.
    /// May use `{{model}}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Dot path in the body for the answer length (the format's usual field if empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<String>,
    /// Dot path for the temperature, sent only when one is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<String>,
    /// Dot path for a reasoning-effort setting, sent only when one is
    /// configured. Without it, an effort setting is an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Extra fields added to every conversation request (no placeholders).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub body: Map<String, Value>,
    /// Text fields of an assistant message that go back unchanged with the
    /// next request, for the `openai` format: some models that think want
    /// their `reasoning_content` back while they work with tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub send_back: Vec<String>,
}

impl ChatSpec {
    fn validate(&self, fields: &[FieldSpec]) -> Result<(), String> {
        if let Some(p) = &self.path {
            if !p.starts_with('/') {
                return Err("`chat.path` must start with /".into());
            }
            let mut used = vec![];
            placeholders_in(p, &mut used);
            if let Some(bad) = used.iter().find(|u| u.as_str() != "model") {
                return Err(format!("`chat.path` may only use `{{{{model}}}}`, not `{{{{{bad}}}}}`"));
            }
        }
        for (name, path) in [("max_tokens", &self.max_tokens), ("temperature", &self.temperature), ("effort", &self.effort)] {
            if let Some(p) = path {
                if p.is_empty() || p.split('.').any(|s| s.is_empty() || s.parse::<usize>().is_ok()) {
                    return Err(format!("`chat.{name}` must be a dot path of field names, like `generationConfig.maxOutputTokens`"));
                }
            }
        }
        if !self.send_back.is_empty() && self.format != ChatFormat::Openai {
            return Err("`chat.send_back` is for the `openai` format only; the others send everything back already".into());
        }
        if let Some(bad) = self.send_back.iter().find(|k| {
            k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || ["role", "content", "refusal", "tool_calls", "tool_call_id"].contains(&k.as_str())
        }) {
            return Err(format!("`chat.send_back` takes the names of extra text fields, like `reasoning_content`, not `{bad}`"));
        }
        let mut used = vec![];
        walk_strings(&Value::Object(self.body.clone()), &mut |s| placeholders_in(s, &mut used));
        if let Some(bad) = used.iter().find(|u| !fields.iter().any(|f| f.key == **u)) {
            return Err(format!("`chat.body` may only use the mapping's own fields, not `{{{{{bad}}}}}`"));
        }
        Ok(())
    }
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
    /// The connection's values for the mapping's own fields, defaults filled
    /// in (see [`ProviderSpec::field_values`]).
    pub params: Option<&'a Map<String, Value>>,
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
            other => return self.params?.get(other).cloned(),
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
        self.validate_fields()?;
        let mut used = vec![];
        placeholders_in(&self.path, &mut used);
        for v in self.headers.values() {
            placeholders_in(v, &mut used);
        }
        walk_strings(&self.body, &mut |s| placeholders_in(s, &mut used));
        for p in &used {
            if !PLACEHOLDERS.contains(&p.as_str()) && !self.fields.iter().any(|f| f.key == *p) {
                let mut known: Vec<&str> = PLACEHOLDERS.to_vec();
                known.extend(self.fields.iter().map(|f| f.key.as_str()));
                return Err(format!("unknown placeholder `{{{{{p}}}}}` (known: {})", known.join(", ")));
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
        if let Some(chat) = &self.chat {
            chat.validate(&self.fields)?;
            walk_strings(&Value::Object(chat.body.clone()), &mut |s| placeholders_in(s, &mut used));
        }
        if let Some(f) = self.fields.iter().find(|f| !used.contains(&f.key)) {
            return Err(format!("field `{}` is never used; put `{{{{{}}}}}` where the request should carry it", f.key, f.key));
        }
        Ok(())
    }

    fn validate_fields(&self) -> Result<(), String> {
        if self.fields.len() > MAX_FIELDS {
            return Err(format!("a mapping may declare at most {MAX_FIELDS} fields"));
        }
        for (i, f) in self.fields.iter().enumerate() {
            let at = format!("field `{}`", f.key);
            if f.key.is_empty() || f.key.len() > 40 || !f.key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || f.key.starts_with(|c: char| c.is_ascii_digit()) {
                return Err(format!("field #{}: `key` must be letters, digits and _ (at most 40)", i + 1));
            }
            if PLACEHOLDERS.contains(&f.key.as_str()) {
                return Err(format!("{at}: `{}` is a built-in placeholder; choose another key", f.key));
            }
            if self.fields[..i].iter().any(|g| g.key == f.key) {
                return Err(format!("{at} is declared twice"));
            }
            for (name, text, max) in [("label", &f.label, 80), ("help", &f.help, 500)] {
                if text.len() > max || text.chars().any(char::is_control) {
                    return Err(format!("{at}: `{name}` must be one line of at most {max} characters"));
                }
            }
            if f.kind == FieldKind::Select {
                if f.options.is_empty() || f.options.len() > 50 {
                    return Err(format!("{at}: a select field needs 1 to 50 `options`"));
                }
                if f.options.iter().any(|o| o.is_empty() || o.len() > 200 || o.chars().any(char::is_control)) {
                    return Err(format!("{at}: each option must be non-empty text of one line"));
                }
            } else if !f.options.is_empty() {
                return Err(format!("{at}: only a select field takes `options`"));
            }
            if (f.min.is_some() || f.max.is_some()) && !matches!(f.kind, FieldKind::Integer | FieldKind::Number) {
                return Err(format!("{at}: only a number field takes `min` and `max`"));
            }
            if let Some(d) = &f.default {
                f.check(d).map_err(|e| format!("{at}: its default is not valid: {e}"))?;
            }
        }
        Ok(())
    }

    /// A connection's values for this mapping's fields, checked, with
    /// defaults filled in. An empty text or `null` counts as no value.
    pub fn field_values(&self, given: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        if let Some(k) = given.keys().find(|k| !self.fields.iter().any(|f| f.key == **k)) {
            return Err(format!("provider `{}` has no field `{k}`", self.name));
        }
        let mut out = Map::new();
        for f in &self.fields {
            let v = given.get(&f.key).filter(|v| !v.is_null() && v.as_str() != Some("")).or(f.default.as_ref());
            match v {
                Some(v) => {
                    out.insert(f.key.clone(), f.check(v)?);
                }
                None if f.required => return Err(format!("fill in {}", f.label())),
                None => {}
            }
        }
        Ok(out)
    }

    /// The mapping's fields in the form a settings page builds inputs from.
    pub fn field_forms(&self) -> Vec<Value> {
        self.fields
            .iter()
            .map(|f| {
                let kind = match f.kind {
                    FieldKind::Text => "text",
                    FieldKind::Integer => "integer",
                    FieldKind::Number => "number",
                    FieldKind::Bool => "bool",
                    FieldKind::Select => "select",
                };
                let mut v = serde_json::json!({"key": f.key, "label": f.label(), "kind": kind, "required": f.required});
                if !f.help.is_empty() {
                    v["help"] = Value::from(f.help.clone());
                }
                if let Some(d) = &f.default {
                    v["default"] = d.clone();
                }
                if f.kind == FieldKind::Select {
                    let mut opts: Vec<Value> = vec![];
                    if !f.required && f.default.is_none() {
                        opts.push(Value::from(""));
                    }
                    opts.extend(f.options.iter().map(|o| Value::from(o.clone())));
                    v["options"] = Value::Array(opts);
                }
                for (name, x) in [("min", f.min), ("max", f.max)] {
                    if let Some(x) = x {
                        v[name] = serde_json::json!(x);
                    }
                }
                v
            })
            .collect()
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

    /// The path for conversations, with `{{model}}` filled in.
    pub fn render_chat_path(&self, model: &str) -> String {
        let path = self.chat.as_ref().and_then(|c| c.path.as_deref()).unwrap_or(&self.path);
        splice(path, &|name| (name == "model").then(|| encode_segment(model)))
    }
}

/// Sets `value` at a dot path, creating objects on the way.
pub fn put(target: &mut Value, path: &str, value: Value) {
    let mut cur = target;
    let parts: Vec<&str> = path.split('.').filter(|p| !p.is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        if !cur.is_object() {
            *cur = Value::Object(Map::new());
        }
        let m = cur.as_object_mut().unwrap();
        if i + 1 == parts.len() {
            m.insert((*part).to_owned(), value);
            return;
        }
        cur = m.entry((*part).to_owned()).or_insert_with(|| Value::Object(Map::new()));
    }
}

/// Adds `extra` into `target`, merging objects and replacing everything else.
pub fn merge(target: &mut Value, extra: &Value) {
    match (target, extra) {
        (Value::Object(t), Value::Object(e)) => {
            for (k, v) in e {
                match t.get_mut(k) {
                    Some(old) if old.is_object() && v.is_object() => merge(old, v),
                    _ => {
                        t.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (t, e) => *t = e.clone(),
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

/// The placeholder name if `s` is exactly one placeholder.
fn lone_placeholder(s: &str) -> Option<&str> {
    let t = s.trim();
    (t.starts_with("{{") && t.ends_with("}}") && t.len() >= 4 && t[2..t.len() - 2].find("{{").is_none()).then(|| t[2..t.len() - 2].trim())
}

/// Fills in placeholders throughout a JSON value. A key whose value is a lone
/// placeholder of a field with no value is left out.
pub fn render(v: &Value, vars: &Vars) -> Value {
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
                if let Some(name) = v.as_str().and_then(lone_placeholder) {
                    if !PLACEHOLDERS.contains(&name) && vars.get(name).is_none() {
                        continue;
                    }
                }
                let r = render(v, vars);
                // An object left empty by unset fields is left out too.
                if r.as_object().is_some_and(|o| o.is_empty()) && v.as_object().is_some_and(|o| !o.is_empty()) {
                    continue;
                }
                out.insert(k.clone(), r);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Follows a dot path (`a.0.b`) into a JSON value. A `*` stands for the first
/// item of a list that has the rest of the path, so `content.*.text` finds the
/// answer also when a model puts its thinking before it.
pub fn pick<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let parts: Vec<&str> = path.split('.').filter(|p| !p.is_empty()).collect();
    follow(v, &parts)
}

fn follow<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let Some((part, rest)) = path.split_first() else { return Some(v) };
    match v {
        Value::Array(items) if *part == "*" => items.iter().find_map(|x| follow(x, rest).filter(|v| !v.is_null())),
        Value::Array(items) => follow(items.get(part.parse::<usize>().ok()?)?, rest),
        Value::Object(m) => follow(m.get(*part)?, rest),
        _ => None,
    }
}

/// A token count from a reply. Paths joined with `+` are added up, for
/// providers that count a model's thinking apart from its answer.
pub fn count(v: &Value, paths: &str) -> u64 {
    paths.split('+').filter_map(|p| pick(v, p.trim())?.as_u64()).sum()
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
        let vars = Vars { model: "m/1", system: "s", prompt: "hi", max_tokens: 40, temperature: 0.0, key: Some("K"), params: None };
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
    fn chat_sections_are_checked() {
        let base = |chat: &str| format!(r#"{{"name":"t","base_url":"https://a.b","path":"/x","body":{{"p":"{{{{prompt}}}}"}},"response":{{"text":"a"}},"chat":{chat}}}"#);
        let ok = ProviderSpec::parse(&base(r#"{"format":"gemini","path":"/m/{{model}}:go","max_tokens":"cfg.max"}"#)).unwrap();
        assert_eq!(ok.render_chat_path("a/b"), "/m/a%2Fb:go");
        assert!(ProviderSpec::parse(&base(r#"{"format":"gemini","path":"/m/{{key}}"}"#)).unwrap_err().contains("only use"));
        assert!(ProviderSpec::parse(&base(r#"{"format":"openai","effort":"a..b"}"#)).unwrap_err().contains("dot path"));
        assert!(ProviderSpec::parse(&base(r#"{"format":"openai","body":{"x":"{{prompt}}"}}"#)).unwrap_err().contains("own fields"));
        assert!(ProviderSpec::parse(&base(r#"{"format":"cobol"}"#)).is_err());
        let plain = ProviderSpec::parse(&base(r#"{"format":"openai"}"#)).unwrap();
        assert_eq!(plain.render_chat_path("m"), "/x");
        // chat.send_back names extra text fields of the openai format.
        assert!(ProviderSpec::parse(&base(r#"{"format":"openai","send_back":["reasoning_content"]}"#)).is_ok());
        for bad in [r#"{"format":"openai","send_back":["content"]}"#, r#"{"format":"openai","send_back":["a.b"]}"#, r#"{"format":"gemini","send_back":["x"]}"#] {
            assert!(ProviderSpec::parse(&base(bad)).unwrap_err().contains("send_back"), "{bad}");
        }
    }

    fn with_fields(fields: &str, body: &str) -> Result<ProviderSpec, String> {
        ProviderSpec::parse(&format!(r#"{{"name":"t","base_url":"https://a.b","path":"/x","fields":{fields},"body":{body},"response":{{"text":"a"}}}}"#))
    }

    #[test]
    fn a_mappings_own_fields_fill_placeholders_and_unset_ones_are_left_out() {
        let s = with_fields(
            r#"[{"key":"mode","kind":"select","options":["on","off"],"default":"off"},
                {"key":"effort","kind":"select","options":["low","high"]},
                {"key":"n","kind":"integer","min":1,"max":5},
                {"key":"tag","label":"Tag","required":true}]"#,
            r#"{"p":"{{prompt}}","opt":{"type":"{{mode}}"},"effort":"{{effort}}","deep":{"x":"{{n}}"},"note":"tag={{tag}}"}"#,
        )
        .unwrap();
        // Defaults fill in; a required field must be given; unknown keys and bad values are refused.
        assert_eq!(s.field_values(&Map::new()).unwrap_err(), "fill in Tag");
        let given = json!({"tag": "a"}).as_object().unwrap().clone();
        let vals = s.field_values(&given).unwrap();
        assert_eq!(Value::Object(vals.clone()), json!({"mode": "off", "tag": "a"}));
        assert!(s.field_values(&json!({"tag": "a", "nope": 1}).as_object().unwrap().clone()).unwrap_err().contains("no field `nope`"));
        assert!(s.field_values(&json!({"tag": "a", "mode": "maybe"}).as_object().unwrap().clone()).unwrap_err().contains("one of: on, off"));
        assert!(s.field_values(&json!({"tag": "a", "n": 9}).as_object().unwrap().clone()).unwrap_err().contains("at most 5"));
        assert!(s.field_values(&json!({"tag": "a", "n": 1.5}).as_object().unwrap().clone()).unwrap_err().contains("whole number"));
        // Unset fields (and objects they leave empty) are left out of the body.
        let vars = Vars { prompt: "hi", params: Some(&vals), ..Default::default() };
        assert_eq!(s.render_body(&vars), json!({"p": "hi", "opt": {"type": "off"}, "note": "tag=a"}));
        let all = s.field_values(&json!({"tag": "a", "mode": "on", "effort": "high", "n": 3}).as_object().unwrap().clone()).unwrap();
        let vars = Vars { prompt: "hi", params: Some(&all), ..Default::default() };
        assert_eq!(s.render_body(&vars), json!({"p": "hi", "opt": {"type": "on"}, "effort": "high", "deep": {"x": 3}, "note": "tag=a"}));
        // The settings form gets each field, with an empty choice for an optional select.
        let forms = s.field_forms();
        assert_eq!(forms[0]["options"], json!(["on", "off"]));
        assert_eq!(forms[1]["options"], json!(["", "low", "high"]));
        assert_eq!((forms[3]["label"].as_str(), forms[3]["required"].as_bool()), (Some("Tag"), Some(true)));
    }

    #[test]
    fn bad_fields_are_refused() {
        let body = r#"{"p":"{{prompt}}","x":"{{f}}"}"#;
        assert!(with_fields(r#"[{"key":"f"}]"#, body).is_ok());
        assert!(with_fields(r#"[{"key":"f"},{"key":"g"}]"#, body).unwrap_err().contains("`g` is never used"));
        assert!(with_fields(r#"[{"key":"f"},{"key":"f"}]"#, body).unwrap_err().contains("twice"));
        assert!(with_fields(r#"[{"key":"model"}]"#, r#"{"p":"{{prompt}}"}"#).unwrap_err().contains("built-in"));
        assert!(with_fields(r#"[{"key":"f-1"}]"#, body).unwrap_err().contains("letters, digits and _"));
        assert!(with_fields(r#"[{"key":"f","kind":"select"}]"#, body).unwrap_err().contains("1 to 50"));
        assert!(with_fields(r#"[{"key":"f","kind":"select","options":["a"],"default":"b"}]"#, body).unwrap_err().contains("default"));
        assert!(with_fields(r#"[{"key":"f","kind":"bool","min":1}]"#, body).unwrap_err().contains("min"));
        assert!(with_fields(r#"[{"key":"f","kind":"secret"}]"#, body).is_err());
        assert!(with_fields("[]", body).unwrap_err().contains("unknown placeholder `{{f}}`"));
        // chat.body may use the mapping's fields, and nothing else.
        let chat = |b: &str| format!(r#"{{"name":"t","base_url":"https://a.b","path":"/x","fields":[{{"key":"f"}}],"body":{{"p":"{{{{prompt}}}}"}},"response":{{"text":"a"}},"chat":{{"format":"openai","body":{b}}}}}"#);
        assert!(ProviderSpec::parse(&chat(r#"{"x":"{{f}}"}"#)).is_ok());
        assert!(ProviderSpec::parse(&chat(r#"{"x":"{{model}}"}"#)).unwrap_err().contains("only use the mapping's own fields"));
    }

    #[test]
    fn put_and_merge_build_nested_bodies() {
        let mut v = json!({"a": {"b": 1}});
        put(&mut v, "a.c.d", json!(2));
        merge(&mut v, &json!({"a": {"b": 3}, "e": true}));
        assert_eq!(v, json!({"a": {"b": 3, "c": {"d": 2}}, "e": true}));
    }

    #[test]
    fn dot_paths_reach_into_arrays_and_objects() {
        let v = json!({"choices":[{"message":{"content":"yes"}}]});
        assert_eq!(pick(&v, "choices.0.message.content"), Some(&json!("yes")));
        assert_eq!(pick(&v, "choices.1.message"), None);
    }

    #[test]
    fn a_star_finds_the_answer_after_the_thinking() {
        let v = json!({"content": [{"type": "thinking", "thinking": "hm", "signature": "s"}, {"type": "text", "text": "yes"}, {"type": "text", "text": "more"}]});
        assert_eq!(pick(&v, "content.*.text"), Some(&json!("yes")));
        assert_eq!(pick(&json!({"content": [{"type": "text", "text": "yes"}]}), "content.*.text"), Some(&json!("yes")));
        assert_eq!(pick(&json!({"content": [{"thinking": "hm"}]}), "content.*.text"), None);
        assert_eq!(pick(&json!({"content": []}), "content.*.text"), None);
        assert_eq!(pick(&json!({"content": {"*": 1}}), "content.*"), Some(&json!(1)));
    }

    #[test]
    fn token_counts_add_up() {
        let v = json!({"usage": {"answer": 20, "thinking": 300}});
        assert_eq!(count(&v, "usage.answer"), 20);
        assert_eq!(count(&v, "usage.answer+usage.thinking"), 320);
        assert_eq!(count(&v, "usage.answer + usage.missing"), 20);
        assert_eq!(count(&v, "usage.missing"), 0);
    }
}
