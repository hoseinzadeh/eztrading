//! The assistant end to end through a saved AI connection, against local
//! stand-ins for three kinds of provider API. No real keys, no network.

use ezt_agent::agent::{self, Context, Task};
use ezt_agent::compiler::{Report, Validator};
use ezt_agent::prompts::Prompts;
use ezt_agent::settings::{self, Settings};
use ezt_inference::{ConnectionConfig, Registry};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{mpsc, Arc};

/// Accepts any source containing OKAY.
struct Fake;
impl Validator for Fake {
    fn check(&self, source: &str) -> Report {
        if source.contains("OKAY") { Report::ok() } else { Report::failed("(1,1): syntax error") }
    }
}

/// Answers the n-th request with the n-th body and hands each request (head, body) back.
fn stand_in(replies: Vec<Value>) -> (String, mpsc::Receiver<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut replies = replies.into_iter();
        for stream in listener.incoming().flatten() {
            let Some(reply) = replies.next() else { break };
            let mut r = BufReader::new(stream.try_clone().unwrap());
            let (mut head, mut len) = (String::new(), 0usize);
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
            let _ = r.read_exact(&mut body);
            let _ = tx.send((head, serde_json::from_slice(&body).unwrap_or(Value::Null)));
            let reply = reply.to_string();
            let mut s = stream;
            let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len());
        }
    });
    (addr, rx)
}

/// The example mapping file for `provider`, as shipped in `examples/inference-providers/`.
fn example(provider: &str) -> Value {
    let path = format!("{}/../../examples/inference-providers/{provider}.json", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A store with the provider's example mapping imported and one AI connection
/// (and its key) pointing at `url`. Nothing is built in, so both must be added.
fn workspace(provider: &str, url: &str) -> (tempfile::TempDir, Registry) {
    let dir = tempfile::tempdir().unwrap();
    let reg = Registry::in_workspace(dir.path(), Arc::new(|_| None));
    reg.import(&example(provider)).unwrap();
    let c: ConnectionConfig = serde_json::from_value(json!({
        "name": "brain", "provider": provider, "base_url": url, "model": "connection-model",
        "calls_per_minute": 60, "calls_per_day": 100
    }))
    .unwrap();
    reg.save(&c, Some("test-key-123"), false).unwrap();
    (dir, reg)
}

fn run(reg: &Registry, s: &Settings, task: Task) -> Result<agent::Outcome, String> {
    let llm = settings::model(reg, s)?;
    let prompts = Prompts::builtin();
    let ctx = Context { llm: &*llm, validator: &Fake, stdlib: "", prompts: &prompts, on_text: None };
    agent::run(&ctx, task, &s.config(false, false))
}

fn settings(json: Value) -> Settings {
    Settings::default().with(&json).unwrap()
}

#[test]
fn openai_style_provider_writes_a_strategy() {
    let (url, rx) = stand_in(vec![
        json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null, "tool_calls": [
            {"id": "call_1", "type": "function", "function": {"name": "check_strategy", "arguments": "{\"source\": \"broken\"}"}}]}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 20}}),
        json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "Fixed it.", "tool_calls": [
            {"id": "call_2", "type": "function", "function": {"name": "submit_strategy", "arguments": "{\"source\": \"OKAY v2\", \"summary\": \"buys dips\"}"}}]}}],
            "usage": {"prompt_tokens": 150, "completion_tokens": 30}}),
    ]);
    let (_dir, reg) = workspace("openai-chat", &url);
    let s = settings(json!({"connection": "brain", "model": "chosen-model", "max_tokens": 1234}));
    let out = run(&reg, &s, Task::Generate("buy the dip")).unwrap();
    assert_eq!((out.source.as_deref(), out.summary.as_str()), (Some("OKAY v2"), "buys dips"));
    assert_eq!((out.turns, out.input_tokens, out.output_tokens), (2, 250, 50));

    let (head, first) = rx.recv().unwrap();
    assert!(head.starts_with("POST /v1/chat/completions"), "{head}");
    assert!(head.to_ascii_lowercase().contains("authorization: bearer test-key-123"), "{head}");
    assert_eq!((first["model"].clone(), first["max_tokens"].clone()), (json!("chosen-model"), json!(1234)));
    assert_eq!(first["messages"][0]["role"], "system");
    assert!(first["messages"][1]["content"].as_str().unwrap().contains("buy the dip"));
    let names: Vec<&str> = first["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["check_strategy", "submit_strategy"]);

    // The compiler's complaint went back as the tool's answer.
    let (_, second) = rx.recv().unwrap();
    let last = second["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!((last["role"].clone(), last["tool_call_id"].clone()), (json!("tool"), json!("call_1")));
    assert!(last["content"].as_str().unwrap().contains("syntax error"), "{last}");
}

#[test]
fn anthropic_provider_explains_a_strategy_with_the_connection_model() {
    let (url, rx) = stand_in(vec![json!({
        "stop_reason": "end_turn",
        "content": [{"type": "text", "text": "It buys when the price falls."}],
        "usage": {"input_tokens": 40, "output_tokens": 9}
    })]);
    let (_dir, reg) = workspace("anthropic", &url);
    let s = settings(json!({"effort": "low"}));
    let out = run(&reg, &s, Task::Explain("machine M {}")).unwrap();
    assert_eq!(out.summary, "It buys when the price falls.");
    assert_eq!(out.source, None);

    let (head, body) = rx.recv().unwrap();
    assert!(head.starts_with("POST /v1/messages"), "{head}");
    assert!(head.to_ascii_lowercase().contains("x-api-key: test-key-123"), "{head}");
    assert_eq!(body["model"], "connection-model");
    assert_eq!(body["output_config"]["effort"], "low");
    assert!(body["system"].as_str().is_some() || body["system"].is_array(), "{body}");
}

#[test]
fn gemini_provider_writes_a_strategy() {
    let (url, rx) = stand_in(vec![json!({
        "candidates": [{"finishReason": "STOP", "content": {"role": "model", "parts": [
            {"functionCall": {"name": "submit_strategy", "args": {"source": "OKAY", "summary": "simple"}}}]}}],
        "usageMetadata": {"promptTokenCount": 70, "candidatesTokenCount": 12}
    })]);
    let (_dir, reg) = workspace("gemini", &url);
    let out = run(&reg, &settings(json!({})), Task::Generate("anything")).unwrap();
    assert_eq!(out.source.as_deref(), Some("OKAY"));
    let (head, body) = rx.recv().unwrap();
    assert!(head.contains("connection-model"), "{head}");
    assert_eq!(body["generationConfig"]["maxOutputTokens"], 16000);
    assert!(body["tools"][0]["functionDeclarations"].is_array(), "{body}");
}

#[test]
fn a_missing_connection_says_where_to_set_one_up() {
    let dir = tempfile::tempdir().unwrap();
    let reg = Registry::in_workspace(dir.path(), Arc::new(|_| None));
    let e = run(&reg, &settings(json!({})), Task::Explain("x")).unwrap_err();
    assert!(e.contains("AI connections"), "{e}");
}
