//! Chat mode: a conversation about one strategy in which the model can change the editor, run
//! tests and run backtests, not only talk. The browser keeps the conversation and sends it
//! again with each message; nothing is kept here between requests.

use crate::agent::{policy, Config, Context};
use crate::prompts::Prompts;
use ezt_inference::{ChatMessage, ChatRequest, Stop, ToolOutput, ToolSpec};
use serde_json::{json, Value};

/// What the chat's tools need from the application that hosts it (the compiler is in [`Context`]).
pub trait Host {
    /// Runs test cases (an object, or a string of JSON) against a strategy. The first line of
    /// the answer is a one-line summary.
    fn run_tests(&self, source: &str, tests: &Value) -> Result<String, String>;
    /// Simulates a strategy on generated or supplied prices; `input` holds `params`, `generator`,
    /// `csv` and `symbol`. The first line of the answer is a one-line summary.
    fn backtest(&self, source: &str, input: &Value) -> Result<String, String>;
}

/// A tool the model used, for showing in the conversation.
pub struct ToolEvent<'a> {
    pub name: &'a str,
    pub ok: bool,
    /// One line.
    pub summary: String,
    /// The tool's whole answer (cut to a sensible length).
    pub detail: String,
    /// The new editor content, for an accepted `update_editor`.
    pub source: Option<&'a str>,
}

#[derive(Debug, Default)]
pub struct ChatOutcome {
    /// Everything the model said in this exchange (what the history should keep).
    pub reply: String,
    /// The strategy as last put in the editor, if the model changed it.
    pub source: Option<String>,
    pub turns: usize,
    pub tool_calls: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

const MAX_TOOL_TEXT: usize = 6000;

pub fn tool_specs() -> Vec<ToolSpec> {
    let source = json!({ "type": "string", "description": "The complete contents of the .sm file." });
    vec![
        ToolSpec {
            name: "check_strategy".into(),
            description: "Compile a draft with the real compiler and lints, without changing the editor. Returns OK or the errors with line numbers.".into(),
            input_schema: json!({ "type": "object", "properties": { "source": source }, "required": ["source"], "additionalProperties": false }),
        },
        ToolSpec {
            name: "update_editor".into(),
            description: "Replace the editor's content with a complete new version of the strategy. It is checked first and refused if it does not compile. Use it for every change the user asks for.".into(),
            input_schema: json!({ "type": "object", "properties": { "source": source, "note": { "type": "string", "description": "One line saying what changed." } }, "required": ["source"], "additionalProperties": false }),
        },
        ToolSpec {
            name: "run_tests".into(),
            description: "Run test cases on the strategy. `tests` is the content of a .test.json file: {\"tests\":[{\"name\",\"prices\":[numbers],\"params\":{},\"expect\":{\"trades\":[{\"bar\",\"side\",\"price\"}],\"min_trades\",\"max_trades\",\"final_shares\",\"final_state\":{}}}]}. Uses the editor's content unless `source` is given.".into(),
            input_schema: json!({ "type": "object", "properties": { "tests": { "type": "object", "description": "The test file's content." }, "source": { "type": "string" } }, "required": ["tests"], "additionalProperties": false }),
        },
        ToolSpec {
            name: "backtest".into(),
            description: "Simulate the strategy on generated prices and return trades and statistics. `generator` is {\"kind\": \"random_walk\"|\"trend_up\"|\"trend_down\"|\"sine\"|\"crash\", \"bars\", \"start\", \"drift\", \"vol\", \"seed\", \"period\", \"amplitude\"}; or pass `csv` (date,close lines). Uses the editor's content unless `source` is given.".into(),
            input_schema: json!({ "type": "object", "properties": {
                "params": { "type": "object", "description": "Values for the strategy's params." },
                "generator": { "type": "object" },
                "csv": { "type": "string" },
                "symbol": { "type": "string" },
                "source": { "type": "string" }
            }, "additionalProperties": false }),
        },
    ]
}

fn clip(mut s: String) -> String {
    if s.len() > MAX_TOOL_TEXT {
        let mut end = MAX_TOOL_TEXT;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str("\n… (cut)");
    }
    s
}

fn first_line(s: &str) -> String {
    let l = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    l.chars().take(200).collect()
}

/// Runs one exchange: `messages` is the conversation so far and must end with the user's message;
/// `editor` is what the editor holds now. Text goes to `ctx.on_text` as it arrives; each tool the
/// model uses goes to `on_tool` (returning false from either stops the run).
pub fn chat(
    ctx: &Context,
    host: &dyn Host,
    mut messages: Vec<ChatMessage>,
    editor: &str,
    cfg: &Config,
    on_tool: &dyn Fn(&ToolEvent) -> bool,
) -> Result<ChatOutcome, String> {
    let Some(ChatMessage::User(last)) = messages.last_mut() else {
        return Err("the conversation must end with a message from the user".into());
    };
    *last = format!("<strategy_file>\n{editor}\n</strategy_file>\n\n<user_message>\n{last}\n</user_message>");

    let system = system_for(ctx.prompts, ctx.stdlib);
    let specs = tool_specs();
    let mut current = editor.to_owned();
    let mut out = ChatOutcome::default();
    let mut said: Vec<String> = vec![];

    for turn in 1..=cfg.max_turns {
        out.turns = turn;
        let request = ChatRequest { system: &system, messages: &messages, tools: &specs };
        let reply = match ctx.on_text {
            Some(send) => ctx.llm.chat_stream(&request, &mut |t| send(t)),
            None => ctx.llm.chat(&request),
        }
        .map_err(|e| e.to_string())?;
        out.input_tokens += reply.input_tokens;
        out.output_tokens += reply.output_tokens;
        match &reply.stop {
            Stop::Refusal => return Err("the model declined this request".into()),
            Stop::MaxTokens => return Err("the model's reply was cut off at its length limit; ask for a smaller step or raise the assistant's longest answer".into()),
            _ => {}
        }
        if !reply.text.trim().is_empty() {
            said.push(reply.text.trim().to_owned());
        }
        messages.push(reply.to_message());
        if reply.calls.is_empty() {
            out.reply = said.join("\n\n");
            return Ok(out);
        }
        if let (Some(send), false) = (ctx.on_text, reply.text.is_empty()) {
            if !send("\n\n") {
                return Err("the request was cancelled".into());
            }
        }

        let mut results = vec![];
        for call in &reply.calls {
            out.tool_calls += 1;
            let (text, is_error, new_source) = run_tool(ctx, host, cfg, &call.name, &call.input, &current);
            if let Some(s) = &new_source {
                current = s.clone();
                out.source = Some(s.clone());
            }
            let text = clip(text);
            let keep_going = on_tool(&ToolEvent {
                name: &call.name,
                ok: !is_error,
                summary: first_line(&text),
                detail: text.clone(),
                source: new_source.as_deref(),
            });
            if !keep_going {
                return Err("the request was cancelled".into());
            }
            results.push(ToolOutput { id: call.id.clone(), name: call.name.clone(), content: text, is_error });
        }
        messages.push(ChatMessage::ToolResults(results));
    }
    Err(format!("stopped after {} steps without finishing; ask again or raise the assistant's turn limit", cfg.max_turns))
}

/// (text for the model, was it an error, the new editor content)
fn run_tool(ctx: &Context, host: &dyn Host, cfg: &Config, name: &str, input: &Value, current: &str) -> (String, bool, Option<String>) {
    let source_arg = || input["source"].as_str().map(str::to_owned);
    match name {
        "check_strategy" | "update_editor" => {
            let Some(source) = source_arg() else { return ("missing required string field `source`".into(), true, None) };
            if let Some(problem) = policy(&source, cfg) {
                return (problem, true, None);
            }
            let report = ctx.validator.check(&source);
            if !report.ok {
                return (format!("Not accepted. {}", report.render()), true, None);
            }
            if name == "check_strategy" {
                return (format!("Compiles. {}", report.render()), false, None);
            }
            let note = input["note"].as_str().unwrap_or("").trim();
            let line = if note.is_empty() { "Updated the editor.".to_owned() } else { format!("Updated the editor: {note}") };
            (line, false, Some(source))
        }
        "run_tests" | "backtest" => {
            let source = source_arg().unwrap_or_else(|| current.to_owned());
            if let Some(problem) = policy(&source, cfg) {
                return (problem, true, None);
            }
            let r = if name == "run_tests" {
                match input.get("tests") {
                    Some(t) if !t.is_null() => host.run_tests(&source, t),
                    _ => Err("missing required field `tests`".into()),
                }
            } else {
                host.backtest(&source, input)
            };
            match r {
                Ok(t) => (t, false, None),
                Err(e) => (e, true, None),
            }
        }
        other => (format!("unknown tool `{other}`"), true, None),
    }
}

/// Prompts as the chat sees them (exposed for tests).
pub fn system_for(prompts: &Prompts, stdlib: &str) -> String {
    format!("{}\n\n{}", crate::agent::system_prompt(prompts, stdlib), prompts.chat.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::{Report, Validator};
    use ezt_inference::{AiError, ChatModel, ChatReply, ToolCall};
    use std::sync::Mutex;

    struct Script {
        replies: Mutex<Vec<ChatReply>>,
        seen: Mutex<Vec<Vec<ChatMessage>>>,
    }
    impl ChatModel for Script {
        fn chat(&self, req: &ChatRequest) -> Result<ChatReply, AiError> {
            self.seen.lock().unwrap().push(req.messages.to_vec());
            assert_eq!(req.tools.len(), 4);
            assert!(req.system.contains("Studio's chat panel"));
            self.replies.lock().unwrap().pop().ok_or_else(|| AiError::Provider("script exhausted".into()))
        }
    }
    fn script(mut r: Vec<ChatReply>) -> Script {
        r.reverse();
        Script { replies: Mutex::new(r), seen: Mutex::default() }
    }
    struct Fake;
    impl Validator for Fake {
        fn check(&self, source: &str) -> Report {
            if source.contains("OKAY") { Report::ok() } else { Report::failed("(1,1): syntax error") }
        }
    }
    struct FakeHost;
    impl Host for FakeHost {
        fn run_tests(&self, source: &str, tests: &Value) -> Result<String, String> {
            Ok(format!("2 passed, 0 failed\nsource={source} tests={}", tests["tests"].as_array().map_or(0, |t| t.len())))
        }
        fn backtest(&self, source: &str, _: &Value) -> Result<String, String> {
            if source == "boom" { Err("not simulated".into()) } else { Ok("3 trades, +4.0%".into()) }
        }
    }
    fn say(text: &str) -> ChatReply {
        ChatReply { text: text.into(), calls: vec![], stop: Stop::Done, input_tokens: 10, output_tokens: 5, raw: None }
    }
    fn call(id: &str, name: &str, input: Value) -> ChatReply {
        ChatReply { calls: vec![ToolCall { id: id.into(), name: name.into(), input }], stop: Stop::ToolUse, ..say("on it") }
    }

    #[test]
    fn the_model_edits_tests_and_answers_in_one_exchange() {
        let llm = script(vec![
            call("1", "update_editor", json!({"source": "bad", "note": "x"})),
            call("2", "update_editor", json!({"source": "OKAY v2", "note": "raised the ceiling"})),
            call("3", "run_tests", json!({"tests": {"tests": [{}, {}]}})),
            call("4", "backtest", json!({})),
            say("Done: I raised the ceiling and it holds up."),
        ]);
        let prompts = Prompts::builtin();
        let ctx = Context { llm: &llm, validator: &Fake, stdlib: "", prompts: &prompts, on_text: None };
        let events = Mutex::new(vec![]);
        let history = vec![ChatMessage::User("hi".into()), ChatMessage::Assistant { text: "hello".into(), calls: vec![], raw: None }, ChatMessage::User("raise the ceiling".into())];
        let out = chat(&ctx, &FakeHost, history, "OKAY v1", &Config { max_turns: 8, ..Config::default() }, &|e| {
            events.lock().unwrap().push((e.name.to_owned(), e.ok, e.summary.clone(), e.source.map(str::to_owned)));
            true
        })
        .unwrap();
        assert_eq!(out.source.as_deref(), Some("OKAY v2"));
        assert_eq!((out.turns, out.tool_calls), (5, 4));
        assert!(out.reply.ends_with("it holds up."), "{}", out.reply);
        let ev = events.lock().unwrap();
        assert_eq!(ev[0].1, false, "a draft that does not compile is refused");
        assert_eq!((ev[1].0.as_str(), ev[1].1, ev[1].3.as_deref()), ("update_editor", true, Some("OKAY v2")));
        assert_eq!(ev[1].2, "Updated the editor: raised the ceiling");
        // The tests ran against the editor as it was after the edit.
        assert!(ev[2].2.starts_with("2 passed"));
        assert_eq!(ev[3].2, "3 trades, +4.0%");
        // The editor's content went to the model with the user's message.
        let seen = llm.seen.lock().unwrap();
        let ChatMessage::User(m) = seen[0].last().unwrap() else { panic!() };
        assert!(m.contains("<strategy_file>\nOKAY v1\n</strategy_file>") && m.contains("raise the ceiling"), "{m}");
    }

    #[test]
    fn tests_use_the_latest_editor_content_and_host_errors_reach_the_model() {
        let llm = script(vec![
            call("1", "update_editor", json!({"source": "OKAY new"})),
            call("2", "run_tests", json!({"tests": {"tests": [{}]}})),
            call("3", "backtest", json!({"source": "boom"})),
            say("ok"),
        ]);
        let prompts = Prompts::builtin();
        let ctx = Context { llm: &llm, validator: &Fake, stdlib: "", prompts: &prompts, on_text: None };
        chat(&ctx, &FakeHost, vec![ChatMessage::User("go".into())], "OKAY old", &Config::default(), &|_| true).unwrap();
        let seen = llm.seen.lock().unwrap();
        let ChatMessage::ToolResults(r) = seen[2].last().unwrap() else { panic!() };
        assert!(r[0].content.contains("source=OKAY new"), "{}", r[0].content);
        let ChatMessage::ToolResults(r) = seen[3].last().unwrap() else { panic!() };
        assert_eq!((r[0].is_error, r[0].content.as_str()), (true, "not simulated"));
    }

    #[test]
    fn a_conversation_must_end_with_the_user_and_cancelling_stops_it() {
        let llm = script(vec![call("1", "check_strategy", json!({"source": "OKAY"})), say("x")]);
        let prompts = Prompts::builtin();
        let ctx = Context { llm: &llm, validator: &Fake, stdlib: "", prompts: &prompts, on_text: None };
        assert!(chat(&ctx, &FakeHost, vec![], "", &Config::default(), &|_| true).is_err());
        let err = chat(&ctx, &FakeHost, vec![ChatMessage::User("go".into())], "", &Config::default(), &|_| false).unwrap_err();
        assert!(err.contains("cancelled"), "{err}");
    }
}
