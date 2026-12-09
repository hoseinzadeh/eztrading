//! Conversations with tool use, for the strategy-writing assistant.
//!
//! The assistant works in a loop: the model proposes a strategy through a
//! tool call, the compiler answers, the model repairs it. That needs more than
//! one question and one answer, so it has its own neutral types here
//! ([`ChatMessage`], [`ToolSpec`], [`ChatReply`]) and a [`ChatModel`] trait.
//!
//! Which provider answers is data, as for strategy calls: a connection picks a
//! provider mapping, and the mapping's `chat` section says which wire format
//! the provider speaks ([`ChatFormat`]), where its request goes and where the
//! answer length, temperature and reasoning effort go in the body. Keys, the
//! server address and the connection's call and cost limits work exactly as
//! for strategy calls (see [`crate::registry`]).

use crate::client::{clip, without_url};
use crate::gate::{Limits, Usage};
use crate::registry::{ClockFn, ConnectionConfig, Registry};
use crate::spec::{merge, pick, put, ChatFormat, ProviderSpec};
use crate::AiError;
use serde_json::{json, Map, Value};
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the tool's input object.
    pub input_schema: Value,
}

/// A tool call the model made.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

/// The result of a tool call, sent back to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    /// The [`ToolCall::id`] it answers.
    pub id: String,
    /// The tool's name (some formats match results by name, not id).
    pub name: String,
    pub content: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChatMessage {
    User(String),
    Assistant {
        text: String,
        calls: Vec<ToolCall>,
        /// The turn exactly as the provider returned it, when its format needs
        /// it back unchanged (reasoning blocks, signatures). Only meaningful to
        /// the format that produced it.
        raw: Option<Value>,
    },
    ToolResults(Vec<ToolOutput>),
}

/// Why the model stopped.
#[derive(Debug, Clone, PartialEq)]
pub enum Stop {
    /// It finished its answer.
    Done,
    /// It wants tool results.
    ToolUse,
    /// The answer was cut off at the length limit.
    MaxTokens,
    /// The model or the provider's filter declined.
    Refusal,
    /// Anything else the provider reported.
    Other(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatReply {
    pub text: String,
    pub calls: Vec<ToolCall>,
    pub stop: Stop,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// See [`ChatMessage::Assistant::raw`].
    pub raw: Option<Value>,
}

impl ChatReply {
    /// The reply as a turn of the conversation, to send back next time.
    pub fn to_message(&self) -> ChatMessage {
        ChatMessage::Assistant { text: self.text.clone(), calls: self.calls.clone(), raw: self.raw.clone() }
    }
}

pub struct ChatRequest<'a> {
    pub system: &'a str,
    pub messages: &'a [ChatMessage],
    pub tools: &'a [ToolSpec],
}

/// Something that holds a conversation with tool use. [`HttpChat`] is the real
/// one; tests use stand-ins.
pub trait ChatModel: Send + Sync {
    fn chat(&self, req: &ChatRequest) -> Result<ChatReply, AiError>;
    /// A short description for status lines, e.g. `openai-chat / some-model`.
    fn describe(&self) -> String {
        String::new()
    }
}

/// How the assistant uses a connection. The connection supplies the
/// provider, server, model, key and limits; these are the assistant's own
/// settings on top.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatOptions {
    /// Use this model instead of the connection's.
    pub model: Option<String>,
    pub max_tokens: u32,
    /// Sent only when set (some models refuse a temperature).
    pub temperature: Option<f64>,
    /// Sent only when set, where the mapping's `chat.effort` says.
    pub effort: Option<String>,
    /// For one request.
    pub timeout: Duration,
    /// Extra tries after a rate-limit or server error.
    pub retries: u32,
    /// Longest wait between tries.
    pub max_retry_wait: Duration,
    /// Replies larger than this are refused.
    pub max_reply_bytes: u64,
    /// How long to wait for the connection's per-minute limit to have room
    /// before giving up.
    pub rate_wait: Duration,
}

impl Default for ChatOptions {
    fn default() -> Self {
        ChatOptions {
            model: None,
            max_tokens: 16_000,
            temperature: None,
            effort: None,
            timeout: Duration::from_secs(600),
            retries: 3,
            max_retry_wait: Duration::from_secs(60),
            max_reply_bytes: 4 * 1024 * 1024,
            rate_wait: Duration::from_secs(60),
        }
    }
}

/// A conversation over HTTP, in the format the mapping's `chat` section names.
#[derive(Clone)]
pub struct HttpChat {
    pub spec: ProviderSpec,
    pub base_url: String,
    pub model: String,
    pub key: Option<String>,
    pub opts: ChatOptions,
}

impl std::fmt::Debug for HttpChat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpChat")
            .field("provider", &self.spec.name)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("key", &self.key.as_ref().map(|_| "<set>"))
            .finish()
    }
}

impl HttpChat {
    pub fn new(spec: ProviderSpec, base_url: String, model: String, key: Option<String>, opts: ChatOptions) -> Result<Self, AiError> {
        let chat = spec.chat.as_ref().ok_or_else(|| {
            AiError::Off(format!(
                "provider mapping `{}` has no `chat` section, so it cannot hold a conversation with tool use; add one (see inference-providers/README.md)",
                spec.name
            ))
        })?;
        if opts.effort.as_deref().map_or(false, |e| !e.trim().is_empty()) && chat.effort.is_none() {
            return Err(AiError::Off(format!("provider mapping `{}` has no reasoning-effort setting; leave effort empty", spec.name)));
        }
        if spec.key.required && key.is_none() {
            return Err(AiError::NoKey(spec.name.clone()));
        }
        if model.trim().is_empty() {
            return Err(AiError::Off("choose a model".into()));
        }
        Ok(HttpChat { spec, base_url, model, key, opts })
    }

    fn format(&self) -> ChatFormat {
        self.spec.chat.as_ref().map(|c| c.format).unwrap_or(ChatFormat::Openai)
    }

    fn redact(&self, s: &str) -> String {
        match self.key.as_deref().filter(|k| k.len() >= 4) {
            Some(k) => s.replace(k, "<key>"),
            None => s.to_owned(),
        }
    }

    /// The request body for `req`.
    pub fn body(&self, req: &ChatRequest) -> Value {
        let chat = self.spec.chat.as_ref().expect("checked in new");
        let mut body = match chat.format {
            ChatFormat::Anthropic => anthropic::body(&self.model, req),
            ChatFormat::Openai => openai::body(&self.model, req),
            ChatFormat::Gemini => gemini::body(req),
        };
        let (tokens_at, temp_at) = match chat.format {
            ChatFormat::Gemini => ("generationConfig.maxOutputTokens", "generationConfig.temperature"),
            _ => ("max_tokens", "temperature"),
        };
        put(&mut body, chat.max_tokens.as_deref().unwrap_or(tokens_at), json!(self.opts.max_tokens));
        if let Some(t) = self.opts.temperature {
            put(&mut body, chat.temperature.as_deref().unwrap_or(temp_at), json!(t));
        }
        if let (Some(e), Some(at)) = (self.opts.effort.as_deref().map(str::trim).filter(|e| !e.is_empty()), chat.effort.as_deref()) {
            put(&mut body, at, json!(e));
        }
        merge(&mut body, &Value::Object(chat.body.clone()));
        body
    }

    fn decode(&self, reply: &Value) -> Result<ChatReply, AiError> {
        match self.format() {
            ChatFormat::Anthropic => anthropic::decode(reply),
            ChatFormat::Openai => openai::decode(reply),
            ChatFormat::Gemini => gemini::decode(reply),
        }
    }
}

impl ChatModel for HttpChat {
    fn describe(&self) -> String {
        format!("{} / {}", self.spec.name, self.model)
    }

    fn chat(&self, req: &ChatRequest) -> Result<ChatReply, AiError> {
        let url = format!("{}{}", self.base_url.trim_end_matches('/'), self.spec.render_chat_path(&self.model));
        let vars = crate::spec::Vars { model: &self.model, key: self.key.as_deref(), ..Default::default() };
        let headers = self.spec.render_headers(&vars);
        let body = self.body(req);
        let mut last = AiError::Provider("no attempt was made".into());
        for attempt in 0..=self.opts.retries {
            let (status, retry_after, bytes) =
                match post(&url, &headers, &body, self.opts.timeout, self.opts.max_reply_bytes) {
                    Ok(r) => r,
                    Err(AiError::Provider(m)) => {
                        last = AiError::Provider(self.redact(&m));
                        self.pause(attempt, None);
                        continue;
                    }
                    Err(e) => return Err(e),
                };
            if bytes.len() as u64 > self.opts.max_reply_bytes {
                return Err(AiError::BadReply("the reply is too large".into()));
            }
            let json: Option<Value> = serde_json::from_slice(&bytes).ok();
            if (200..300).contains(&status) {
                let json = json.ok_or_else(|| AiError::BadReply("the reply is not JSON".into()))?;
                return self.decode(&json);
            }
            let msg = json
                .as_ref()
                .and_then(|j| self.spec.response.error.as_deref().and_then(|p| pick(j, p)))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes[..bytes.len().min(300)]).into_owned());
            last = AiError::Provider(format!("HTTP {status}: {}", clip(&self.redact(&msg), 300)));
            // Rate limits and server trouble are worth another try; the rest is not.
            if status == 429 || status >= 500 {
                self.pause(attempt, retry_after);
                continue;
            }
            break;
        }
        Err(last)
    }
}

impl HttpChat {
    fn pause(&self, attempt: u32, retry_after: Option<u64>) {
        if attempt >= self.opts.retries {
            return;
        }
        let wait = retry_after.map(Duration::from_secs).unwrap_or(Duration::from_secs(1 << attempt.min(6)));
        std::thread::sleep(wait.min(self.opts.max_retry_wait));
    }
}

/// One POST, on a thread of its own (reqwest's blocking client must not run on
/// an async runtime's thread). Never follows a redirect, which could carry the
/// key elsewhere.
fn post(url: &str, headers: &[(String, String)], body: &Value, timeout: Duration, max_bytes: u64) -> Result<(u16, Option<u64>, Vec<u8>), AiError> {
    let (url, headers, body) = (url.to_owned(), headers.to_vec(), body.clone());
    std::thread::spawn(move || {
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout.min(Duration::from_secs(10)))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| AiError::Provider(e.to_string()))?;
        let mut req = client.post(&url).json(&body);
        for (k, v) in &headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req.send().map_err(|e| if e.is_timeout() { AiError::Timeout } else { AiError::Provider(without_url(&e)) })?;
        let status = resp.status().as_u16();
        let retry_after = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
        let mut bytes = vec![];
        resp.take(max_bytes + 1).read_to_end(&mut bytes).map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut { AiError::Timeout } else { AiError::Provider(e.to_string()) }
        })?;
        Ok((status, retry_after, bytes))
    })
    .join()
    .map_err(|_| AiError::Provider("the request failed".into()))?
}

fn str_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Anthropic's Messages format.
mod anthropic {
    use super::*;

    pub fn body(model: &str, req: &ChatRequest) -> Value {
        let messages: Vec<Value> = req
            .messages
            .iter()
            .map(|m| match m {
                ChatMessage::User(t) => json!({"role": "user", "content": t}),
                ChatMessage::Assistant { raw: Some(raw), .. } => json!({"role": "assistant", "content": raw}),
                ChatMessage::Assistant { text, calls, raw: None } => {
                    let mut blocks = vec![];
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                    for c in calls {
                        blocks.push(json!({"type": "tool_use", "id": c.id, "name": c.name, "input": c.input}));
                    }
                    json!({"role": "assistant", "content": blocks})
                }
                ChatMessage::ToolResults(rs) => json!({"role": "user", "content": rs.iter().map(|r| json!({
                    "type": "tool_result", "tool_use_id": r.id, "content": r.content, "is_error": r.is_error
                })).collect::<Vec<_>>()}),
            })
            .collect();
        let mut body = json!({"model": model, "messages": messages});
        if !req.system.is_empty() {
            body["system"] = json!(req.system);
        }
        if !req.tools.is_empty() {
            body["tools"] = json!(req
                .tools
                .iter()
                .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.input_schema}))
                .collect::<Vec<_>>());
        }
        body
    }

    pub fn decode(v: &Value) -> Result<ChatReply, AiError> {
        let content = v.get("content").and_then(Value::as_array).ok_or_else(|| AiError::BadReply("no `content` in the reply".into()))?;
        let text = content.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
        let calls = content
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| ToolCall { id: str_of(&b["id"]), name: str_of(&b["name"]), input: b["input"].clone() })
            .collect();
        let stop = match v["stop_reason"].as_str().unwrap_or("") {
            "end_turn" | "stop_sequence" | "" => Stop::Done,
            "tool_use" => Stop::ToolUse,
            "max_tokens" | "model_context_window_exceeded" => Stop::MaxTokens,
            "refusal" => Stop::Refusal,
            other => Stop::Other(other.to_owned()),
        };
        Ok(ChatReply {
            text,
            calls,
            stop,
            input_tokens: v["usage"]["input_tokens"].as_u64().unwrap_or(0),
            output_tokens: v["usage"]["output_tokens"].as_u64().unwrap_or(0),
            raw: Some(Value::Array(content.clone())),
        })
    }
}

/// The Chat Completions format (OpenAI and compatible servers).
mod openai {
    use super::*;

    pub fn body(model: &str, req: &ChatRequest) -> Value {
        let mut messages = vec![];
        if !req.system.is_empty() {
            messages.push(json!({"role": "system", "content": req.system}));
        }
        for m in req.messages {
            match m {
                ChatMessage::User(t) => messages.push(json!({"role": "user", "content": t})),
                ChatMessage::Assistant { text, calls, .. } => {
                    let mut msg = json!({"role": "assistant", "content": if text.is_empty() && !calls.is_empty() { Value::Null } else { json!(text) }});
                    if !calls.is_empty() {
                        msg["tool_calls"] = json!(calls
                            .iter()
                            .map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.input.to_string()}}))
                            .collect::<Vec<_>>());
                    }
                    messages.push(msg);
                }
                ChatMessage::ToolResults(rs) => {
                    for r in rs {
                        let content = if r.is_error { format!("Error: {}", r.content) } else { r.content.clone() };
                        messages.push(json!({"role": "tool", "tool_call_id": r.id, "content": content}));
                    }
                }
            }
        }
        let mut body = json!({"model": model, "messages": messages});
        if !req.tools.is_empty() {
            body["tools"] = json!(req
                .tools
                .iter()
                .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.input_schema}}))
                .collect::<Vec<_>>());
        }
        body
    }

    pub fn decode(v: &Value) -> Result<ChatReply, AiError> {
        let choice = v.get("choices").and_then(|c| c.get(0)).ok_or_else(|| AiError::BadReply("no `choices` in the reply".into()))?;
        let msg = &choice["message"];
        let text = match &msg["content"] {
            Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
            other => str_of(other),
        };
        let calls: Vec<ToolCall> = msg["tool_calls"]
            .as_array()
            .map(|a| {
                a.iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let args = &c["function"]["arguments"];
                        // Arguments are a JSON string; keep it as text if it does not parse,
                        // so the tool reports the problem to the model.
                        let input = match args {
                            Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone())),
                            other => other.clone(),
                        };
                        let id = c["id"].as_str().filter(|s| !s.is_empty()).map(str::to_owned).unwrap_or_else(|| format!("call_{i}"));
                        ToolCall { id, name: str_of(&c["function"]["name"]), input }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let refused = msg["refusal"].as_str().map_or(false, |r| !r.trim().is_empty());
        let stop = match choice["finish_reason"].as_str().unwrap_or("") {
            _ if refused => Stop::Refusal,
            "tool_calls" | "function_call" => Stop::ToolUse,
            "length" => Stop::MaxTokens,
            "content_filter" => Stop::Refusal,
            _ if !calls.is_empty() => Stop::ToolUse,
            "stop" | "" => Stop::Done,
            other => Stop::Other(other.to_owned()),
        };
        Ok(ChatReply {
            text: if refused && text.is_empty() { str_of(&msg["refusal"]) } else { text },
            calls,
            stop,
            input_tokens: v["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
            output_tokens: v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
            raw: None,
        })
    }
}

/// Google's generateContent format.
mod gemini {
    use super::*;

    /// Gemini's function declarations take a subset of JSON Schema.
    fn schema(v: &Value) -> Value {
        match v {
            Value::Object(m) => {
                let mut out = Map::new();
                for (k, v) in m {
                    if k == "additionalProperties" || k == "$schema" {
                        continue;
                    }
                    out.insert(k.clone(), if k == "properties" { props(v) } else { schema(v) });
                }
                Value::Object(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(schema).collect()),
            other => other.clone(),
        }
    }

    fn props(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), schema(v))).collect()),
            other => other.clone(),
        }
    }

    pub fn body(req: &ChatRequest) -> Value {
        let contents: Vec<Value> = req
            .messages
            .iter()
            .map(|m| match m {
                ChatMessage::User(t) => json!({"role": "user", "parts": [{"text": t}]}),
                ChatMessage::Assistant { raw: Some(raw), .. } => raw.clone(),
                ChatMessage::Assistant { text, calls, raw: None } => {
                    let mut parts = vec![];
                    if !text.is_empty() {
                        parts.push(json!({"text": text}));
                    }
                    for c in calls {
                        parts.push(json!({"functionCall": {"name": c.name, "args": c.input}}));
                    }
                    json!({"role": "model", "parts": parts})
                }
                ChatMessage::ToolResults(rs) => json!({"role": "user", "parts": rs.iter().map(|r| json!({
                    "functionResponse": {"name": r.name, "response": {"content": r.content, "is_error": r.is_error}}
                })).collect::<Vec<_>>()}),
            })
            .collect();
        let mut body = json!({"contents": contents});
        if !req.system.is_empty() {
            body["systemInstruction"] = json!({"parts": [{"text": req.system}]});
        }
        if !req.tools.is_empty() {
            body["tools"] = json!([{"functionDeclarations": req.tools.iter().map(|t| json!({
                "name": t.name, "description": t.description, "parameters": schema(&t.input_schema)
            })).collect::<Vec<_>>()}]);
        }
        body
    }

    pub fn decode(v: &Value) -> Result<ChatReply, AiError> {
        let usage = |k: &str| v["usageMetadata"][k].as_u64().unwrap_or(0);
        let (input_tokens, output_tokens) = (usage("promptTokenCount"), usage("candidatesTokenCount") + usage("thoughtsTokenCount"));
        let Some(cand) = v.get("candidates").and_then(|c| c.get(0)) else {
            if v["promptFeedback"]["blockReason"].is_string() {
                return Ok(ChatReply { text: String::new(), calls: vec![], stop: Stop::Refusal, input_tokens, output_tokens, raw: None });
            }
            return Err(AiError::BadReply("no `candidates` in the reply".into()));
        };
        let parts = cand["content"]["parts"].as_array().cloned().unwrap_or_default();
        let text = parts
            .iter()
            .filter(|p| p["thought"] != json!(true))
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let calls: Vec<ToolCall> = parts
            .iter()
            .filter_map(|p| p.get("functionCall"))
            .enumerate()
            .map(|(i, c)| ToolCall {
                id: c["id"].as_str().map(str::to_owned).unwrap_or_else(|| format!("call_{i}")),
                name: str_of(&c["name"]),
                input: c.get("args").cloned().unwrap_or_else(|| json!({})),
            })
            .collect();
        let stop = match cand["finishReason"].as_str().unwrap_or("STOP") {
            _ if !calls.is_empty() => Stop::ToolUse,
            "STOP" | "FINISH_REASON_UNSPECIFIED" => Stop::Done,
            "MAX_TOKENS" => Stop::MaxTokens,
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY" => Stop::Refusal,
            other => Stop::Other(other.to_owned()),
        };
        // The turn goes back as returned: it may carry signatures the API checks.
        let raw = cand.get("content").filter(|c| c["parts"].is_array()).map(|c| {
            let mut c = c.clone();
            if c.get("role").is_none() {
                c["role"] = json!("model");
            }
            c
        });
        Ok(ChatReply { text, calls, stop, input_tokens, output_tokens, raw })
    }
}

/// Counts a conversation's requests against the connection's limits: calls a
/// minute (waiting for room up to `rate_wait`), calls a day and spend a day.
/// The per-question size limit is for strategies' short questions and does not
/// apply here.
struct Metered {
    inner: Arc<dyn ChatModel>,
    usage: Arc<Mutex<Usage>>,
    limits: Limits,
    clock: ClockFn,
    rate_wait: Duration,
}

impl ChatModel for Metered {
    fn describe(&self) -> String {
        self.inner.describe()
    }

    fn chat(&self, req: &ChatRequest) -> Result<ChatReply, AiError> {
        let mut waited = 0u64;
        loop {
            let wait = self.usage.lock().unwrap().minute_wait(&self.limits, (self.clock)());
            if wait == 0 || waited + wait > self.rate_wait.as_secs() {
                break;
            }
            std::thread::sleep(Duration::from_secs(wait));
            waited += wait;
        }
        self.usage.lock().unwrap().admit(&self.limits, 0, (self.clock)()).map_err(AiError::Limit)?;
        let result = self.inner.chat(req);
        self.usage
            .lock()
            .unwrap()
            .record(&self.limits, result.as_ref().map(|r| (r.input_tokens, r.output_tokens)).map_err(|e| e.to_string()));
        result
    }
}

impl Registry {
    /// Answers conversations on connection `name` with `model` instead of over
    /// HTTP (tests).
    pub fn fake_chat(&self, name: &str, model: Arc<dyn ChatModel>) {
        self.chat_fakes.lock().unwrap().insert(name.to_owned(), model);
    }

    /// A conversation model on a saved connection (`""` = the default one),
    /// within that connection's limits.
    pub fn chat_model(&self, name: &str, opts: &ChatOptions) -> Result<Arc<dyn ChatModel>, AiError> {
        let c = self.get(name).ok_or_else(|| AiError::NoConnection(name.to_owned()))?;
        self.chat_model_for(&c, None, opts)
    }

    /// A conversation model on a connection that need not be saved (for
    /// example one given on a command line). `api_key` replaces the saved key;
    /// without one, the saved key or the mapping's environment variable is
    /// used under the usual rules (only for the host it belongs to).
    pub fn chat_model_for(&self, c: &ConnectionConfig, api_key: Option<&str>, opts: &ChatOptions) -> Result<Arc<dyn ChatModel>, AiError> {
        let fake = self.chat_fakes.lock().unwrap().get(&c.name).cloned();
        let inner: Arc<dyn ChatModel> = match fake {
            Some(m) => m,
            None => {
                let spec = self.validate(c).map_err(|e| AiError::Off(format!("AI connection `{}` cannot be used: {e}", c.name)))?;
                let key = match api_key.map(str::trim).filter(|k| !k.is_empty()) {
                    Some(k) => Some(k.to_owned()),
                    None => self.key_for(c, &spec).map(|(k, _)| k),
                };
                let model = opts.model.clone().filter(|m| !m.trim().is_empty()).unwrap_or_else(|| c.model.clone());
                let base = self.effective_base(c, &spec);
                Arc::new(HttpChat::new(spec, base, model, key, opts.clone()).map_err(|e| match e {
                    AiError::NoKey(_) => AiError::NoKey(c.name.clone()),
                    other => other,
                })?)
            }
        };
        Ok(Arc::new(Metered { inner, usage: self.usage_of(&c.name), limits: c.limits.clone(), clock: self.clock(), rate_wait: opts.rate_wait }))
    }

    /// Whether a connection's provider can hold a conversation with tool use.
    pub fn can_chat(&self, c: &ConnectionConfig) -> bool {
        self.provider(&c.provider).map_or(false, |p| p.chat.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// A local stand-in for a provider: answers the n-th request with the n-th
    /// reply (status, extra header line, body) and hands each request (head,
    /// body) back to the test.
    fn stand_in(replies: Vec<(u16, &'static str, &'static str)>) -> (String, mpsc::Receiver<(String, Value)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut replies = replies.into_iter();
            for stream in listener.incoming().flatten() {
                let Some((status, extra, reply)) = replies.next() else { break };
                let mut r = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0; len];
                let _ = std::io::Read::read_exact(&mut r, &mut body);
                let _ = tx.send((head, serde_json::from_slice(&body).unwrap_or(Value::Null)));
                let mut s = stream;
                let _ = write!(s, "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len());
            }
        });
        (addr, rx)
    }

    fn chat(provider: &str, base_url: &str, key: Option<&str>, opts: ChatOptions) -> HttpChat {
        HttpChat::new(example(provider), base_url.into(), "test-model".into(), key.map(str::to_owned), opts).unwrap()
    }

    /// The mapping in one of `examples/inference-providers/`.
    fn example(name: &str) -> ProviderSpec {
        ProviderSpec::parse(&crate::example_mapping(name).to_string()).unwrap()
    }

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "check".into(),
            description: "Check it.".into(),
            input_schema: json!({"type": "object", "properties": {"source": {"type": "string"}}, "required": ["source"], "additionalProperties": false}),
        }]
    }

    /// A conversation two turns in: the user asked, the model called a tool, the tool answered.
    fn history(raw: Option<Value>) -> Vec<ChatMessage> {
        vec![
            ChatMessage::User("write one".into()),
            ChatMessage::Assistant {
                text: "trying".into(),
                calls: vec![ToolCall { id: "c1".into(), name: "check".into(), input: json!({"source": "x"}) }],
                raw,
            },
            ChatMessage::ToolResults(vec![ToolOutput { id: "c1".into(), name: "check".into(), content: "line 1: bad".into(), is_error: true }]),
        ]
    }

    #[test]
    fn every_example_mapping_can_hold_a_conversation() {
        for (name, _) in crate::EXAMPLE_FILES {
            assert!(example(name).chat.is_some(), "{name} has no chat section");
        }
    }

    #[test]
    fn anthropic_format_round_trip() {
        let (url, rx) = stand_in(vec![(
            200,
            "",
            r#"{"content":[{"type":"thinking","thinking":"hm","signature":"s"},{"type":"text","text":"ok"},{"type":"tool_use","id":"c2","name":"check","input":{"source":"y"}}],"stop_reason":"tool_use","usage":{"input_tokens":100,"output_tokens":20}}"#,
        )]);
        let opts = ChatOptions { effort: Some("high".into()), temperature: Some(0.2), max_tokens: 900, ..ChatOptions::default() };
        let m = chat("anthropic", &url, Some("sk-test-123"), opts);
        let msgs = history(Some(json!([{"type": "thinking", "thinking": "x", "signature": "sig"}, {"type": "tool_use", "id": "c1", "name": "check", "input": {"source": "x"}}])));
        let r = m.chat(&ChatRequest { system: "be good", messages: &msgs, tools: &tools() }).unwrap();
        assert_eq!(r.text, "ok");
        assert_eq!(r.calls, vec![ToolCall { id: "c2".into(), name: "check".into(), input: json!({"source": "y"}) }]);
        assert_eq!((r.stop.clone(), r.input_tokens, r.output_tokens), (Stop::ToolUse, 100, 20));
        // The thinking block is kept to be sent back.
        assert_eq!(r.raw.as_ref().unwrap()[0]["type"], "thinking");

        let (head, body) = rx.recv().unwrap();
        assert!(head.starts_with("POST /v1/messages "));
        assert!(head.contains("x-api-key: sk-test-123"));
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["system"], "be good");
        assert_eq!(body["max_tokens"], 900);
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["output_config"]["effort"], "high");
        assert_eq!(body["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][0]["input_schema"]["required"][0], "source");
        // The earlier assistant turn goes back exactly as returned, signatures included.
        assert_eq!(body["messages"][1]["content"][0]["signature"], "sig");
        assert_eq!(body["messages"][2]["content"][0], json!({"type": "tool_result", "tool_use_id": "c1", "content": "line 1: bad", "is_error": true}));
    }

    #[test]
    fn openai_format_round_trip_without_a_key() {
        let (url, rx) = stand_in(vec![(
            200,
            "",
            r#"{"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_9","type":"function","function":{"name":"check","arguments":"{\"source\":\"z\"}"}}]}}],"usage":{"prompt_tokens":40,"completion_tokens":7}}"#,
        )]);
        let m = chat("openai-chat", &url, None, ChatOptions { max_tokens: 500, ..ChatOptions::default() });
        let msgs = history(None);
        let r = m.chat(&ChatRequest { system: "sys", messages: &msgs, tools: &tools() }).unwrap();
        assert_eq!(r.calls, vec![ToolCall { id: "call_9".into(), name: "check".into(), input: json!({"source": "z"}) }]);
        assert_eq!((r.stop, r.input_tokens, r.output_tokens), (Stop::ToolUse, 40, 7));

        let (head, body) = rx.recv().unwrap();
        assert!(head.starts_with("POST /v1/chat/completions "));
        assert!(!head.to_ascii_lowercase().contains("authorization"));
        assert_eq!(body["messages"][0], json!({"role": "system", "content": "sys"}));
        assert_eq!(body["messages"][2]["tool_calls"][0]["function"]["arguments"], json!({"source": "x"}).to_string());
        assert_eq!(body["messages"][3], json!({"role": "tool", "tool_call_id": "c1", "content": "Error: line 1: bad"}));
        assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
        assert_eq!(body["max_tokens"], 500);
        // No temperature unless one is configured.
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn gemini_format_round_trip() {
        let (url, rx) = stand_in(vec![(
            200,
            "",
            r#"{"candidates":[{"finishReason":"STOP","content":{"role":"model","parts":[{"text":"thinking...","thought":true},{"functionCall":{"name":"check","args":{"source":"g"}},"thoughtSignature":"abc"}]}}],"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":3,"thoughtsTokenCount":2}}"#,
        )]);
        let m = chat("gemini", &url, Some("gk-1234"), ChatOptions { max_tokens: 321, ..ChatOptions::default() });
        let msgs = history(None);
        let r = m.chat(&ChatRequest { system: "sys", messages: &msgs, tools: &tools() }).unwrap();
        assert_eq!(r.text, "");
        assert_eq!(r.calls[0].input, json!({"source": "g"}));
        assert_eq!((r.stop.clone(), r.input_tokens, r.output_tokens), (Stop::ToolUse, 11, 5));
        assert_eq!(r.raw.as_ref().unwrap()["parts"][1]["thoughtSignature"], "abc");

        let (head, body) = rx.recv().unwrap();
        assert!(head.starts_with("POST /v1beta/models/test-model:generateContent "), "{head}");
        assert!(head.contains("x-goog-api-key: gk-1234"));
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "sys");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 321);
        assert_eq!(body["contents"][1]["parts"][1]["functionCall"]["name"], "check");
        assert_eq!(body["contents"][2]["parts"][0]["functionResponse"]["response"]["is_error"], true);
        let params = &body["tools"][0]["functionDeclarations"][0]["parameters"];
        assert!(params.get("additionalProperties").is_none());
        assert_eq!(params["properties"]["source"]["type"], "string");
    }

    #[test]
    fn rate_limits_and_server_errors_are_retried_then_reported_without_the_key() {
        let (url, rx) = stand_in(vec![
            (429, "retry-after: 0\r\n", r#"{"error":{"message":"slow down"}}"#),
            (200, "", r#"{"choices":[{"finish_reason":"stop","message":{"content":"done"}}]}"#),
        ]);
        let m = chat("openai-chat", &url, Some("sk-secret-9"), ChatOptions { retries: 2, ..ChatOptions::default() });
        let r = m.chat(&ChatRequest { system: "", messages: &[ChatMessage::User("hi".into())], tools: &[] }).unwrap();
        assert_eq!((r.text.as_str(), r.stop), ("done", Stop::Done));
        assert_eq!(rx.iter().take(2).count(), 2);

        let (url, _rx) = stand_in(vec![(401, "", r#"{"error":{"message":"bad key sk-secret-9"}}"#)]);
        let m = chat("openai-chat", &url, Some("sk-secret-9"), ChatOptions::default());
        let e = m.chat(&ChatRequest { system: "", messages: &[ChatMessage::User("hi".into())], tools: &[] }).unwrap_err();
        assert_eq!(e, AiError::Provider("HTTP 401: bad key <key>".into()));
    }

    #[test]
    fn refusals_and_cut_off_answers_are_reported() {
        let r = openai::decode(&json!({"choices":[{"finish_reason":"stop","message":{"content":null,"refusal":"no"}}]})).unwrap();
        assert_eq!((r.stop, r.text.as_str()), (Stop::Refusal, "no"));
        assert_eq!(anthropic::decode(&json!({"content":[],"stop_reason":"max_tokens"})).unwrap().stop, Stop::MaxTokens);
        assert_eq!(gemini::decode(&json!({"promptFeedback":{"blockReason":"SAFETY"}})).unwrap().stop, Stop::Refusal);
        assert!(matches!(openai::decode(&json!({"error": "x"})), Err(AiError::BadReply(_))));
    }

    #[test]
    fn mappings_without_a_chat_section_or_effort_setting_are_refused() {
        let parse = example;
        let e = HttpChat::new(parse("ollama"), "http://127.0.0.1:1".into(), "m".into(), None, ChatOptions { effort: Some("high".into()), ..ChatOptions::default() }).unwrap_err();
        assert!(e.to_string().contains("effort"), "{e}");
        let mut spec = parse("gemini");
        assert_eq!(HttpChat::new(spec.clone(), "https://x".into(), "m".into(), None, ChatOptions::default()).unwrap_err(), AiError::NoKey("gemini".into()));
        spec.chat = None;
        let e = HttpChat::new(spec, "https://x".into(), "m".into(), Some("k".into()), ChatOptions::default()).unwrap_err();
        assert!(e.to_string().contains("no `chat` section"), "{e}");
    }

    struct Canned;
    impl ChatModel for Canned {
        fn chat(&self, _: &ChatRequest) -> Result<ChatReply, AiError> {
            Ok(ChatReply { text: "hi".into(), calls: vec![], stop: Stop::Done, input_tokens: 1_000_000, output_tokens: 0, raw: None })
        }
    }

    #[test]
    fn registry_conversations_use_the_connection_and_its_limits() {
        let now = Arc::new(std::sync::atomic::AtomicU64::new(1_000_000));
        let n2 = now.clone();
        let reg = Registry::in_memory(Arc::new(|_| None)).with_clock(Arc::new(move || n2.load(std::sync::atomic::Ordering::SeqCst)));
        for name in ["openai-chat", "anthropic"] {
            reg.save_provider(&crate::example_mapping(name)).unwrap();
        }
        let mut c: ConnectionConfig = serde_json::from_value(json!({
            "name": "writer", "provider": "openai-chat", "model": "m1", "calls_per_minute": 1, "calls_per_day": 3,
            "input_cost_per_mtok": 1.0, "output_cost_per_mtok": 1.0, "max_cost_per_day": 1.5, "max_prompt_chars": 100
        }))
        .unwrap();
        reg.save(&c, None, false).unwrap();
        reg.fake_chat("writer", Arc::new(Canned));
        let opts = ChatOptions { rate_wait: Duration::ZERO, ..ChatOptions::default() };
        let m = reg.chat_model("", &opts).unwrap();
        // Long prompts are fine: the question-size limit is for strategies' calls.
        let long = "x".repeat(10_000);
        let req = ChatRequest { system: &long, messages: &[], tools: &[] };
        assert_eq!(m.chat(&req).unwrap().text, "hi");
        assert!(matches!(m.chat(&req), Err(AiError::Limit(e)) if e.contains("a minute")));
        now.fetch_add(61, std::sync::atomic::Ordering::SeqCst);
        // The first call spent 1.0 of the 1.5 cap; the second takes it over, the third is refused.
        m.chat(&req).unwrap();
        now.fetch_add(61, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(m.chat(&req), Err(AiError::Limit(e)) if e.contains("cost")));

        // An unsaved connection with a provider that needs a key and has none.
        c.name = "other".into();
        c.provider = "anthropic".into();
        assert_eq!(reg.chat_model_for(&c, None, &opts).err(), Some(AiError::NoKey("other".into())));
        assert!(reg.chat_model_for(&c, Some("k-123"), &opts).is_ok());
        assert!(matches!(reg.chat_model("missing", &opts), Err(AiError::NoConnection(_))));
    }
}
