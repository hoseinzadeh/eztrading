//! Studio as an MCP server (`POST /mcp`): an AI app such as Claude or ChatGPT reads the language
//! guide, writes strategies into the workspace, checks, tests and backtests them, and runs them
//! as practice bots.
//!
//! The tools call the same handlers as the web page. What they leave out is on purpose:
//! settings and keys, anything at a brokerage, and strategies whose AI calls would be charged to
//! the person's own AI connection. A bot started here always trades simulated money, and only
//! such bots can be paused, resumed or stopped.
//!
//! Every message is answered by itself (the "Streamable HTTP" transport without sessions or
//! streams). Who may call is decided in front of this, in `auth/connect.rs`.

use super::*;
use crate::accounts::apps::AppAccess;
use crate::auth::{address_of, Auth};
use actix_web::http::StatusCode;
use serde::de::DeserializeOwned;

const GUIDE: &str = include_str!("../../../../docs/sml-guide.md");
const REFERENCE: &str = include_str!("../../../../docs/sml-language.md");
/// Protocol versions this server speaks, the newest first.
const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Trades, log lines and the like shown from each end of a long list.
const SHOWN: usize = 15;

/// The lists of a kept run that can be read whole.
const RUN_PARTS: &[&str] = &["trades", "log", "equity", "days", "warnings", "combinations"];

const INVALID_REQUEST: i64 = -32600;
const NO_SUCH_METHOD: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const PARSE_ERROR: i64 = -32700;

#[derive(Clone, Copy, PartialEq)]
enum Effect {
    /// Only reads.
    Reads,
    /// Adds something new.
    Adds,
    /// Replaces or stops something.
    Changes,
}

struct Tool {
    name: &'static str,
    title: &'static str,
    about: &'static str,
    effect: Effect,
    /// Needs the permission for practice bots.
    bots: bool,
    /// JSON Schema of the arguments' properties, and the names of the required ones.
    input: fn() -> Value,
    required: &'static [&'static str],
}

fn nothing() -> Value {
    json!({})
}

/// The arguments that say which strategy: a saved one or a text.
fn strategy_input() -> Value {
    json!({
        "strategy": { "type": "string", "description": "Name of a strategy saved in Studio, such as my_strategy.sm. Give this or `source`." },
        "source": { "type": "string", "description": "The text of a strategy that is not saved. Give this or `strategy`." },
        "machine": { "type": "string", "description": "Which `machine` of the file, if it has several (default: the first)." },
    })
}

fn with(mut base: Value, more: Value) -> Value {
    if let (Some(b), Value::Object(m)) = (base.as_object_mut(), more) {
        b.extend(m);
    }
    base
}

/// The arguments that say how a strategy runs, for backtests and bots alike.
fn run_input() -> Value {
    with(
        strategy_input(),
        json!({
            "params": { "type": "object", "description": "Values for the strategy's parameters, by name. Those left out keep their defaults." },
            "symbols": { "type": "array", "items": { "type": "string" }, "description": "Ticker symbols, such as [\"AAPL\"] (default: one made-up symbol, TEST)." },
            "provider": { "type": "string", "description": "A market-data provider from list_data_providers, for real prices. Without it the prices are generated." },
            "bar_size": { "type": "string", "description": "Size of a price bar from the provider: 1min, 5min, 15min, 1h, 4h, 1day, 1week (default 1day)." },
            "generated_prices": {
                "type": "object",
                "description": "How to make up prices when no provider is given.",
                "properties": {
                    "kind": { "type": "string", "enum": ["random_walk", "trend_up", "trend_down", "sine", "crash"] },
                    "seed": { "type": "integer", "minimum": 0 },
                    "bars": { "type": "integer", "minimum": 1 },
                },
            },
            "initial_cash": { "type": "number", "description": "Simulated money to start with (default 100000)." },
            "fee_bps": { "type": "number", "minimum": 0, "description": "Fee per trade in hundredths of a percent (default: the person's own setting, which starts at 0)." },
            "slippage_bps": { "type": "number", "minimum": 0, "description": "How much worse than the price market and stop orders fill, in hundredths of a percent (default: the person's own setting, which starts at 0). Real trading always has some, so try a result with 1 to 10 before believing it." },
            "fill": { "type": "string", "enum": ezt_broker::FillRule::NAMES, "description": "backtest only: when market orders fill. `same_close`: at the close the strategy just read. `next_open`: at the open of the next bar, which is closer to real trading (default: the person's own setting, which starts at same_close). The results say which was used." },
            "calendar": { "type": "string", "description": "Name of the trading calendar behind `session`, from Studio's Settings (default: the one set up for the symbol)." },
        }),
    )
}

/// The same for a run over past prices.
fn past_input() -> Value {
    with(
        run_input(),
        json!({
            "bars": { "type": "integer", "minimum": 1, "description": "How many of the most recent bars to load from the provider (default 500). Leave it out when `start` is given." },
            "start": { "type": "string", "description": "First day to load from the provider, such as 2024-01-01." },
            "end": { "type": "string", "description": "Last day to load from the provider." },
        }),
    )
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "read_guide",
        title: "Read the strategy language guide",
        about: "How to write a strategy in SML, EZTrading's language for trading state machines. Read it before writing or changing one.",
        effect: Effect::Reads,
        bots: false,
        input: || json!({ "part": { "type": "string", "enum": ["guide", "reference", "examples"], "description": "`guide` (default) is short and enough to start; `reference` is the whole language; `examples` are strategies that come with Studio." } }),
        required: &[],
    },
    Tool { name: "list_strategies", title: "List saved strategies", about: "The strategies (.sm) and strategy tests (.test.json) saved in this person's Studio.", effect: Effect::Reads, bots: false, input: nothing, required: &[] },
    Tool {
        name: "read_strategy",
        title: "Read a strategy",
        about: "The text of a saved strategy or of its tests.",
        effect: Effect::Reads,
        bots: false,
        input: || json!({ "name": { "type": "string", "description": "File name from list_strategies." } }),
        required: &["name"],
    },
    Tool {
        name: "write_strategy",
        title: "Save a strategy",
        about: "Saves a strategy, or tests for one, in Studio and says whether it has mistakes. It is saved either way. Bots that already run keep the version they started with.",
        effect: Effect::Changes,
        bots: false,
        input: || {
            json!({
                "name": { "type": "string", "description": "File name: lowercase words with _ ending in .sm for a strategy, or the same name ending in .test.json for its tests." },
                "content": { "type": "string", "description": "The whole text of the file." },
                "replace": { "type": "boolean", "description": "Must be true to write over a file that exists. Read it first, and ask the person if they did not ask for the change." },
            })
        },
        required: &["name", "content"],
    },
    Tool { name: "check_strategy", title: "Check a strategy", about: "Looks for mistakes with the real compiler and lists the strategy's parameters. Nothing is saved or run.", effect: Effect::Reads, bots: false, input: strategy_input, required: &[] },
    Tool {
        name: "run_tests",
        title: "Run a strategy's tests",
        about: "Runs the tests of a strategy. The guide says how to write them.",
        effect: Effect::Reads,
        bots: false,
        input: || with(strategy_input(), json!({ "tests": { "type": "string", "description": "The text of a .test.json file. A test has `prices` (closes) or `bars` (time, open, high, low, close), and can set `fee_bps`, `slippage_bps`, `fill` (`same_close` or `next_open`) and, for `session`, a `calendar`. Leave it out to use the tests saved beside `strategy`." } })),
        required: &[],
    },
    Tool {
        name: "backtest",
        title: "Backtest a strategy",
        about: "Runs a strategy over past or generated prices with simulated money and gives its results, beside simply buying and holding, with a `run` to read all its trades and log lines with read_backtest. A good result on generated prices says nothing about real markets, and past results do not promise future ones: say so when you report them. A strategy's own AI calls use their fallback answers.",
        effect: Effect::Reads,
        bots: false,
        input: || {
            past_input()
        },
        required: &[],
    },
    Tool {
        name: "sweep",
        title: "Try many parameter values",
        about: "Backtests every combination of lists of parameter values on a training period, ranks them by that alone, and shows beside each how it did in the later test period, which the ranking never saw. It can roll both periods forward through time (walk-forward). The best of many tries is partly luck: report how many combinations were tried, the test result and the warnings, not the training result alone, and do not sweep again until the test period looks good.",
        effect: Effect::Reads,
        bots: false,
        input: || {
            with(
                past_input(),
                json!({
                    "values": { "type": "object", "additionalProperties": { "type": "array", "minItems": 1 }, "description": "The values to try for each parameter, by name, such as {\"fast\": [5, 10, 20], \"slow\": [50, 100]}, which makes 6 combinations. `params` holds the ones that stay the same." },
                    "train_bars": { "type": "integer", "minimum": 2, "description": "Bars of the training period (default: all before the test period)." },
                    "test_bars": { "type": "integer", "minimum": 2, "description": "Bars of the test period (default: a share of the most recent ones, set in Studio's Settings)." },
                    "test_start": { "type": "string", "description": "First day of the test period, such as 2025-01-01, instead of `test_bars`." },
                    "roll_forward": { "type": "boolean", "description": "Train on `train_bars`, test on the `test_bars` after them, move on by `test_bars` and repeat up to the last bar (default false). Needs both lengths." },
                    "rank_by": { "type": "string", "enum": sweep::RankBy::NAMES, "description": "What makes a combination better in training: its `return` (default), or `return_per_drawdown`, the return divided by the largest fall on the way." },
                }),
            )
        },
        required: &["values"],
    },
    Tool {
        name: "read_backtest",
        title: "Read all of a backtest",
        about: "Every trade, log line, day or bar of a run that `backtest` made, or every combination that `sweep` tried, page by page. Those tools show only the ends of long lists. Runs are kept for a limited time.",
        effect: Effect::Reads,
        bots: false,
        input: || {
            json!({
                "run": { "type": "string", "description": "The `run` that backtest or sweep gave." },
                "part": { "type": "string", "enum": RUN_PARTS, "description": "`trades`; `log`, the lines printed with printf; `equity`, the account's value after each bar; `days`, the profit and loss of each day and what was held at its end; `warnings`; of a sweep, `combinations`, the best in training first." },
                "from": { "type": "integer", "minimum": 0, "description": "Number of the first item (default 0). Go on with the `next` of the page before, until it is null." },
                "count": { "type": "integer", "minimum": 1, "maximum": crate::runs::MAX_ITEMS, "description": "Items per page (default 100). A page of long lines may hold fewer." },
            })
        },
        required: &["run", "part"],
    },
    Tool { name: "list_data_providers", title: "List market-data providers", about: "The market-data providers this person set up, for real prices in backtests and practice bots. New ones are added in Studio's Settings, not here.", effect: Effect::Reads, bots: false, input: nothing, required: &[] },
    Tool { name: "list_bots", title: "List bots", about: "The bots in this person's Studio, how each one is doing, and whether it trades simulated money.", effect: Effect::Reads, bots: false, input: nothing, required: &[] },
    Tool {
        name: "get_bot",
        title: "Look at a bot",
        about: "One bot in detail: results, positions, its latest trades and what happened lately.",
        effect: Effect::Reads,
        bots: false,
        input: || json!({ "id": { "type": "string", "description": "The bot's id from list_bots." } }),
        required: &["id"],
    },
    Tool {
        name: "start_bot",
        title: "Start a practice bot",
        about: "Runs a strategy as a bot with simulated money, on live prices from a provider or on generated ones. It keeps running in Studio until it is stopped. It never trades at a brokerage: a person starts such a bot in Studio.",
        effect: Effect::Adds,
        bots: true,
        input: || {
            with(
                run_input(),
                json!({
                    "name": { "type": "string", "description": "What to call the bot." },
                    "warmup_bars": { "type": "integer", "minimum": 0, "description": "Past bars to give the strategy first, so that long averages work from the start (needs `provider`)." },
                    "max_drawdown_pct": { "type": "number", "description": "Sell everything and pause when the bot is down this many percent from its best." },
                    "max_position_value": { "type": "number", "description": "The most money in one position." },
                }),
            )
        },
        required: &["name"],
    },
    Tool {
        name: "control_bot",
        title: "Pause, resume or stop a practice bot",
        about: "Pauses, resumes or stops a bot that trades simulated money. A stopped bot cannot be started again. Bots at a brokerage can only be changed in Studio.",
        effect: Effect::Changes,
        bots: true,
        input: || {
            json!({
                "id": { "type": "string", "description": "The bot's id from list_bots." },
                "action": { "type": "string", "enum": ["pause", "resume", "stop"] },
                "sell_first": { "type": "boolean", "description": "For stop: sell what the bot holds first (default false)." },
            })
        },
        required: &["id", "action"],
    },
];

/// What a caller may do. Without sign-in (`--no-login`) that is everything here.
struct Caller {
    bots: bool,
    signed_in: bool,
}

fn describe(t: &Tool, caller: &Caller) -> Value {
    let mut v = json!({
        "name": t.name,
        "title": t.title,
        "description": t.about,
        "inputSchema": { "type": "object", "properties": (t.input)(), "required": t.required, "additionalProperties": false },
        "annotations": {
            "title": t.title,
            "readOnlyHint": t.effect == Effect::Reads,
            "destructiveHint": t.effect == Effect::Changes,
            "idempotentHint": t.effect == Effect::Reads,
            // The only thing outside Studio these reach is the person's market-data provider.
            "openWorldHint": false,
        },
    });
    if caller.signed_in {
        let need = json!([{ "type": "oauth2", "scopes": [if t.bots { "practice-bots" } else { "strategies" }] }]);
        v["securitySchemes"] = need.clone();
        v["_meta"] = json!({ "securitySchemes": need });
    }
    v
}

fn instructions(caller: &Caller) -> String {
    let bots = if caller.bots {
        "Then offer to run it with start_bot, which always uses simulated money."
    } else {
        "The person did not allow this app to start or stop bots; they can start one in Studio."
    };
    format!(
        "EZTrading runs trading strategies written in SML, a small language for state machines. To make one: call read_guide, write the strategy, fix what check_strategy finds, save it with write_strategy, add tests and run them with run_tests, and try it with backtest. To choose parameter values, use sweep rather than many backtests, and judge by its test period. {bots} Trading with real money, brokerage accounts, keys and settings are only in Studio itself. Report results as they are, losses included; they are not investment advice."
    )
}

fn error(status: StatusCode, id: Value, code: i64, message: impl Into<String>) -> HttpResponse {
    HttpResponse::build(status).json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } }))
}

/// `POST /mcp`: one JSON-RPC message.
pub(super) async fn serve(state: web::Data<AppState>, req: HttpRequest, body: web::Bytes) -> HttpResponse {
    let caller = match req.extensions().get::<AppAccess>() {
        Some(a) => Caller { bots: a.bots, signed_in: true },
        // Without the sign-in gate there are no apps to tell apart.
        None if req.app_data::<web::Data<Arc<Auth>>>().is_none() => Caller { bots: true, signed_in: false },
        None => return error(StatusCode::UNAUTHORIZED, Value::Null, INVALID_REQUEST, "connect this app to your eztrading account first"),
    };
    // Like everywhere in Studio: a form on another web page cannot send this type.
    if !req.content_type().eq_ignore_ascii_case("application/json") {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, Value::Null, INVALID_REQUEST, "send application/json");
    }
    let version = req.headers().get("MCP-Protocol-Version").map(|v| v.to_str().unwrap_or("?"));
    if version.is_some_and(|v| !VERSIONS.contains(&v)) {
        return error(StatusCode::BAD_REQUEST, Value::Null, INVALID_REQUEST, format!("this server speaks MCP {}", VERSIONS.join(", ")));
    }
    let message: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return error(StatusCode::BAD_REQUEST, Value::Null, PARSE_ERROR, format!("not JSON: {e}")),
    };
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // An answer to a question this server never asks needs no reply.
        let answer = message.get("result").is_some() || message.get("error").is_some();
        return if answer { HttpResponse::Accepted().finish() } else { error(StatusCode::BAD_REQUEST, id, INVALID_REQUEST, "send one JSON-RPC message with a method") };
    };
    if message.get("jsonrpc") != Some(&json!("2.0")) {
        return error(StatusCode::BAD_REQUEST, id, INVALID_REQUEST, "`jsonrpc` must be \"2.0\"");
    }
    if id.is_null() {
        return HttpResponse::Accepted().finish();
    }
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let version = VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "eztrading", "title": "EZTrading", "version": env!("CARGO_PKG_VERSION") },
                "instructions": instructions(&caller),
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": TOOLS.iter().filter(|t| caller.bots || !t.bots).map(|t| describe(t, &caller)).collect::<Vec<_>>() }),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let Some(tool) = TOOLS.iter().find(|t| t.name == name) else { return error(StatusCode::OK, id, INVALID_PARAMS, format!("there is no tool called `{name}`")) };
            let args = params.get("arguments").filter(|a| !a.is_null()).cloned().unwrap_or_else(|| json!({}));
            let done = if tool.bots && !caller.bots {
                Err("this app was not allowed to start or stop bots; the person can disconnect it in Studio's Settings and connect it again with that allowed".into())
            } else {
                call(&state, tool.name, args).await
            };
            let (text, failed) = match done {
                Ok(t) => (t, false),
                Err(t) => (t, true),
            };
            json!({ "content": [{ "type": "text", "text": text }], "isError": failed })
        }
        other => return error(StatusCode::OK, id, NO_SUCH_METHOD, format!("no method `{other}`")),
    };
    HttpResponse::Ok().json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// The address to give an app when Studio runs without sign-in.
pub(super) async fn address(req: HttpRequest) -> HttpResponse {
    HttpResponse::Ok().json(json!({ "address": format!("{}/mcp", address_of(&req)), "sign_in": false, "apps": [] }))
}

type Answer = Result<String, String>;

fn args<T: DeserializeOwned>(v: Value) -> Result<T, String> {
    serde_json::from_value(v).map_err(|e| format!("the arguments are not right: {e}"))
}

fn text(v: &Value) -> Answer {
    serde_json::to_string_pretty(v).map_err(|e| e.to_string())
}

/// The JSON a handler of the web page answers with.
async fn json_of(r: ApiResult) -> Result<Value, String> {
    let body = actix_web::body::to_bytes(r.map_err(|e| e.message)?.into_body()).await.map_err(|e| e.to_string())?;
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct None_ {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Guide {
    part: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Name {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Id {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    name: String,
    content: String,
    #[serde(default)]
    replace: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Which {
    strategy: Option<String>,
    source: Option<String>,
    machine: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tests {
    strategy: Option<String>,
    source: Option<String>,
    #[allow(dead_code)] // a test names its own machine
    machine: Option<String>,
    tests: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    strategy: Option<String>,
    source: Option<String>,
    machine: Option<String>,
    params: Option<Value>,
    #[serde(default)]
    symbols: Vec<String>,
    provider: Option<String>,
    bar_size: Option<String>,
    generated_prices: Option<Value>,
    initial_cash: Option<f64>,
    fee_bps: Option<f64>,
    slippage_bps: Option<f64>,
    fill: Option<String>,
    calendar: Option<String>,
    // backtest
    bars: Option<usize>,
    start: Option<String>,
    end: Option<String>,
    // start_bot
    name: Option<String>,
    warmup_bars: Option<usize>,
    max_drawdown_pct: Option<f64>,
    max_position_value: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    id: String,
    action: String,
    #[serde(default)]
    sell_first: bool,
}

/// What a sweep takes beside the arguments of a backtest.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sweep {
    values: BTreeMap<String, Vec<Value>>,
    train_bars: Option<usize>,
    test_bars: Option<usize>,
    test_start: Option<String>,
    #[serde(default)]
    roll_forward: bool,
    #[serde(default)]
    rank_by: sweep::RankBy,
}

const SWEEP_ONLY: &[&str] = &["values", "train_bars", "test_bars", "test_start", "roll_forward", "rank_by"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    run: String,
    part: String,
    #[serde(default)]
    from: usize,
    count: Option<usize>,
}

async fn call(state: &web::Data<AppState>, tool: &str, a: Value) -> Answer {
    match tool {
        "read_guide" => read_guide(args(a)?),
        "list_strategies" => {
            let None_ {} = args(a)?;
            text(&json_of(list_files(state.clone()).await).await?["files"])
        }
        "read_strategy" => file_text(state, args::<Name>(a)?.name).await,
        "write_strategy" => write(state, args(a)?).await,
        "check_strategy" => {
            let w: Which = args(a)?;
            let (source, _) = source_of(state, w.strategy, w.source).await?;
            text(&check(state, source, w.machine).await?)
        }
        "run_tests" => tests(state, args(a)?).await,
        "backtest" => backtest(state, args(a)?).await,
        "sweep" => {
            let mut run = a;
            let own = run.as_object_mut().map(|m| SWEEP_ONLY.iter().filter_map(|k| m.remove_entry(*k)).collect()).unwrap_or_default();
            sweep(state, args(run)?, args(Value::Object(own))?).await
        }
        "read_backtest" => read_backtest(state, args(a)?).await,
        "list_data_providers" => {
            let None_ {} = args(a)?;
            // Names and abilities only: no addresses, key names or error texts.
            let list: Vec<Value> = state.live.data().list().into_iter().map(|p| json!({ "name": p.name, "description": p.description, "bar_sizes": p.bar_sizes, "history": p.history, "live_quotes": p.quotes, "ready": p.ready })).collect();
            text(&json!({ "providers": list, "note": if list.is_empty() { "None yet. The person can add one in Studio under Settings, Market data. Generated prices work without one." } else { "" } }))
        }
        "list_bots" => {
            let None_ {} = args(a)?;
            text(&json!({ "bots": state.live.list().iter().map(brief).collect::<Vec<_>>() }))
        }
        "get_bot" => bot(state, &args::<Id>(a)?.id),
        "start_bot" => start(state, args(a)?).await,
        "control_bot" => control(state, args(a)?).await,
        other => Err(format!("there is no tool called `{other}`")),
    }
}

fn read_guide(g: Guide) -> Answer {
    match g.part.as_deref().unwrap_or("guide") {
        "guide" => Ok(GUIDE.to_owned()),
        "reference" => Ok(REFERENCE.to_owned()),
        "examples" => Ok(crate::builtins::BUILTINS.iter().map(|b| format!("## {}\n{}\n\n```sml\n{}\n```\n", b.name, b.description, b.source.trim())).collect::<Vec<_>>().join("\n")),
        other => Err(format!("there is no part called `{other}`: use guide, reference or examples")),
    }
}

async fn file_text(state: &web::Data<AppState>, name: String) -> Answer {
    let v = json_of(read_file(state.clone(), web::Path::from(name)).await).await?;
    Ok(v["content"].as_str().unwrap_or("").to_owned())
}

/// The text of the strategy a call names, and its file name if it is a saved one.
async fn source_of(state: &web::Data<AppState>, strategy: Option<String>, source: Option<String>) -> Result<(String, Option<String>), String> {
    match (strategy, source) {
        (None, Some(s)) => Ok((s, None)),
        (Some(name), None) if name.ends_with(".sm") => Ok((file_text(state, name.clone()).await.map_err(|e| format!("{name}: {e}"))?, Some(name))),
        (Some(name), None) => Err(format!("`{name}` is not a strategy: its name ends in .sm")),
        _ => Err("give either `strategy` (a saved one) or `source` (its text)".into()),
    }
}

async fn check(state: &web::Data<AppState>, source: String, machine: Option<String>) -> Result<Value, String> {
    let analysis = json_of(analyze_source(state.clone(), web::Json(SourceReq { source: source.clone(), machine: machine.clone() })).await).await?;
    let mut problems: Vec<Value> = analysis["diagnostics"].as_array().cloned().unwrap_or_default();
    let mut ok = analysis["ok"] == json!(true) && !problems.iter().any(|d| d["severity"] == "error");
    // The compiler repeats a syntax error, so it is asked only about what can be read.
    if analysis["ok"] == json!(true) {
        let compiled = json_of(compile_source(state.clone(), web::Json(SourceReq { source, machine })).await).await?;
        ok &= compiled["ok"] == json!(true);
        for d in compiled["diagnostics"].as_array().into_iter().flatten() {
            if !problems.contains(d) {
                problems.push(d.clone());
            }
        }
    }
    let mut v = json!({ "ok": ok, "problems": problems, "machines": analysis["machines"], "params": analysis["params"] });
    if analysis["sim_notes"].as_array().is_some_and(|n| !n.is_empty()) {
        v["cannot_be_simulated"] = analysis["sim_notes"].clone();
    }
    Ok(v)
}

async fn write(state: &web::Data<AppState>, w: Write) -> Answer {
    let exists = file_path(state, &w.name).map_err(|e| e.message)?.exists();
    if exists && !w.replace {
        return Err(format!("{} already exists. Choose another name, or read it and call again with `replace` true if the person wants it changed.", w.name));
    }
    json_of(write_file(state.clone(), web::Path::from(w.name.clone()), web::Json(WriteReq { content: w.content.clone() })).await).await?;
    let mut v = json!({ "saved": w.name, "replaced": exists });
    if w.name.ends_with(".sm") {
        v["check"] = check(state, w.content, None).await?;
    } else if let Err(e) = testing::parse_tests_limited(&w.content, state.settings.usize(config::LIMITS, "max_tests").max(1)) {
        v["problem"] = json!(e);
    }
    text(&v)
}

async fn tests(state: &web::Data<AppState>, t: Tests) -> Answer {
    let (source, file) = source_of(state, t.strategy, t.source).await?;
    let tests = match (t.tests, file) {
        (Some(t), _) => t,
        (None, Some(f)) => {
            let name = format!("{}.test.json", f.trim_end_matches(".sm"));
            file_text(state, name.clone()).await.map_err(|_| format!("there are no saved tests ({name}); give them as `tests`"))?
        }
        (None, None) => return Err("give the `tests` too".into()),
    };
    text(&json_of(super::run_tests(state.clone(), web::Json(TestReq { source, tests })).await).await?)
}

/// The first and last items of a long list, and how many there are.
fn ends(list: &Value) -> Value {
    let all = list.as_array().map(Vec::as_slice).unwrap_or_default();
    if all.len() <= 2 * SHOWN {
        return json!({ "count": all.len(), "all": all });
    }
    json!({ "count": all.len(), "first": all[..SHOWN], "last": all[all.len() - SHOWN..] })
}

fn last(list: &Value) -> Value {
    let all = list.as_array().map(Vec::as_slice).unwrap_or_default();
    json!(all[all.len().saturating_sub(SHOWN)..])
}

/// Leaves out what was not given, so that the defaults are those of the web page's requests.
fn given(mut v: Value) -> Value {
    if let Some(m) = v.as_object_mut() {
        m.retain(|_, v| !v.is_null());
    }
    v
}

fn unused(fields: &[(&str, bool)]) -> Result<(), String> {
    fields.iter().find(|(_, given)| *given).map_or(Ok(()), |(name, _)| Err(format!("`{name}` is not an argument of this tool")))
}

/// The page's request for a run over past prices.
async fn past_run(state: &web::Data<AppState>, r: Run) -> Result<BacktestReq, String> {
    unused(&[("name", r.name.is_some()), ("warmup_bars", r.warmup_bars.is_some()), ("max_drawdown_pct", r.max_drawdown_pct.is_some()), ("max_position_value", r.max_position_value.is_some())])?;
    let (source, _) = source_of(state, r.strategy, r.source).await?;
    let symbol = if r.symbols.is_empty() { "TEST".to_owned() } else { r.symbols.join(", ") };
    let data = match &r.provider {
        Some(p) => {
            let bars = r.bars.or(if r.start.is_none() { Some(500) } else { None });
            given(json!({ "kind": "provider", "provider": p, "symbol": symbol, "bar_size": r.bar_size.as_deref().unwrap_or("1day"), "bars": bars, "start": r.start, "end": r.end }))
        }
        None => json!({ "kind": "generate", "symbol": symbol, "generator": r.generated_prices.unwrap_or_else(|| json!({})) }),
    };
    args(given(json!({ "source": source, "machine": r.machine, "params": r.params, "data": data, "initial_cash": r.initial_cash, "fee_bps": r.fee_bps, "slippage_bps": r.slippage_bps, "fill": r.fill, "calendar": r.calendar })))
}

fn kind_of_prices(r: &Run) -> &'static str {
    if r.provider.is_some() { "real past prices" } else { "generated, not real" }
}

async fn backtest(state: &web::Data<AppState>, r: Run) -> Answer {
    let prices = kind_of_prices(&r);
    let v = json_of(run_backtest(state.clone(), web::Json(past_run(state, r).await?)).await).await?;
    if v["ok"] != json!(true) {
        return Err(text(&v["error"])?);
    }
    let (b, sums) = (&v["backtest"], &v["results"]);
    let bars = b["bars"].as_array().map(Vec::as_slice).unwrap_or_default();
    let equity: Vec<Value> = bars.iter().zip(b["equity"].as_array().into_iter().flatten()).enumerate().map(|(i, (bar, e))| json!({ "bar": i, "time": bar["label"], "equity": e })).collect();
    let run = json!({ "trades": b["trades"], "log": b["logs"], "equity": equity, "days": sums["days"], "warnings": b["warnings"] });
    let runs = state.runs();
    let kept = web::block(move || runs.keep(&run)).await.map_err(|e| e.to_string())?;
    text(&json!({
        "run": kept.as_ref().ok(),
        "run_note": kept.as_ref().map_or_else(|e| format!("All of this run cannot be read later: {e}"), |_| "Read every trade, log line, day and bar with read_backtest.".to_owned()),
        "prices": prices,
        "from": bars.first().map(|x| &x["label"]),
        "to": bars.last().map(|x| &x["label"]),
        "symbols": b["symbols"],
        "machine": b["machine"],
        "calendar": v["calendar"],
        "stats": b["stats"],
        "days": days(sums),
        "longest_holding": sums["longest_holding"],
        "sales_by_reason": sums["by_reason"],
        "trades": ends(&b["trades"]),
        "unfilled_orders": b["unfilled"].as_array().cloned().unwrap_or_default(),
        "final_states": b["final_states"],
        "warnings": last(&b["warnings"]),
        "log": last(&b["logs"]),
        "ai_calls_answered_with_fallbacks": b["ai_fallbacks"],
    }))
}

async fn sweep(state: &web::Data<AppState>, r: Run, s: Sweep) -> Answer {
    let prices = kind_of_prices(&r);
    let plan = sweep::Plan { values: s.values, train_bars: s.train_bars, test_bars: s.test_bars, test_start: s.test_start, roll_forward: s.roll_forward, rank_by: s.rank_by };
    let req = past_run(state, r).await?;
    if req.source.len() > state.max_file_bytes() {
        return Err("source is too large".into());
    }
    let st = state.clone();
    let done = web::block(move || {
        let (report, notes) = sweep_value(&st, req, plan)?;
        // Every combination of every training period, which may be many.
        let all: Vec<Value> = report.windows.iter().flat_map(|w| w.rows.iter().map(|row| with(json!(row), json!({ "training_from": w.train.from, "test_from": w.test.from })))).collect();
        let kept = st.runs().keep(&json!({ "combinations": all, "warnings": report.warnings }));
        Ok::<_, Value>((report, notes, kept))
    });
    let (report, notes, kept) = match done.await.map_err(|e| e.to_string())? {
        Ok(done) => done,
        Err(answer) => return Err(text(&answer["error"])?),
    };
    let mut v = json!({
        "run": kept.as_ref().ok(),
        "run_note": kept.as_ref().map_or_else(|e| format!("The combinations cannot be read later: {e}"), |_| "Read every combination with read_backtest, part `combinations`.".to_owned()),
        "prices": prices,
        "combinations": report.combinations,
        "combinations_tried": report.combinations_tried,
        "backtests": report.backtests,
        "ranked_by": report.ranked_by,
        "how_to_read": format!("Ranked by the training period only. The best of {} looks good partly because it was picked; `test` is what it did on later prices. Trying again with other values uses up the test period too.", report.combinations_tried),
        "warnings": report.warnings.iter().chain(&notes).collect::<Vec<_>>(),
    });
    let more = match &report.test_periods_together {
        None => {
            let w = &report.windows[0];
            json!({ "training_period": w.train, "test_period": w.test, "best_first": w.rows[..w.rows.len().min(SHOWN)] })
        }
        Some(together) => json!({
            "test_periods_together": together,
            "bars_left_out_at_the_start": report.bars_left_out,
            "periods": ends(&report.windows.iter().map(|w| json!({ "training_period": w.train, "test_period": w.test, "tried": w.tried, "best": w.rows.first() })).collect()),
        }),
    };
    v = with(v, more);
    text(&v)
}

/// The days of a run in short.
fn days(results: &Value) -> Value {
    let all = results["days"].as_array().map(Vec::as_slice).unwrap_or_default();
    let pnl = |d: &&Value| d["pnl"].as_f64().unwrap_or(0.0);
    json!({
        "count": all.len(),
        "a_day_is_a_date_in": results["days_by"],
        "best": all.iter().max_by(|a, b| pnl(a).total_cmp(&pnl(b))),
        "worst": all.iter().min_by(|a, b| pnl(a).total_cmp(&pnl(b))),
        "ended_holding_a_position": all.iter().filter(|d| d["held_at_end"].as_object().is_some_and(|h| !h.is_empty())).count(),
    })
}

async fn read_backtest(state: &web::Data<AppState>, p: Page) -> Answer {
    if !RUN_PARTS.contains(&p.part.as_str()) {
        return Err(format!("`part` is one of {}", RUN_PARTS.join(", ")));
    }
    let runs = state.runs();
    text(&web::block(move || runs.page(&p.run, &p.part, p.from, p.count.unwrap_or(100))).await.map_err(|e| e.to_string())??)
}

/// Whether a bot trades simulated money inside Studio. A brokerage connection may be called
/// anything, but only it has an environment.
fn simulated(s: &live::Summary) -> bool {
    s.execution == "simulated" && s.environment.is_none()
}

fn brief(s: &live::Summary) -> Value {
    json!({
        "id": s.id,
        "name": s.name,
        "status": s.status,
        "reason": s.reason,
        "money": if simulated(s) { "simulated" } else if s.environment == Some(ezt_broker::Environment::Live) { "real, at a brokerage" } else { "practice account at a brokerage" },
        "strategy": s.strategy_file,
        "machine": s.machine,
        "prices": s.feed,
        "symbols": s.symbols,
        "bars": s.bars,
        "equity": s.equity,
        "return_pct": s.return_pct,
        "costs": s.costs,
        "buy_and_hold_pct": s.buy_hold_pct,
        "drawdown_pct": s.drawdown_pct,
        "trades": s.fills,
    })
}

fn bot(state: &web::Data<AppState>, id: &str) -> Answer {
    let d = state.live.get(id).map_err(|e| live_err(e).message)?;
    let d = d.detail(&Cursor { tail: Some(0), ..Default::default() });
    let mut v = brief(&d.summary);
    let whole = serde_json::to_value(&d).map_err(|e| e.to_string())?;
    let events: Vec<Value> = last(&whole["events"]).as_array().into_iter().flatten().map(|e| json!({ "ts_ms": e["ts_ms"], "kind": e["kind"], "message": e["message"] })).collect();
    for (name, value) in [("stats", whole["stats"].clone()), ("cash", whole["cash"].clone()), ("positions", whole["positions"].clone()), ("states", whole["processes"].clone()), ("limits", whole["limits"].clone()), ("latest_trades", last(&whole["trades"])), ("latest_events", json!(events)), ("warnings", last(&whole["warnings"]))] {
        v[name] = value;
    }
    text(&v)
}

/// Whether a strategy can ask an AI, which a bot would do on the person's own paid connection.
/// `AI` is reached only through a value or type of that name, wherever it stands in the strategy.
fn asks_ai(strategy: &model::Strategy) -> bool {
    format!("{strategy:?}").split('"').any(|part| part.trim() == "AI")
}

async fn start(state: &web::Data<AppState>, r: Run) -> Answer {
    unused(&[("fill", r.fill.is_some()), ("bars", r.bars.is_some()), ("start", r.start.is_some()), ("end", r.end.is_some())])?;
    let (source, file) = source_of(state, r.strategy, r.source).await?;
    let strategy = model::parse(&source).map_err(|d| format!("the strategy has a syntax error on line {}: {}", d.line, d.message))?;
    if asks_ai(&strategy) {
        return Err("this strategy asks an AI while it runs, which costs the person money on their own AI connection. They can start it in Studio, under Live.".into());
    }
    let symbols = if r.symbols.is_empty() { vec!["TEST".to_owned()] } else { r.symbols };
    let feed = match &r.provider {
        Some(p) => json!({ "kind": "data", "provider": p, "symbols": symbols, "bar_size": r.bar_size.as_deref().unwrap_or("1day") }),
        None if symbols.len() > 1 => return Err("generated prices are for one symbol; choose a provider for several".into()),
        None => json!({ "kind": "simulated", "symbol": symbols[0], "generator": r.generated_prices.unwrap_or_else(|| json!({})) }),
    };
    let request = given(json!({
        "name": r.name.ok_or("give the bot a `name`")?,
        "source": source,
        "strategy_file": file,
        "machine": r.machine,
        "params": r.params,
        "feed": feed,
        "initial_cash": r.initial_cash,
        "fee_bps": r.fee_bps,
        "slippage_bps": r.slippage_bps,
        "warmup_bars": r.warmup_bars,
        "calendar": r.calendar,
        "max_drawdown_pct": r.max_drawdown_pct,
        "max_position_value": r.max_position_value,
        "execution": { "kind": "simulated" },
        // Results are kept as a paper run where there is a database for them.
        "paper": state.live.results().is_some(),
    }));
    let request: DeployRequest = args(request)?;
    let manager = state.live.clone();
    let s = web::block(move || manager.deploy(request)).await.map_err(|e| e.to_string())?.map_err(|e| live_err(e).message)?;
    text(&brief(&s))
}

async fn control(state: &web::Data<AppState>, c: Control) -> Answer {
    if !["pause", "resume", "stop"].contains(&c.action.as_str()) {
        return Err("`action` is pause, resume or stop".into());
    }
    let s = state.live.get(&c.id).map_err(|e| live_err(e).message)?.summary();
    if !simulated(&s) {
        return Err(format!("{} trades at a brokerage, so only the person can change it, in Studio under Live", s.name));
    }
    json_of(live_action(state.clone(), web::Path::from((c.id.clone(), c.action)), web::Json(ActionBody { flatten: c.sell_first })).await).await?;
    text(&brief(&state.live.get(&c.id).map_err(|e| live_err(e).message)?.summary()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{test as atest, App};

    const STRATEGY: &str = crate::builtins::BUILTINS[0].source;

    #[actix_web::test]
    async fn an_app_writes_tests_and_runs_a_practice_bot() {
        let dir = tempfile::tempdir().unwrap();
        let state = super::super::tests::state(dir.path());
        let app = atest::init_service(App::new().configure(|c| configure(c, state.clone()))).await;
        macro_rules! send {
            ($body:expr $(, $name:expr => $value:expr)*) => {{
                let req = atest::TestRequest::post().uri("/mcp").insert_header(("Host", "127.0.0.1:8787"))$(.insert_header(($name, $value)))*.set_payload($body.to_string());
                let res = atest::call_service(&app, req.to_request()).await;
                let status = res.status().as_u16();
                (status, serde_json::from_slice::<Value>(&atest::read_body(res).await).unwrap_or(Value::Null))
            }};
        }
        macro_rules! rpc {
            ($method:expr, $params:expr) => {
                send!(json!({ "jsonrpc": "2.0", "id": 7, "method": $method, "params": $params }), "Content-Type" => "application/json")
            };
        }
        // Calls a tool; gives its text, read as JSON where it is, and whether it failed.
        macro_rules! tool {
            ($name:expr, $args:expr) => {{
                let v = rpc!("tools/call", json!({ "name": $name, "arguments": $args })).1;
                let text = v["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{v}")).to_owned();
                (serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)), v["result"]["isError"] == json!(true))
            }};
        }

        // The protocol.
        let (_, v) = rpc!("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } }));
        assert_eq!((v["id"].as_i64(), v["result"]["protocolVersion"].as_str()), (Some(7), Some("2025-06-18")));
        assert_eq!(rpc!("initialize", json!({ "protocolVersion": "1999-01-01" })).1["result"]["protocolVersion"], VERSIONS[0]);
        let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
        assert_eq!(send!(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), "Content-Type" => "application/json").0, 202);
        assert_eq!(send!(ping, "Content-Type" => "text/plain").0, 415);
        assert_eq!(send!(ping, "Content-Type" => "application/json", "MCP-Protocol-Version" => "1999-01-01").0, 400);
        assert_eq!(send!(ping, "Content-Type" => "application/json", "Origin" => "https://evil.example").0, 404);
        assert_eq!(send!("{", "Content-Type" => "application/json").1["error"]["code"], PARSE_ERROR);
        assert_eq!(send!(json!([ping]), "Content-Type" => "application/json").1["error"]["code"], INVALID_REQUEST);
        assert_eq!(rpc!("resources/list", json!({})).1["error"]["code"], NO_SUCH_METHOD);
        assert_eq!(rpc!("tools/call", json!({ "name": "rm" })).1["error"]["code"], INVALID_PARAMS);
        let get = atest::call_service(&app, atest::TestRequest::get().uri("/mcp").insert_header(("Host", "127.0.0.1:8787")).to_request()).await;
        assert_eq!(get.status().as_u16(), 405);
        let tools = rpc!("tools/list", json!({})).1;
        for t in tools["result"]["tools"].as_array().unwrap() {
            assert!(t["inputSchema"]["properties"].is_object() && t["description"].as_str().unwrap().len() > 20, "{t}");
        }

        // Writing a strategy.
        assert!(tool!("read_guide", json!({})).0.as_str().unwrap().contains("machine"));
        assert!(tool!("read_guide", json!({ "part": "examples" })).0.as_str().unwrap().contains("```sml"));
        let (v, failed) = tool!("write_strategy", json!({ "name": "mine.sm", "content": "machine {" }));
        assert!(!failed && v["check"]["ok"] == json!(false) && !v["check"]["problems"].as_array().unwrap().is_empty(), "{v}");
        assert!(tool!("write_strategy", json!({ "name": "mine.sm", "content": STRATEGY })).1, "it must not write over a file unasked");
        assert!(!tool!("write_strategy", json!({ "name": "mine.sm", "content": STRATEGY, "replace": true })).1);
        assert_eq!(tool!("read_strategy", json!({ "name": "mine.sm" })).0, STRATEGY);
        for bad in ["../mine.sm", "settings.json", ".auth/accounts.json"] {
            assert!(tool!("read_strategy", json!({ "name": bad })).1 && tool!("write_strategy", json!({ "name": bad, "content": "x" })).1, "{bad}");
        }
        let (v, failed) = tool!("check_strategy", json!({ "strategy": "mine.sm" }));
        assert!(!failed && v["machines"].as_array().is_some_and(|m| !m.is_empty()), "{v}");
        assert!(tool!("check_strategy", json!({})).1 && tool!("check_strategy", json!({ "sauce": "x" })).1);

        // Trying it.
        let (v, failed) = tool!("backtest", json!({ "strategy": "mine.sm", "symbols": ["ABC"], "generated_prices": { "kind": "sine", "bars": 300 } }));
        assert_eq!((&v["stats"]["costs"]["fee_bps"], &v["stats"]["costs"]["slippage_bps"]), (&json!(0.0), &json!(0.0)));
        assert!(v["stats"]["costs"]["note"].as_str().unwrap().contains("both zero"), "{v}");
        assert!(!failed && v["prices"] == "generated, not real" && v["stats"].is_object() && v["trades"]["count"].is_u64(), "{v}");
        let (v, _) = tool!("backtest", json!({ "strategy": "mine.sm", "symbols": ["ABC"], "fill": "next_open", "generated_prices": { "kind": "sine", "bars": 300 } }));
        assert_eq!((&v["stats"]["fill"], v["unfilled_orders"].is_array()), (&json!("next_open"), true), "{v}");
        assert!(tool!("backtest", json!({ "strategy": "mine.sm", "fill": "tomorrow" })).1);

        // All of a run, page by page.
        let trades = "machine T { param sym: Symbol; param account: Account = SandBox; init { launch (p, IN); } process p { listen Tickers[sym]; \
            state IN: goto OUT { account.buy(sym, 1); printf(\"in\"); } state OUT: goto IN { account.sell(sym, 1, \"next bar\"); printf(\"out\"); } } }";
        let (v, failed) = tool!("backtest", json!({ "source": trades, "generated_prices": { "kind": "sine", "bars": 301 } }));
        assert!(!failed && v["trades"]["count"] == 301 && v["days"]["count"] == 301, "{v}");
        assert_eq!((&v["longest_holding"]["bars"], &v["longest_holding"]["time"]), (&json!(1), &json!("1 day")));
        assert_eq!((&v["sales_by_reason"][0]["reason"], &v["sales_by_reason"][0]["sales"]), (&json!("next bar"), &json!(150)));
        let run = v["run"].as_str().unwrap();
        for part in ["trades", "log", "equity", "days"] {
            let (mut from, mut seen) = (json!(0), 0);
            while !from.is_null() {
                let (p, failed) = tool!("read_backtest", json!({ "run": run, "part": part, "from": from }));
                assert!(!failed && p["total"] == 301, "{p}");
                seen += p["items"].as_array().unwrap().len();
                from = p["next"].clone();
            }
            assert_eq!(seen, 301, "{part}");
        }
        assert_eq!(tool!("read_backtest", json!({ "run": run, "part": "trades", "from": 1, "count": 1 })).0["items"][0]["reason"], "next bar");
        assert!(tool!("read_backtest", json!({ "run": run, "part": "source" })).1);
        // It is in this person's workspace: another one does not find it.
        let other = tempfile::tempdir().unwrap();
        assert!(super::super::tests::state(other.path()).runs().page(run, "trades", 0, 1).unwrap_err().contains("no run"));
        // Its limits are settings.
        state.settings.update(config::LIMITS, json!({ "runs_kept": 0 }).as_object().unwrap()).unwrap();
        assert!(tool!("read_backtest", json!({ "run": run, "part": "log" })).1);
        let (v, failed) = tool!("backtest", json!({ "source": trades }));
        assert!(!failed && v["run"].is_null() && v["run_note"].as_str().unwrap().contains("Settings"), "{v}");
        assert!(tool!("backtest", json!({ "strategy": "mine.sm", "provider": "none" })).1);
        assert!(tool!("run_tests", json!({ "strategy": "mine.sm" })).0.as_str().unwrap().contains("no saved tests"));
        assert_eq!(tool!("list_data_providers", json!({})).0["providers"], json!([]));

        // Many parameter values at once.
        let sized = "machine S { param sym: Symbol; param size: int = 1; param account: Account = SandBox; init { launch (p, IN); } process p { listen Tickers[sym]; \
            state IN: goto OUT { account.buy(sym, size); } state OUT: goto IN { account.sell(sym, size); } } }";
        state.settings.update(config::LIMITS, json!({ "runs_kept": 5 }).as_object().unwrap()).unwrap();
        let trend = json!({ "kind": "trend_up", "bars": 200 });
        let (v, failed) = tool!("sweep", json!({ "source": sized, "generated_prices": trend, "values": { "size": (1..=20).collect::<Vec<_>>() } }));
        assert!(!failed && v["combinations"] == 20 && v["combinations_tried"] == 20 && v["best_first"].as_array().unwrap().len() == SHOWN, "{v}");
        assert_eq!((&v["training_period"]["bars"], &v["test_period"]["bars"], &v["prices"]), (&json!(140), &json!(60), &json!("generated, not real")));
        assert!(v["best_first"][0]["train"]["return_pct"].as_f64() >= v["best_first"][1]["train"]["return_pct"].as_f64() && v["best_first"][0]["test"]["return_pct"].is_number());
        let (p, failed) = tool!("read_backtest", json!({ "run": v["run"], "part": "combinations", "from": 15 }));
        assert!(!failed && p["total"] == 20 && p["items"][4]["rank"] == 20 && p["items"][4]["values"]["size"].is_number(), "{p}");
        let rolling = json!({ "source": sized, "generated_prices": trend, "values": { "size": [1, 9] }, "train_bars": 60, "test_bars": 20, "roll_forward": true, "rank_by": "return_per_drawdown" });
        let (v, failed) = tool!("sweep", rolling);
        assert!(!failed && v["test_periods_together"]["periods"] == 7 && v["periods"]["count"] == 7 && v["backtests"] == 14, "{v}");
        assert!(v["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().starts_with("Few trades")), "{v}");
        for wrong in [json!({ "values": { "size": [1] } }), json!({ "source": sized }), json!({ "source": sized, "values": { "size": 3 } }), json!({ "source": sized, "values": { "size": [1] }, "name": "x" }), json!({ "source": sized, "values": { "size": [1] }, "rank_by": "luck" })] {
            assert!(tool!("sweep", wrong).1, "{wrong}");
        }
        state.settings.update(config::SWEEPS, json!({ "max_combinations": 3 }).as_object().unwrap()).unwrap();
        // The limit comes before anything is loaded.
        let (v, failed) = tool!("sweep", json!({ "source": sized, "provider": "none", "values": { "size": [1, 2, 3, 4] } }));
        assert!(failed && v.to_string().contains("more than the 3 allowed"), "{v}");

        // A strategy that reads `session` needs a trading calendar from Settings and real dates.
        let hours = "machine H { param sym: Symbol; init { launch (p, A); } process p { listen Tickers[sym]; state A: goto B on session.is_open; state B; } }";
        for (calendar, why) in [(json!(null), "real dates and times"), (json!("nowhere"), "no trading calendar named")] {
            let (v, failed) = tool!("backtest", json!({ "source": hours, "calendar": calendar }));
            assert!(failed && v.to_string().contains(why), "{v}");
        }

        // A bot trades simulated money, and can be paused and stopped again.
        let (bot, failed) = tool!("start_bot", json!({ "name": "Try", "strategy": "mine.sm", "generated_prices": { "kind": "sine" }, "max_drawdown_pct": 20, "slippage_bps": 3 }));
        assert!(!failed && bot["money"] == "simulated", "{bot}");
        let id = bot["id"].as_str().unwrap();
        assert_eq!(tool!("list_bots", json!({})).0["bots"][0]["id"], id);
        let (v, failed) = tool!("get_bot", json!({ "id": id }));
        assert_eq!(v["costs"]["slippage_bps"], 3.0, "{v}");
        assert!(!failed && v["limits"].is_object() && v["positions"].is_array(), "{v}");
        assert_eq!(tool!("control_bot", json!({ "id": id, "action": "pause" })).0["status"], "paused");
        assert!(tool!("control_bot", json!({ "id": id, "action": "delete" })).1);
        assert_eq!(tool!("control_bot", json!({ "id": id, "action": "stop" })).0["status"], "stopped");
        // Neither an account at a brokerage nor the person's paid AI connection can be asked for.
        assert!(tool!("start_bot", json!({ "name": "Real", "strategy": "mine.sm", "execution": { "kind": "broker", "connection": "x" } })).1);
    }

    #[test]
    fn strategies_that_ask_an_ai_are_recognised_wherever_the_question_is() {
        for asks in [include_str!("../../../../examples/ai_news_gate.sm"), include_str!("../../../../tests/parity/ai.sm")] {
            assert!(asks_ai(&model::parse(asks).unwrap()));
        }
        assert!(!asks_ai(&model::parse(STRATEGY).unwrap()));
    }
}
