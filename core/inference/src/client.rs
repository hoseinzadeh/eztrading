//! Calls a provider over HTTP, as its mapping describes.

use crate::spec::{pick, ProviderSpec, Vars};
use crate::{AiError, Answer, Model, Prompt};
use serde_json::Value;
use std::io::Read;
use std::time::Duration;

/// Replies larger than this are cut off and treated as bad.
const MAX_REPLY_BYTES: u64 = 256 * 1024;

#[derive(Clone)]
pub struct HttpModel {
    pub spec: ProviderSpec,
    pub base_url: String,
    pub model: String,
    /// The connection's own system prompt; a call's system text is added after it.
    pub system: String,
    pub max_tokens: u32,
    pub temperature: f64,
    pub timeout: Duration,
    pub key: Option<String>,
    /// Values for the mapping's own fields (see `ProviderSpec::field_values`).
    pub params: serde_json::Map<String, Value>,
}

impl std::fmt::Debug for HttpModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpModel")
            .field("provider", &self.spec.name)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("key", &self.key.as_ref().map(|_| "<set>"))
            .finish()
    }
}

impl HttpModel {
    /// Removes the key from text that may be shown or logged.
    fn redact(&self, s: &str) -> String {
        let mut out = s.to_owned();
        if let Some(k) = self.key.as_deref().filter(|k| k.len() >= 4) {
            out = out.replace(k, "<key>");
        }
        out
    }
}

impl Model for HttpModel {
    fn complete(&self, prompt: &Prompt) -> Result<Answer, AiError> {
        let system = match (self.system.trim(), prompt.system.trim()) {
            ("", s) | (s, "") => s.to_owned(),
            (a, b) => format!("{a}\n\n{b}"),
        };
        let vars = Vars {
            model: &self.model,
            system: &system,
            prompt: &prompt.prompt,
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            key: self.key.as_deref(),
            params: Some(&self.params),
        };
        if self.spec.key.required && self.key.is_none() {
            return Err(AiError::NoKey(self.spec.name.clone()));
        }
        let url = format!("{}{}", self.base_url.trim_end_matches('/'), self.spec.render_path(&vars));
        let headers = self.spec.render_headers(&vars);
        let body = self.spec.render_body(&vars);
        let timeout = self.timeout;

        // On a thread of its own: reqwest's blocking client must not run (or be
        // dropped) on an async runtime's thread, and callers may be on one.
        let handle = std::thread::spawn(move || -> Result<(u16, Vec<u8>), AiError> {
            let client = reqwest::blocking::Client::builder()
                .timeout(timeout)
                .connect_timeout(timeout.min(Duration::from_secs(10)))
                // Never follow a redirect: it could carry the key elsewhere.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| AiError::Provider(e.to_string()))?;
            let mut req = client.post(&url).json(&body);
            for (k, v) in &headers {
                req = req.header(k.as_str(), v.as_str());
            }
            let resp = req.send().map_err(|e| if e.is_timeout() { AiError::Timeout } else { AiError::Provider(without_url(&e)) })?;
            let status = resp.status().as_u16();
            let mut bytes = vec![];
            resp.take(MAX_REPLY_BYTES + 1).read_to_end(&mut bytes).map_err(|e| {
                if e.kind() == std::io::ErrorKind::TimedOut { AiError::Timeout } else { AiError::Provider(e.to_string()) }
            })?;
            Ok((status, bytes))
        });
        let (status, bytes) = handle.join().map_err(|_| AiError::Provider("the request failed".into()))?.map_err(|e| match e {
            AiError::Provider(m) => AiError::Provider(self.redact(&m)),
            other => other,
        })?;
        if bytes.len() as u64 > MAX_REPLY_BYTES {
            return Err(AiError::BadReply("the reply is too large".into()));
        }
        let json: Option<Value> = serde_json::from_slice(&bytes).ok();
        if !(200..300).contains(&status) {
            let msg = json
                .as_ref()
                .and_then(|j| self.spec.response.error.as_deref().and_then(|p| pick(j, p)))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_else(|| String::from_utf8_lossy(&bytes[..bytes.len().min(300)]).into_owned());
            return Err(AiError::Provider(format!("HTTP {status}: {}", clip(&self.redact(&msg), 300))));
        }
        let json = json.ok_or_else(|| AiError::BadReply("the reply is not JSON".into()))?;
        let text = match pick(&json, &self.spec.response.text) {
            Some(Value::String(s)) => s.clone(),
            Some(other) if !other.is_null() => other.to_string(),
            _ => {
                let err = self.spec.response.error.as_deref().and_then(|p| pick(&json, p)).map(|v| v.to_string());
                return Err(match err {
                    Some(e) => AiError::Provider(clip(&self.redact(&e), 300)),
                    None => AiError::BadReply(format!("no answer at `{}`", self.spec.response.text)),
                });
            }
        };
        let count = |p: &Option<String>| p.as_deref().and_then(|p| pick(&json, p)).and_then(Value::as_u64).unwrap_or(0);
        Ok(Answer { text, input_tokens: count(&self.spec.response.input_tokens), output_tokens: count(&self.spec.response.output_tokens) })
    }
}

/// reqwest errors include the URL; keep only the cause.
pub(crate) fn without_url(e: &reqwest::Error) -> String {
    let mut s = e.to_string();
    if let Some(u) = e.url() {
        s = s.replace(u.as_str(), "the provider");
    }
    s
}

pub(crate) fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_owned()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// A local stand-in for a provider: answers each request with `reply`
    /// and hands the raw request (head and body) back to the test.
    pub fn stand_in(status: u16, reply: &'static str, delay: Duration) -> (String, mpsc::Receiver<(String, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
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
                let _ = r.read_exact(&mut body);
                let _ = tx.send((head, String::from_utf8_lossy(&body).into_owned()));
                std::thread::sleep(delay);
                let mut s = stream;
                let _ = write!(s, "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len());
            }
        });
        (addr, rx)
    }

    pub fn model(provider: &str, base_url: &str, key: Option<&str>) -> HttpModel {
        HttpModel {
            spec: ProviderSpec::parse(&crate::example_mapping(provider).to_string()).unwrap(),
            base_url: base_url.into(),
            model: "test-model".into(),
            system: "Be brief.".into(),
            max_tokens: 50,
            temperature: 0.0,
            timeout: Duration::from_secs(5),
            key: key.map(str::to_owned),
            params: Default::default(),
        }
    }

    #[test]
    fn anthropic_shaped_call() {
        let (url, rx) = stand_in(200, r#"{"content":[{"type":"text","text":"bullish"}],"usage":{"input_tokens":12,"output_tokens":3}}"#, Duration::ZERO);
        let m = model("anthropic", &url, Some("sk-test-123"));
        let a = m.complete(&Prompt { system: "One word.".into(), prompt: "Mood?".into() }).unwrap();
        assert_eq!(a, Answer { text: "bullish".into(), input_tokens: 12, output_tokens: 3 });
        let (head, body) = rx.recv().unwrap();
        assert!(head.starts_with("POST /v1/messages "));
        assert!(head.contains("x-api-key: sk-test-123"));
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["max_tokens"], 50);
        assert_eq!(body["system"], "Be brief.\n\nOne word.");
        assert_eq!(body["messages"][0]["content"], "Mood?");
    }

    #[test]
    fn openai_shaped_call_without_a_key_sends_no_auth_header() {
        let (url, rx) = stand_in(200, r#"{"choices":[{"message":{"content":"hold"}}],"usage":{"prompt_tokens":7,"completion_tokens":1}}"#, Duration::ZERO);
        let m = model("openai-chat", &url, None);
        let a = m.complete(&Prompt { system: String::new(), prompt: "Action?".into() }).unwrap();
        assert_eq!(a.text, "hold");
        assert_eq!((a.input_tokens, a.output_tokens), (7, 1));
        let (head, body) = rx.recv().unwrap();
        assert!(!head.to_ascii_lowercase().contains("authorization"));
        assert!(body.contains("\"temperature\":0.0"));
    }

    #[test]
    fn provider_errors_are_reported_without_the_key() {
        let (url, _rx) = stand_in(401, r#"{"error":{"message":"bad key sk-test-123"}}"#, Duration::ZERO);
        let e = model("anthropic", &url, Some("sk-test-123")).complete(&Prompt { system: String::new(), prompt: "x".into() }).unwrap_err();
        assert_eq!(e, AiError::Provider("HTTP 401: bad key <key>".into()));
    }

    #[test]
    fn slow_providers_time_out() {
        let (url, _rx) = stand_in(200, r#"{"content":[{"text":"late"}]}"#, Duration::from_secs(3));
        let mut m = model("anthropic", &url, Some("k"));
        m.timeout = Duration::from_millis(300);
        let e = m.complete(&Prompt { system: String::new(), prompt: "x".into() }).unwrap_err();
        assert_eq!(e, AiError::Timeout);
    }

    #[test]
    fn a_missing_required_key_is_refused_before_calling() {
        let e = model("anthropic", "http://127.0.0.1:9", None).complete(&Prompt::default()).unwrap_err();
        assert_eq!(e, AiError::NoKey("anthropic".into()));
    }

    #[test]
    fn replies_without_the_answer_are_bad() {
        let (url, _rx) = stand_in(200, r#"{"something":"else"}"#, Duration::ZERO);
        let e = model("ollama", &url, None).complete(&Prompt { system: String::new(), prompt: "x".into() }).unwrap_err();
        assert!(matches!(e, AiError::BadReply(_)), "{e:?}");
    }
}
