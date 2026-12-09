//! The agent loop: the model proposes SML, the real compiler judges it, and the
//! model repairs its own mistakes until the strategy is accepted or the turn
//! budget runs out.

use crate::compiler::Validator;
use crate::prompts::Prompts;
use ezt_inference::{ChatMessage, ChatModel, ChatRequest, Stop, ToolOutput, ToolSpec};
use serde_json::Value;

/// The largest strategy the agent accepts unless configured otherwise.
pub const DEFAULT_MAX_SOURCE_BYTES: usize = 64 * 1024;

pub struct Config {
    pub max_turns: usize,
    /// Allow `{% ... %}` inline C++ blocks. Off by default: they run with the
    /// privileges of the job server.
    pub allow_cpp: bool,
    pub verbose: bool,
    /// The largest strategy (in bytes) the agent may accept.
    pub max_source_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config { max_turns: 12, allow_cpp: false, verbose: false, max_source_bytes: DEFAULT_MAX_SOURCE_BYTES }
    }
}

pub enum Task<'a> {
    /// Write a new strategy from a plain-language description.
    Generate(&'a str),
    /// Repair a strategy that does not pass the checks.
    Fix { source: &'a str, diagnostics: &'a str },
    /// Describe what a strategy does and point out risks. Read-only.
    Explain(&'a str),
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// The accepted strategy, if the agent produced one.
    pub source: Option<String>,
    /// The model's own summary (for `Explain`: the explanation).
    pub summary: String,
    pub turns: usize,
    pub checks: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

fn tools<'p>(task: &Task, prompts: &'p Prompts) -> &'p [ToolSpec] {
    if matches!(task, Task::Explain(_)) {
        &[]
    } else {
        &prompts.tools
    }
}

pub(crate) fn system_prompt(prompts: &Prompts, stdlib: &str) -> String {
    Prompts::render(
        &prompts.system,
        &[("language_reference", &prompts.language_reference), ("stdlib", stdlib), ("example", &prompts.example)],
    )
}

fn first_message(prompts: &Prompts, task: &Task, allow_cpp: bool) -> String {
    let cpp = if allow_cpp { prompts.cpp_allowed.trim() } else { prompts.cpp_forbidden.trim() };
    match task {
        Task::Generate(request) => Prompts::render(&prompts.generate, &[("request", request), ("cpp_rule", cpp)]),
        Task::Fix { source, diagnostics } => {
            Prompts::render(&prompts.fix, &[("source", source), ("diagnostics", diagnostics), ("cpp_rule", cpp)])
        }
        Task::Explain(source) => Prompts::render(&prompts.explain, &[("source", source)]),
    }
}

pub struct Context<'a> {
    pub llm: &'a dyn ChatModel,
    pub validator: &'a dyn Validator,
    /// Contents of the standard library file the strategy will compile against.
    pub stdlib: &'a str,
    pub prompts: &'a Prompts,
    /// Receives the model's text as it arrives; returns false to stop the run (the reader went away).
    pub on_text: Option<&'a dyn Fn(&str) -> bool>,
}

pub fn run(ctx: &Context, task: Task, cfg: &Config) -> Result<Outcome, String> {
    let system = system_prompt(ctx.prompts, ctx.stdlib);
    let tool_defs = tools(&task, ctx.prompts);
    let mut messages = vec![ChatMessage::User(first_message(ctx.prompts, &task, cfg.allow_cpp))];
    let mut outcome = Outcome::default();

    for turn in 1..=cfg.max_turns {
        outcome.turns = turn;
        let request = ChatRequest { system: &system, messages: &messages, tools: tool_defs };
        let reply = match ctx.on_text {
            Some(send) => ctx.llm.chat_stream(&request, &mut |t| send(t)),
            None => ctx.llm.chat(&request),
        }
        .map_err(|e| e.to_string())?;
        outcome.input_tokens += reply.input_tokens;
        outcome.output_tokens += reply.output_tokens;

        match &reply.stop {
            Stop::Refusal => return Err("the model declined this request".into()),
            Stop::MaxTokens => {
                return Err("the model's reply was cut off at its length limit; try a simpler request or raise the assistant's longest answer".into())
            }
            _ => {}
        }

        // Keep the assistant turn as returned (some providers need it back unchanged).
        messages.push(reply.to_message());

        if reply.calls.is_empty() {
            outcome.summary = reply.text;
            return Ok(outcome);
        }

        // The text of a turn that went on to use tools is not the answer: set the next turn off from it.
        if let (Some(send), false) = (ctx.on_text, reply.text.is_empty()) {
            send("\n\n");
        }

        // All results of one turn go back together.
        let mut results = vec![];
        let mut accepted = false;
        for call in &reply.calls {
            let (text, is_error) = match run_tool(ctx, cfg, &call.name, &call.input, &mut outcome) {
                ToolResult::Text(t) => (t, false),
                ToolResult::Error(t) => (t, true),
                ToolResult::Accepted => {
                    accepted = true;
                    ("Accepted. The strategy passed all checks.".to_owned(), false)
                }
            };
            if cfg.verbose {
                eprintln!("[turn {turn}] {}: {}", call.name, text.lines().next().unwrap_or(""));
            }
            results.push(ToolOutput { id: call.id.clone(), name: call.name.clone(), content: text, is_error });
        }
        if accepted {
            return Ok(outcome);
        }
        messages.push(ChatMessage::ToolResults(results));
    }
    Err(format!(
        "gave up after {} turns without an accepted strategy (raise the turn limit or simplify the request)",
        cfg.max_turns
    ))
}

enum ToolResult {
    Text(String),
    Error(String),
    Accepted,
}

fn run_tool(ctx: &Context, cfg: &Config, name: &str, input: &Value, outcome: &mut Outcome) -> ToolResult {
    let source = match input["source"].as_str() {
        Some(s) => s,
        None => return ToolResult::Error("missing required string field `source`".into()),
    };
    if !matches!(name, "check_strategy" | "submit_strategy") {
        return ToolResult::Error(format!("unknown tool `{name}`"));
    }
    if let Some(problem) = policy(source, cfg) {
        return ToolResult::Error(problem);
    }
    outcome.checks += 1;
    let report = ctx.validator.check(source);
    if name == "check_strategy" {
        return if report.ok { ToolResult::Text(report.render()) } else { ToolResult::Error(report.render()) };
    }
    if !report.ok {
        return ToolResult::Error(format!("Not accepted. {}", report.render()));
    }
    outcome.source = Some(source.to_owned());
    outcome.summary = input["summary"].as_str().unwrap_or("").to_owned();
    ToolResult::Accepted
}

/// Rules enforced by the harness regardless of what the model decides.
pub(crate) fn policy(source: &str, cfg: &Config) -> Option<String> {
    if source.len() > cfg.max_source_bytes {
        return Some(format!("the strategy is larger than {} bytes", cfg.max_source_bytes));
    }
    if !cfg.allow_cpp && source.contains("{%") {
        return Some(
            "inline C++ blocks (`{% ... %}`) are not allowed for this task; express the logic in SML instead".into(),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::Report;
    use ezt_inference::{AiError, ChatReply, ToolCall};
    use serde_json::json;
    use std::sync::Mutex;

    /// Replays canned model replies and records the conversation it was sent.
    struct Script {
        replies: Mutex<Vec<ChatReply>>,
        seen: Mutex<Vec<Vec<ChatMessage>>>,
        tools_seen: Mutex<Vec<usize>>,
    }
    impl Script {
        fn new(mut replies: Vec<ChatReply>) -> Self {
            replies.reverse();
            Self { replies: Mutex::new(replies), seen: Mutex::default(), tools_seen: Mutex::default() }
        }
    }
    impl ChatModel for Script {
        fn chat(&self, req: &ChatRequest) -> Result<ChatReply, AiError> {
            self.seen.lock().unwrap().push(req.messages.to_vec());
            self.tools_seen.lock().unwrap().push(req.tools.len());
            self.replies.lock().unwrap().pop().ok_or_else(|| AiError::Provider("script exhausted".to_owned()))
        }
    }

    /// Accepts anything containing `OKAY`, otherwise returns a fixed error.
    struct Fake;
    impl Validator for Fake {
        fn check(&self, source: &str) -> Report {
            if source.contains("OKAY") { Report::ok() } else { Report::failed("(1,1): syntax error") }
        }
    }

    fn reply(text: &str, stop: Stop) -> ChatReply {
        ChatReply { text: text.into(), calls: vec![], stop, input_tokens: 10, output_tokens: 5, raw: None }
    }

    fn tool_use(id: &str, name: &str, input: Value) -> ChatReply {
        ChatReply { calls: vec![ToolCall { id: id.into(), name: name.into(), input }], ..reply("working", Stop::ToolUse) }
    }

    fn cfg() -> Config {
        Config { max_turns: 5, ..Config::default() }
    }

    fn prompts() -> &'static Prompts {
        static P: std::sync::OnceLock<Prompts> = std::sync::OnceLock::new();
        P.get_or_init(Prompts::builtin)
    }

    fn ctx<'a>(llm: &'a Script) -> Context<'a> {
        Context { llm, validator: &Fake, stdlib: "", prompts: prompts(), on_text: None }
    }

    fn last_results(seen: &[ChatMessage]) -> Vec<ToolOutput> {
        match seen.last() {
            Some(ChatMessage::ToolResults(r)) => r.clone(),
            other => panic!("expected tool results, got {other:?}"),
        }
    }

    #[test]
    fn repairs_after_compiler_feedback_then_submits() {
        let llm = Script::new(vec![
            tool_use("1", "check_strategy", json!({"source": "broken"})),
            tool_use("2", "check_strategy", json!({"source": "OKAY v2"})),
            tool_use("3", "submit_strategy", json!({"source": "OKAY v2", "summary": "buys low"})),
        ]);
        let out = run(&ctx(&llm), Task::Generate("buy low"), &cfg()).unwrap();
        assert_eq!(out.source.as_deref(), Some("OKAY v2"));
        assert_eq!(out.summary, "buys low");
        assert_eq!((out.turns, out.checks), (3, 3));
        assert_eq!((out.input_tokens, out.output_tokens), (30, 15));

        // The second request must carry the compiler's error back as an error result.
        let seen = llm.seen.lock().unwrap();
        let fed_back = &last_results(&seen[1])[0];
        assert_eq!((fed_back.id.as_str(), fed_back.name.as_str(), fed_back.is_error), ("1", "check_strategy", true));
        assert!(fed_back.content.contains("syntax error"));
        // The model's own turn is kept in the conversation.
        assert!(matches!(&seen[1][1], ChatMessage::Assistant { calls, .. } if calls[0].id == "1"));
    }

    #[test]
    fn rejects_submission_that_fails_the_check() {
        let llm = Script::new(vec![
            tool_use("1", "submit_strategy", json!({"source": "nope", "summary": "s"})),
            tool_use("2", "submit_strategy", json!({"source": "OKAY", "summary": "s"})),
        ]);
        let out = run(&ctx(&llm), Task::Generate("x"), &cfg()).unwrap();
        assert_eq!(out.source.as_deref(), Some("OKAY"));
        assert!(last_results(&llm.seen.lock().unwrap()[1])[0].content.starts_with("Not accepted"));
    }

    #[test]
    fn inline_cpp_is_blocked_by_policy_even_if_the_compiler_accepts_it() {
        let llm = Script::new(vec![tool_use("1", "submit_strategy", json!({"source": "OKAY {% evil(); %}", "summary": "s"}))]);
        let err = run(&ctx(&llm), Task::Generate("x"), &Config { max_turns: 1, ..cfg() }).unwrap_err();
        assert!(err.contains("gave up"), "{err}");
        assert_eq!(llm.seen.lock().unwrap().len(), 1);

        let llm = Script::new(vec![tool_use("1", "submit_strategy", json!({"source": "OKAY {% ok(); %}", "summary": "s"}))]);
        let out = run(&ctx(&llm), Task::Generate("x"), &Config { allow_cpp: true, ..cfg() }).unwrap();
        assert!(out.source.is_some());
    }

    #[test]
    fn source_size_limit_is_configurable() {
        let big = format!("OKAY {}", "x".repeat(2000));
        let llm = Script::new(vec![tool_use("1", "check_strategy", json!({"source": big})), tool_use("2", "submit_strategy", json!({"source": "OKAY", "summary": "s"}))]);
        run(&ctx(&llm), Task::Generate("x"), &Config { max_source_bytes: 1024, ..cfg() }).unwrap();
        assert!(last_results(&llm.seen.lock().unwrap()[1])[0].content.contains("larger than 1024 bytes"));
    }

    #[test]
    fn gives_up_after_max_turns() {
        let replies = (0..3).map(|i| tool_use(&i.to_string(), "check_strategy", json!({"source": "bad"}))).collect();
        let llm = Script::new(replies);
        let err = run(&ctx(&llm), Task::Generate("x"), &Config { max_turns: 3, ..cfg() }).unwrap_err();
        assert!(err.contains("3 turns"));
    }

    #[test]
    fn text_only_reply_returns_without_a_strategy() {
        let llm = Script::new(vec![reply("SML cannot short shares.", Stop::Done)]);
        let out = run(&ctx(&llm), Task::Generate("short a stock"), &cfg()).unwrap();
        assert!(out.source.is_none());
        assert_eq!(out.summary, "SML cannot short shares.");
    }

    #[test]
    fn refusal_and_truncation_are_errors() {
        for stop in [Stop::Refusal, Stop::MaxTokens] {
            let llm = Script::new(vec![reply("", stop)]);
            assert!(run(&ctx(&llm), Task::Generate("x"), &cfg()).is_err());
        }
    }

    #[test]
    fn provider_errors_end_the_task_with_their_message() {
        let llm = Script::new(vec![]);
        assert!(run(&ctx(&llm), Task::Generate("x"), &cfg()).unwrap_err().contains("script exhausted"));
    }

    #[test]
    fn malformed_tool_input_is_reported_to_the_model_not_a_panic() {
        let llm = Script::new(vec![
            tool_use("1", "check_strategy", json!({"src": 1})),
            tool_use("2", "submit_strategy", json!({"source": "OKAY", "summary": "s"})),
        ]);
        run(&ctx(&llm), Task::Generate("x"), &cfg()).unwrap();
        assert!(last_results(&llm.seen.lock().unwrap()[1])[0].is_error);
    }

    #[test]
    fn explain_sends_no_tools_and_returns_text() {
        let llm = Script::new(vec![reply("It buys.", Stop::Done)]);
        let out = run(&ctx(&llm), Task::Explain("machine M {}"), &cfg()).unwrap();
        assert_eq!(out.summary, "It buys.");
        assert_eq!(*llm.tools_seen.lock().unwrap(), vec![0]);
    }

    #[test]
    fn system_prompt_embeds_reference_and_library() {
        let p = system_prompt(prompts(), "builtin class Ticker {}");
        assert!(p.contains("SML — the State Machine Language"));
        assert!(p.contains("builtin class Ticker"));
        assert!(p.contains("machine Threshold"));
        assert!(p.contains("inline C++ (`{% ... %}`)"));
        assert!(!p.contains("{{"), "every placeholder is filled");
    }

    #[test]
    fn task_messages_come_from_the_templates_and_keep_user_text_as_is() {
        let m = first_message(prompts(), &Task::Generate("buy {{cpp_rule}} low"), false);
        assert!(m.contains("<user_request>\nbuy {{cpp_rule}} low\n</user_request>"), "{m}");
        assert!(m.contains("NOT allowed"));
        let m = first_message(prompts(), &Task::Fix { source: "src", diagnostics: "diag" }, true);
        assert!(m.contains("src") && m.contains("diag") && m.contains("are allowed"));
    }
}
