//! A small client for one MCP server (Model Context Protocol), over its Streamable
//! HTTP transport: open a session, list the tools, call one.
//!
//! What decides whether an order may be sent again is kept apart from everything else:
//! a [`Fault`] says whether the server certainly did not take the request.

use reqwest::blocking::{Client, Response};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::time::{Duration, Instant};

/// The revision this client was written against. A server may answer with an older one.
pub const PROTOCOL: &str = "2025-11-25";
const KNOWN: [&str; 4] = [PROTOCOL, "2025-06-18", "2025-03-26", "2024-11-05"];
/// The largest reply read.
const MAX_REPLY: u64 = 16 << 20;
const MAX_TOOL_PAGES: usize = 50;

/// Why a request to the server did not give a result.
#[derive(Debug, Clone, PartialEq)]
pub enum Fault {
    /// 401: the request was refused before it was looked at. Holds the `WWW-Authenticate` header.
    SignIn(String),
    /// The session is over (404); the request was not taken.
    SessionEnded,
    /// Another HTTP status. The server answered.
    Status(u16, String),
    /// A JSON-RPC error: code and message.
    Rpc(i64, String),
    /// No answer, or one that cannot be read: a call may or may not have been carried out.
    Lost(String),
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fault::SignIn(_) => write!(f, "the server asks for a sign-in"),
            Fault::SessionEnded => write!(f, "the server ended the session"),
            Fault::Status(s, t) if t.is_empty() => write!(f, "HTTP {s}"),
            Fault::Status(s, t) => write!(f, "HTTP {s}: {t}"),
            Fault::Rpc(c, m) => write!(f, "{m} ({c})"),
            Fault::Lost(m) => write!(f, "{m}"),
        }
    }
}

/// What a tool answered.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolReply {
    /// The structured result, or the text read as JSON, or the text itself.
    pub value: Value,
    /// The tool reports a failure; `value` says which.
    pub failed: bool,
}

/// An open session with one server.
pub struct Session {
    client: Client,
    url: String,
    timeout: Duration,
    headers: BTreeMap<String, String>,
    id: Option<String>,
    version: String,
    next: u64,
    /// Every tool the server offers: name and input schema.
    pub tools: BTreeMap<String, Value>,
}

impl Session {
    /// Says hello and reads the list of tools. Nothing here changes anything at the server.
    pub fn open(client: Client, url: &str, timeout: Duration, headers: BTreeMap<String, String>, token: Option<&str>) -> Result<Session, Fault> {
        let mut s = Session { client, url: url.to_owned(), timeout, headers, id: None, version: PROTOCOL.into(), next: 1, tools: BTreeMap::new() };
        let hello = json!({ "protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": { "name": "eztrading", "version": env!("CARGO_PKG_VERSION") } });
        let r = s.request("initialize", hello, token)?;
        let version = r.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
        if !KNOWN.contains(&version) {
            return Err(Fault::Status(200, format!("the server speaks MCP `{}`, which is not supported", version.chars().take(40).collect::<String>())));
        }
        s.version = version.to_owned();
        if r.pointer("/capabilities/tools").is_none() {
            return Err(Fault::Status(200, "the server offers no tools".into()));
        }
        s.post(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), token).map(drop)?;
        s.read_tools(token)?;
        Ok(s)
    }

    fn read_tools(&mut self, token: Option<&str>) -> Result<(), Fault> {
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let r = self.request("tools/list", cursor.as_ref().map_or(json!({}), |c| json!({ "cursor": c })), token)?;
            for t in r.get("tools").and_then(Value::as_array).into_iter().flatten() {
                if let Some(name) = t.get("name").and_then(Value::as_str) {
                    self.tools.insert(name.to_owned(), t.get("inputSchema").cloned().unwrap_or(Value::Null));
                }
            }
            let next = r.get("nextCursor").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_owned);
            if next.is_none() || next == cursor {
                return Ok(());
            }
            cursor = next;
        }
        Err(Fault::Lost("the list of tools has no end".into()))
    }

    /// What is wrong with calling `tool` with these arguments, judging by its schema.
    pub fn problem(&self, tool: &str, args: &[String]) -> Option<String> {
        let Some(schema) = self.tools.get(tool) else {
            return Some(format!("the server has no tool `{tool}`"));
        };
        let props = schema.get("properties").and_then(Value::as_object);
        let open = matches!(schema.get("additionalProperties"), Some(Value::Bool(true) | Value::Object(_)));
        if let Some(extra) = args.iter().find(|a| !open && !props.is_some_and(|p| p.contains_key(*a))) {
            return Some(format!("the tool `{tool}` takes no `{extra}`"));
        }
        let required = schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
        required.into_iter().find(|r| !args.iter().any(|a| a == r)).map(|r| format!("the tool `{tool}` also needs `{r}`"))
    }

    /// Calls a tool. Sent once.
    pub fn call(&mut self, tool: &str, args: Value, token: Option<&str>) -> Result<ToolReply, Fault> {
        let args = fit(args, self.tools.get(tool).unwrap_or(&Value::Null));
        let r = self.request("tools/call", json!({ "name": tool, "arguments": args }), token)?;
        let failed = r.get("isError").and_then(Value::as_bool).unwrap_or(false);
        let texts: Vec<&str> = r.get("content").and_then(Value::as_array).into_iter().flatten().filter_map(|c| c.get("text").and_then(Value::as_str)).collect();
        let value = match r.get("structuredContent") {
            Some(v) if !v.is_null() => v.clone(),
            _ => {
                let text = texts.join("\n");
                serde_json::from_str(&text).unwrap_or(Value::String(text))
            }
        };
        Ok(ToolReply { value, failed })
    }

    fn request(&mut self, method: &str, params: Value, token: Option<&str>) -> Result<Value, Fault> {
        let id = self.next;
        self.next += 1;
        let deadline = Instant::now() + self.timeout;
        let resp = self.post(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }), token)?;
        if method == "initialize" {
            self.id = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_owned);
        }
        let stream = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|c| c.trim().to_ascii_lowercase().starts_with("text/event-stream"));
        let answer = if stream { from_stream(resp, id, deadline)? } else { from_body(resp, id)? };
        if let Some(e) = answer.get("error") {
            let text = e.get("message").and_then(Value::as_str).unwrap_or("error").chars().take(300).collect();
            return Err(Fault::Rpc(e.get("code").and_then(Value::as_i64).unwrap_or(0), text));
        }
        answer.get("result").cloned().ok_or_else(|| Fault::Lost("the server's reply has neither a result nor an error".into()))
    }

    /// One HTTP request, returned once the status says it was taken.
    fn post(&self, message: &Value, token: Option<&str>) -> Result<Response, Fault> {
        let mut rq = self.client.post(&self.url).json(message).header("Accept", "application/json, text/event-stream");
        for (k, v) in &self.headers {
            rq = rq.header(k, v);
        }
        if let Some(t) = token {
            rq = rq.bearer_auth(t);
        }
        if let Some(id) = &self.id {
            rq = rq.header("Mcp-Session-Id", id);
        }
        if message.get("method").and_then(Value::as_str) != Some("initialize") {
            rq = rq.header("MCP-Protocol-Version", &self.version);
        }
        let resp = rq.send().map_err(|e| Fault::Lost(format!("no answer: {}", e.without_url())))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let challenge = resp.headers().get("www-authenticate").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
        match status.as_u16() {
            401 => Err(Fault::SignIn(challenge)),
            404 if self.id.is_some() => Err(Fault::SessionEnded),
            s => {
                let mut raw = String::new();
                let _ = resp.take(4096).read_to_string(&mut raw);
                let said = serde_json::from_str::<Value>(&raw).ok().and_then(|v| ["/error/message", "/error_description", "/message", "/detail", "/error"].iter().find_map(|p| v.pointer(p)?.as_str().map(str::to_owned)));
                Err(Fault::Status(s, said.unwrap_or(raw).chars().take(200).collect()))
            }
        }
    }
}

fn is_answer(v: &Value, id: u64) -> bool {
    v.get("id").and_then(Value::as_u64) == Some(id) && v.get("method").is_none()
}

fn from_body(resp: Response, id: u64) -> Result<Value, Fault> {
    let mut raw = String::new();
    resp.take(MAX_REPLY).read_to_string(&mut raw).map_err(|e| Fault::Lost(format!("the reply broke off: {e}")))?;
    let v: Value = serde_json::from_str(&raw).map_err(|_| Fault::Lost("the reply is not JSON".into()))?;
    let answer = match v {
        Value::Array(a) => a.into_iter().find(|x| is_answer(x, id)),
        v => Some(v).filter(|v| is_answer(v, id)),
    };
    answer.ok_or_else(|| Fault::Lost("the reply answers another request".into()))
}

/// Reads server-sent events until the one that answers request `id`.
fn from_stream(resp: Response, id: u64, deadline: Instant) -> Result<Value, Fault> {
    let mut lines = BufReader::new(resp.take(MAX_REPLY));
    let mut data = String::new();
    loop {
        if Instant::now() > deadline {
            return Err(Fault::Lost("the server did not finish its answer in time".into()));
        }
        let mut line = String::new();
        let n = lines.read_line(&mut line).map_err(|e| Fault::Lost(format!("the reply broke off: {e}")))?;
        let text = line.trim_end_matches(['\r', '\n']);
        if let Some(d) = text.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
        if text.is_empty() || n == 0 {
            // Other messages on the stream are notices; only the answer matters here.
            if let Some(v) = serde_json::from_str::<Value>(&data).ok().filter(|v| is_answer(v, id)) {
                return Ok(v);
            }
            data.clear();
        }
        if n == 0 {
            return Err(Fault::Lost("the reply ended without an answer".into()));
        }
    }
}

/// Numbers as text, or text as numbers, where the tool's schema asks for the other one.
fn fit(args: Value, schema: &Value) -> Value {
    let Value::Object(args) = args else { return args };
    let Some(props) = schema.get("properties").and_then(Value::as_object) else { return Value::Object(args) };
    let out: Map<String, Value> = args
        .into_iter()
        .map(|(k, v)| {
            let takes = props.get(&k).map(types).unwrap_or_default();
            let has = |t: &str| takes.iter().any(|x| x == t);
            let v = match &v {
                Value::String(s) if !has("string") && (has("number") || has("integer")) => match s.parse::<i64>() {
                    Ok(n) => json!(n),
                    Err(_) => s.parse::<f64>().ok().filter(|n| n.is_finite() && has("number")).map_or(v, |n| json!(n)),
                },
                Value::Number(n) if has("string") && !has("number") && !has("integer") => json!(n.to_string()),
                _ => v,
            };
            (k, v)
        })
        .collect();
    Value::Object(out)
}

fn types(schema: &Value) -> Vec<String> {
    let mut out: Vec<String> = match schema.get("type") {
        Some(Value::String(t)) => vec![t.clone()],
        Some(Value::Array(a)) => a.iter().filter_map(|t| t.as_str().map(str::to_owned)).collect(),
        _ => vec![],
    };
    for any in ["anyOf", "oneOf"] {
        out.extend(schema.get(any).and_then(Value::as_array).into_iter().flatten().flat_map(types));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_take_the_type_the_tool_asks_for() {
        let schema = json!({ "properties": { "a": { "type": "number" }, "b": { "type": "string" }, "c": { "anyOf": [{ "type": "integer" }, { "type": "null" }] }, "d": { "type": ["string", "number"] }, "e": { "type": "integer" } } });
        let got = fit(json!({ "a": "1.5", "b": 2, "c": "3", "d": "4", "e": "1.5", "f": "6" }), &schema);
        assert_eq!(got, json!({ "a": 1.5, "b": "2", "c": 3, "d": "4", "e": "1.5", "f": "6" }));
    }
}
