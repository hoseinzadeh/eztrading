//! The HTTP API and the embedded web UI of Strategy Studio.
//!
//! Local-first by design: it binds to loopback by default, answers only to
//! known `Host` headers (DNS-rebinding protection), accepts mutations only as
//! `application/json` (so a foreign web page cannot trigger them without a CORS
//! preflight, which is never granted), and only touches `*.sm` and
//! `*.test.json` files directly inside its workspace directory.
//!
//! AI apps use the same handlers as tools: see [`mcp`].

mod mcp;

use crate::cluster_access::{Refused, Viewer};
use actix_web::{HttpMessage as _, HttpRequest};
use crate::analyze::{analyze, simulation_blockers};
use crate::ast::show;
use crate::calendar_fill;
use crate::diagram::diagram;
use crate::live::{self, Cursor, DeployRequest, LiveError};
use crate::market::{self, Generator, Market};
use crate::model::{self, Diagnostic, Severity};
use crate::sim::{self, Config};
use crate::config;
use crate::results::Results;
use crate::session;
use crate::settings::{Settings, SettingsError};
use crate::sweep;
use crate::testing;
use actix_web::http::header;
use actix_web::{guard, web, HttpResponse, ResponseError};
use ezt_agent::agent::{self, Context, Task};
use ezt_agent::compiler::{Checker, Validator};
use ezt_agent::llm::Llm;
use ezt_agent::prompts::Prompts;
use ezt_agent::settings::{self as assistant, Settings as AssistantSettings};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

pub const INDEX_HTML: &str = include_str!("../assets/index.html");
pub const APP_JS: &str = include_str!("../assets/app.js");
pub const APP_CSS: &str = include_str!("../assets/app.css");
pub const SML_JS: &str = include_str!("../assets/sml-language.js");
pub const COMPARE_JS: &str = include_str!("../assets/compare.js");
pub const CHARTS_JS: &str = include_str!("../assets/charts.js");
pub const NOTIFY_JS: &str = include_str!("../assets/notify.js");
pub const OPTIONS_JS: &str = include_str!("../assets/options.js");
pub const PAPER_JS: &str = include_str!("../assets/paper.js");
pub const GALLERY_JS: &str = include_str!("../assets/gallery.js");
pub const CALENDARS_JS: &str = include_str!("../assets/calendars.js");
pub const BROKER_SIGN_IN_HTML: &str = include_str!("../assets/broker-sign-in.html");
pub const BROKER_SIGN_IN_JS: &str = include_str!("../assets/broker-sign-in.js");
/// The strategy a new paper run starts with unless another is picked.
pub const TREND_RIDER: &str = include_str!("../../../examples/trend_rider.sm");


pub type SharedLlm = Arc<dyn Llm>;

pub struct AppState {
    pub dir: PathBuf,
    pub checker: Arc<Checker>,
    pub stdlib: String,
    pub allowed_hosts: Vec<String>,
    pub live: Arc<live::Manager>,
    pub cluster: Arc<crate::cluster::Cluster>,
    /// Everything adjustable in the Settings page (see `crate::settings`).
    pub settings: Arc<Settings>,
    /// The database AI connections and saved answers are kept in (`None`: workspace files).
    pub ai_db: Option<Arc<ezt_inference::db::DbInference>>,
    /// Trading calendars that are filled from a provider (see `crate::calendar_fill`).
    pub calendars: crate::calendar_fill::Fills,
}

impl AppState {
    fn max_file_bytes(&self) -> usize {
        config::max_file_bytes(&self.settings)
    }

    /// The backtests kept in this workspace, for apps to read.
    pub fn runs(&self) -> crate::runs::Runs {
        crate::runs::Runs::in_workspace(&self.dir, config::run_limits(&self.settings))
    }
}

#[derive(Debug)]
pub struct ApiError {
    status: actix_web::http::StatusCode,
    message: String,
}

impl ApiError {
    fn bad(message: impl Into<String>) -> Self {
        Self { status: actix_web::http::StatusCode::BAD_REQUEST, message: message.into() }
    }
    fn not_found(message: impl Into<String>) -> Self {
        Self { status: actix_web::http::StatusCode::NOT_FOUND, message: message.into() }
    }
    fn forbidden(message: impl Into<String>) -> Self {
        Self { status: actix_web::http::StatusCode::FORBIDDEN, message: message.into() }
    }
    fn conflict(message: impl Into<String>) -> Self {
        Self { status: actix_web::http::StatusCode::CONFLICT, message: message.into() }
    }
    fn internal(message: impl Into<String>) -> Self {
        Self { status: actix_web::http::StatusCode::INTERNAL_SERVER_ERROR, message: message.into() }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl ResponseError for ApiError {
    fn status_code(&self) -> actix_web::http::StatusCode {
        self.status
    }
    fn error_response(&self) -> HttpResponse {
        HttpResponse::build(self.status).json(json!({ "error": self.message }))
    }
}

type ApiResult = Result<HttpResponse, ApiError>;

pub fn host_allowed(host_header: Option<&str>, allowed: &[String]) -> bool {
    let Some(host) = host_header else { return false };
    // Strip the port; keep IPv6 brackets intact.
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().map(|h| format!("[{h}]")).unwrap_or_default()
    } else {
        host.split(':').next().unwrap_or("").to_owned()
    };
    let name = name.to_lowercase();
    matches!(name.as_str(), "localhost" | "127.0.0.1" | "[::1]") || allowed.iter().any(|a| a.eq_ignore_ascii_case(&name))
}

/// A request that carries an `Origin` must come from one of our own origins.
/// (Browsers add `Origin` to cross-site writes; same-origin GETs may omit it.)
pub fn origin_allowed(origin: Option<&str>, allowed: &[String]) -> bool {
    match origin {
        None => true,
        Some(o) => {
            let rest = o.strip_prefix("http://").or_else(|| o.strip_prefix("https://"));
            rest.map_or(false, |r| host_allowed(Some(r.split('/').next().unwrap_or("")), allowed))
        }
    }
}

pub fn configure(cfg: &mut web::ServiceConfig, state: web::Data<AppState>) {
    let allowed = state.allowed_hosts.clone();
    let max_body = state.settings.usize(config::SERVER, "max_body_kib").max(64) * 1024;
    cfg.app_data(state)
        .app_data(web::PayloadConfig::new(max_body)) // the body of /mcp
        .app_data(web::JsonConfig::default().limit(max_body).error_handler(|err, _| ApiError::bad(err.to_string()).into()))
        .service(
            web::scope("")
                .guard(guard::fn_guard(move |ctx| {
                    let h = ctx.head().headers();
                    host_allowed(h.get(header::HOST).and_then(|v| v.to_str().ok()), &allowed)
                        && origin_allowed(h.get(header::ORIGIN).and_then(|v| v.to_str().ok()), &allowed)
                }))
                .route("/", web::get().to(|| async { page("text/html; charset=utf-8", INDEX_HTML) }))
                .route("/app.js", web::get().to(|| async { page("text/javascript; charset=utf-8", APP_JS) }))
                .route("/app.css", web::get().to(|| async { page("text/css; charset=utf-8", APP_CSS) }))
                .route("/notify.js", web::get().to(|| async { page("text/javascript; charset=utf-8", NOTIFY_JS) }))
                .route("/charts.js", web::get().to(|| async { page("text/javascript; charset=utf-8", CHARTS_JS) }))
                .route("/compare.js", web::get().to(|| async { page("text/javascript; charset=utf-8", COMPARE_JS) }))
                .route("/options.js", web::get().to(|| async { page("text/javascript; charset=utf-8", OPTIONS_JS) }))
                .route("/paper.js", web::get().to(|| async { page("text/javascript; charset=utf-8", PAPER_JS) }))
                .route("/gallery.js", web::get().to(|| async { page("text/javascript; charset=utf-8", GALLERY_JS) }))
                .route("/calendars.js", web::get().to(|| async { page("text/javascript; charset=utf-8", CALENDARS_JS) }))
                .route("/gallery/{logo}", web::get().to(gallery_logo))
                .route(BROKER_SIGN_IN, web::get().to(broker_signed_in))
                .route("/broker-sign-in.js", web::get().to(|| async { page("text/javascript; charset=utf-8", BROKER_SIGN_IN_JS) }))
                .route("/sml-language.js", web::get().to(|| async { page("text/javascript; charset=utf-8", SML_JS) }))
                .route("/favicon.ico", web::get().to(|| async { HttpResponse::NoContent().finish() }))
                // Only POST: there is no stream to open and no session to end.
                .service(web::resource("/mcp").route(web::post().to(mcp::serve)))
                .route("/api/connect/apps", web::get().to(mcp::address))
                .route("/api/health", web::get().to(health))
                .route("/api/gallery", web::get().to(|| async { HttpResponse::Ok().json(crate::gallery::catalog()) }))
                .route("/api/files", web::get().to(list_files))
                .route("/api/files/{name}", web::get().to(read_file))
                .route("/api/files/{name}", web::put().to(write_file))
                .route("/api/analyze", web::post().to(analyze_source))
                .route("/api/compile", web::post().to(compile_source))
                .route("/api/backtest", web::post().to(run_backtest))
                .route("/api/financials", web::post().to(financials))
                .route("/api/builtin-strategies", web::get().to(|| async { HttpResponse::Ok().json(json!({ "strategies": crate::builtins::BUILTINS })) }))
                .route("/api/test", web::post().to(run_tests))
                .route("/api/cluster", web::get().to(cluster_status))
                .route("/api/cluster/deploy", web::post().to(cluster_deploy))
                .route("/api/cluster/tasks", web::get().to(cluster_tasks))
                .route("/api/cluster/tasks/{id}", web::get().to(cluster_task))
                .route("/api/cluster/bots/{id}/stop", web::post().to(cluster_stop))
                .route("/api/cluster/bots/{id}/ai", web::post().to(cluster_bot_ai))
                .route("/api/cluster/bots/{id}/log", web::get().to(cluster_bot_log))
                .route("/api/cluster/performance", web::get().to(cluster_performance))
                .route("/api/cluster/performance/{id}", web::get().to(cluster_performance_run))
                .route("/api/brokers", web::get().to(brokers_list))
                .route("/api/brokers/kill", web::post().to(brokers_kill))
                .route("/api/brokers/schema", web::get().to(brokers_schema))
                .route("/api/brokers/import", web::post().to(brokers_import))
                .route("/api/brokers/mappings/{api}", web::get().to(broker_mapping_get))
                .route("/api/brokers/mappings/{api}", web::put().to(broker_mapping_put))
                .route("/api/brokers/mappings/{api}", web::delete().to(broker_mapping_delete))
                .route("/api/brokers/connections/{name}", web::put().to(broker_connection_put))
                .route("/api/brokers/connections/{name}", web::delete().to(broker_connection_delete))
                .route("/api/brokers/connections/{name}/sign-in", web::post().to(broker_sign_in))
                .route("/api/brokers/sign-in", web::post().to(broker_sign_in_finish))
                .route("/api/brokers/{name}/settings", web::get().to(brokers_settings))
                .route("/api/brokers/{name}/test", web::post().to(brokers_test))
                .route("/api/notifications", web::get().to(notify_list))
                .route("/api/notifications/{name}", web::put().to(notify_save))
                .route("/api/notifications/{name}", web::delete().to(notify_delete))
                .route("/api/notifications/{name}/test", web::post().to(notify_test))
                .route("/api/data-providers", web::get().to(data_list))
                .route("/api/data-providers/schema", web::get().to(data_schema))
                .route("/api/cluster/data-providers", web::post().to(cluster_data))
                .route("/api/data-providers/import", web::post().to(data_import))
                .route("/api/data-providers/{name}", web::get().to(data_get))
                .route("/api/data-providers/{name}", web::put().to(data_save))
                .route("/api/data-providers/{name}", web::delete().to(data_remove))
                .route("/api/data-providers/{name}/test", web::post().to(data_test))
                .route("/api/data-providers/{name}/keys/{key}", web::put().to(data_set_key))
                .route("/api/data-providers/{name}/keys/{key}", web::delete().to(data_clear_key))
                .route("/api/calendars", web::get().to(calendars_get))
                .route("/api/calendars/fill", web::post().to(calendars_fill))
                .route("/api/calendars/{name}/refresh", web::post().to(calendars_refresh))
                .route("/api/options/sources", web::get().to(options_sources))
                .route("/api/options/chain", web::post().to(options_chain))
                .route("/api/options/positions", web::get().to(options_positions))
                .route("/api/paper", web::get().to(paper_list))
                .route("/api/paper/{id}", web::get().to(paper_report))
                .route("/api/paper/{id}", web::delete().to(paper_delete))
                .route("/api/live", web::get().to(live_list))
                .route("/api/live", web::post().to(live_deploy))
                .route("/api/live/emergency-stop", web::post().to(live_emergency))
                .route("/api/live/{id}", web::get().to(live_detail))
                .route("/api/live/{id}", web::delete().to(live_delete))
                .route("/api/live/{id}/source", web::get().to(live_source))
                .route("/api/live/{id}/limits", web::put().to(live_limits))
                .route("/api/live/{id}/{action}", web::post().to(live_action))
                .route("/api/inference/schema", web::get().to(inference_schema))
                .route("/api/inference/providers", web::get().to(inference_providers))
                .route("/api/inference/providers/{name}", web::get().to(inference_provider_get))
                .route("/api/inference/providers/{name}", web::put().to(inference_provider_save))
                .route("/api/inference/providers/{name}", web::delete().to(inference_provider_delete))
                .route("/api/inference/import", web::post().to(inference_import))
                .route("/api/inference/export", web::get().to(inference_export))
                .route("/api/inference/connections", web::get().to(inference_list))
                .route("/api/inference/connections/{name}", web::put().to(inference_save))
                .route("/api/inference/connections/{name}", web::delete().to(inference_delete))
                .route("/api/inference/connections/{name}/test", web::post().to(inference_test))
                .route("/api/inference/test", web::post().to(inference_try))
                .route("/api/settings", web::get().to(settings_get))
                // before `{section}`: these names are taken, no section may use them
                .route("/api/settings/export", web::get().to(settings_export))
                .route("/api/settings/import", web::post().to(settings_import))
                // `saved-secrets` can't be a section id (ids have no `-`)
                .route("/api/settings/saved-secrets/{id}", web::put().to(secret_put))
                .route("/api/settings/saved-secrets/{id}", web::delete().to(secret_remove))
                .route("/api/settings/{section}", web::put().to(settings_put))
                .route("/api/settings/{section}/test", web::post().to(settings_test))
                .route("/api/settings/{section}/connections", web::post().to(settings_add))
                .route("/api/settings/{section}/connections/{name}", web::put().to(settings_edit))
                .route("/api/settings/{section}/connections/{name}", web::delete().to(settings_remove))
                .route("/api/settings/{section}/connections/{name}/test", web::post().to(settings_test_saved))
                .route("/api/ai/status", web::get().to(ai_status))
                .route("/api/ai/chat/stream", web::post().to(ai_chat_stream))
                .route("/api/ai/{task}/stream", web::post().to(ai_task_stream))
                .route("/api/ai/{task}", web::post().to(ai_task)),
        );
}

fn page(content_type: &'static str, body: &'static str) -> HttpResponse {
    HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, content_type))
        .insert_header((header::CACHE_CONTROL, "no-cache"))
        .insert_header(("X-Content-Type-Options", "nosniff"))
        .body(body)
}

/// A service's logo, shown on its button in Settings. The policy matters only for an SVG opened
/// as a page of its own: it can run and load nothing.
async fn gallery_logo(name: web::Path<String>) -> ApiResult {
    let (kind, bytes) = crate::gallery::logo(&name).ok_or_else(|| ApiError::not_found("no such logo"))?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, kind))
        .insert_header((header::CACHE_CONTROL, "no-cache"))
        .insert_header((header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; sandbox"))
        .insert_header(("X-Content-Type-Options", "nosniff"))
        .body(bytes))
}

async fn health(state: web::Data<AppState>) -> HttpResponse {
    // Whether the assistant has a connection that can hold a conversation (without calling it).
    let reg = state.live.inference();
    let ai = config::assistant_settings(&state.settings).ok().and_then(|s| reg.get(s.connection.trim())).map_or(false, |c| reg.can_chat(&c));
    HttpResponse::Ok().json(json!({ "ok": true, "ai": ai }))
}

// ---- files ---------------------------------------------------------------

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        && (name.ends_with(".sm") || name.ends_with(".test.json"))
        && !name.contains("..")
}

fn file_path(state: &AppState, name: &str) -> Result<PathBuf, ApiError> {
    if !valid_name(name) {
        return Err(ApiError::bad("file names may use letters, digits, `_`, `-` and `.`, and must end in .sm or .test.json"));
    }
    Ok(state.dir.join(name))
}

async fn list_files(state: web::Data<AppState>) -> ApiResult {
    let mut files = vec![];
    let entries = std::fs::read_dir(&state.dir).map_err(|e| ApiError::internal(format!("cannot read workspace: {e}")))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = entry.metadata().ok();
        if valid_name(&name) && meta.as_ref().map_or(false, |m| m.is_file()) {
            let kind = if name.ends_with(".sm") { "strategy" } else { "tests" };
            files.push(json!({ "name": name, "kind": kind, "size": meta.map_or(0, |m| m.len()) }));
        }
    }
    files.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(HttpResponse::Ok().json(json!({ "files": files })))
}

async fn read_file(state: web::Data<AppState>, name: web::Path<String>) -> ApiResult {
    let path = file_path(&state, &name)?;
    match std::fs::read_to_string(&path) {
        Ok(content) => Ok(HttpResponse::Ok().json(json!({ "name": *name, "content": content }))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ApiError::not_found("no such file")),
        Err(e) => Err(ApiError::internal(format!("cannot read file: {e}"))),
    }
}

#[derive(Deserialize)]
struct WriteReq {
    content: String,
}

async fn write_file(state: web::Data<AppState>, name: web::Path<String>, body: web::Json<WriteReq>) -> ApiResult {
    let path = file_path(&state, &name)?;
    if body.content.len() > state.max_file_bytes() {
        return Err(ApiError::bad(format!("files are limited to {} KiB", state.max_file_bytes() / 1024)));
    }
    let tmp = state.dir.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, &body.content).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|e| ApiError::internal(format!("cannot write file: {e}")))?;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

// ---- analysis ------------------------------------------------------------

#[derive(Deserialize)]
struct SourceReq {
    source: String,
    #[serde(default)]
    machine: Option<String>,
}

fn params_json(strategy: &model::Strategy, machine: Option<&str>) -> Value {
    let Some(m) = strategy.machine(machine).or_else(|| strategy.machine(None)) else { return json!([]) };
    let items: Vec<Value> = m
        .params
        .iter()
        .map(|p| {
            let default = p.default.as_ref().map(show);
            let all_symbols = p.ty.starts_with("Vec") && matches!(&p.default, None) || default.as_deref() == Some("{}");
            json!({
                "name": p.name,
                "type": p.ty,
                "label": p.label,
                "default": if all_symbols { Value::Null } else { json!(default) },
                "hint": if all_symbols { json!("all symbols in the data") } else { Value::Null },
                "options": p.options.iter().map(|(v, l)| json!({ "value": show(v), "label": l })).collect::<Vec<_>>(),
                "required": p.default.is_none() && !all_symbols && p.ty != "Account" && p.ty != "Symbol",
            })
        })
        .collect();
    Value::Array(items)
}

async fn analyze_source(state: web::Data<AppState>, body: web::Json<SourceReq>) -> ApiResult {
    let SourceReq { source, machine } = body.into_inner();
    if source.len() > state.max_file_bytes() {
        return Err(ApiError::bad("source is too large"));
    }
    let resp = web::block(move || match model::parse(&source) {
        Err(d) => json!({ "ok": false, "diagnostics": [d], "diagram": null, "params": [], "machines": [], "sim_notes": [] }),
        Ok(strategy) => {
            let mut diagnostics = analyze(&strategy);
            diagnostics.extend(strategy.notes.iter().cloned());
            let d = diagram(&strategy, machine.as_deref());
            json!({
                "ok": true,
                "diagnostics": diagnostics,
                "diagram": d,
                "params": params_json(&strategy, machine.as_deref()),
                "machines": strategy.machines.iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
                "sim_notes": simulation_blockers(&strategy, machine.as_deref().filter(|n| strategy.machine(Some(n)).is_some())),
            })
        }
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(resp))
}

/// What the assistant's check runs: the compiler, then Studio's own analysis, which
/// finds what the compiler lets through (such as a misspelt field).
struct FullCheck(Arc<Checker>);

impl Validator for FullCheck {
    fn check(&self, source: &str) -> ezt_agent::compiler::Report {
        let mut report = self.0.check(source);
        if let (true, Ok(strategy)) = (report.ok, model::parse(source)) {
            report.diagnostics.extend(analyze(&strategy).iter().filter(|d| d.severity == Severity::Error).map(|d| format!("line {}: {}", d.line, d.message)));
            report.ok = report.diagnostics.is_empty();
        }
        report
    }
}

/// Parses the compiler's `strategy.sm:(row,col): message` lines into positioned diagnostics.
fn compiler_diagnostics(lines: &[String]) -> Vec<Diagnostic> {
    lines
        .iter()
        .filter(|l| !l.starts_with("lint:")) // positioned equivalents come from the analysis
        .map(|l| {
            let rest = l.strip_prefix("strategy.sm:").unwrap_or(l);
            if let Some(inner) = rest.strip_prefix('(') {
                if let Some((pos, msg)) = inner.split_once("):") {
                    if let Some((r, c)) = pos.split_once(',') {
                        if let (Ok(r), Ok(c)) = (r.trim().parse(), c.trim().parse()) {
                            return Diagnostic::new(r, c, Severity::Error, msg.trim());
                        }
                    }
                }
            }
            Diagnostic::new(1, 1, Severity::Error, rest.trim())
        })
        .collect()
}

async fn compile_source(state: web::Data<AppState>, body: web::Json<SourceReq>) -> ApiResult {
    let source = body.into_inner().source;
    if source.len() > state.max_file_bytes() {
        return Err(ApiError::bad("source is too large"));
    }
    let checker = state.checker.clone();
    let report = web::block(move || checker.check(&source)).await.map_err(|e| ApiError::internal(e.to_string()))?;
    let mut diagnostics = compiler_diagnostics(&report.diagnostics);
    for d in &mut diagnostics {
        if d.message.contains("cannot run compiler") {
            d.message.push_str(" - build it with `cargo build -p compile` (or pass --compiler)");
        }
    }
    // `ok` reflects the compiler only; lints are shown by the analysis.
    let ok = diagnostics.is_empty() && !report.diagnostics.iter().any(|l| l.starts_with("internal error"));
    Ok(HttpResponse::Ok().json(json!({ "ok": ok, "diagnostics": diagnostics, "text": report.render() })))
}

// ---- backtest and tests --------------------------------------------------

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum DataSpec {
    Generate {
        #[serde(default = "default_symbol")]
        symbol: String,
        #[serde(default)]
        generator: Generator,
    },
    Csv {
        #[serde(default = "default_symbol")]
        symbol: String,
        csv: String,
    },
    /// History from a market-data provider the user set up, saved for later runs.
    Provider(ProviderHistory),
}

/// Which history to load from a provider: a date range (`start`, optional `end`) or the most
/// recent `bars` finished bars.
#[derive(Deserialize, Clone)]
struct ProviderHistory {
    provider: String,
    symbol: String,
    bar_size: ezt_data::BarSize,
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    end: Option<String>,
    #[serde(default)]
    bars: Option<usize>,
    /// IANA zone for `start`/`end` written with a clock time but no offset (default UTC).
    #[serde(default)]
    time_zone: Option<String>,
    /// Ask the provider again instead of using saved history.
    #[serde(default)]
    refresh: bool,
    /// Also load these smaller bars and match limit and stop orders against them.
    #[serde(default)]
    detail_bar_size: Option<ezt_data::BarSize>,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Reads a `start`/`end` field: a date (`2024-01-02`, the whole day in UTC), a date and time
/// (`2024-01-02 09:30`, in `tz`), a time with an offset (RFC 3339) or Unix seconds.
fn history_time(field: &str, text: &str, tz: ezt_data::time::Tz, end_of_day: bool) -> Result<i64, String> {
    let t = text.trim();
    let plain_date = t.len() == 10 && t.as_bytes().get(4) == Some(&b'-') && t.as_bytes().get(7) == Some(&b'-');
    let v = ezt_data::time::parse(&Value::String(t.to_owned()), None, tz).ok_or_else(|| format!("`{field}`: `{t}` is not a date (use 2024-01-02, 2024-01-02 09:30 or an RFC 3339 time)"))?;
    Ok(if plain_date && end_of_day { v + 86_399 } else { v })
}

/// Loads a provider's history for a backtest (blocking). Returns the bars and a summary of
/// where they came from.
fn provider_history(reg: &ezt_data::Registry, h: &ProviderHistory, now: i64) -> Result<(Vec<market::Bar>, Value), String> {
    let symbol = h.symbol.trim();
    if symbol.is_empty() {
        return Err("choose a symbol".into());
    }
    let tz: ezt_data::time::Tz = match &h.time_zone {
        Some(z) if !z.trim().is_empty() => z.trim().parse().map_err(|_| format!("`time_zone`: `{z}` is not an IANA time zone name"))?,
        _ => ezt_data::time::Tz::UTC,
    };
    let size = h.bar_size;
    let what = format!("{symbol} from {}", h.provider);
    // Say what the provider can't do before looking at dates.
    let spec = reg.spec(&h.provider)?;
    if spec.plan(&size).is_none() {
        let have: Vec<String> = spec.native_sizes().iter().map(|b| b.to_string()).collect();
        return Err(format!("{} cannot provide {size} bars (it serves: {})", h.provider, if have.is_empty() { "none".into() } else { have.join(", ") }));
    }
    let loaded = match (h.start.as_deref().filter(|s| !s.trim().is_empty()), h.bars) {
        (Some(start), _) => {
            let from = history_time("start", start, tz, false)?;
            let to = match h.end.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(e) => history_time("end", e, tz, true)?,
                None => now,
            };
            if from > to {
                return Err("the start date is after the end date".into());
            }
            if from > now {
                return Err("the start date is in the future".into());
            }
            let approx = (to.min(now) - from) / size.secs().max(1);
            if approx > (market::MAX_BARS as i64) * 4 {
                return Err(format!("{} to {} is about {approx} {size} bars; a backtest takes at most {}. Shorten the range or use a larger bar size", market::iso_timestamp(from), market::iso_timestamp(to.min(now)), market::MAX_BARS));
            }
            reg.history_cached(&h.provider, symbol, &size, from, to, now, h.refresh)
        }
        (None, Some(n)) => {
            if n == 0 || n > market::MAX_BARS {
                return Err(format!("`bars` must be 1 to {}", market::MAX_BARS));
            }
            reg.last_bars_cached(&h.provider, symbol, &size, n, now, h.refresh)
        }
        (None, None) => return Err("give a start date, or a number of recent bars".into()),
    }
    .map_err(|e| format!("{what}: {}", e.message))?;
    if loaded.bars.is_empty() {
        return Err(format!("{what}: the provider sent no {size} bars for that range; check the symbol, the dates and the bar size"));
    }
    if loaded.bars.len() > market::MAX_BARS {
        return Err(format!("{what}: {} bars; a backtest takes at most {}. Shorten the range or use a larger bar size", loaded.bars.len(), market::MAX_BARS));
    }
    let daily = size.secs() >= 86_400;
    let label = |t: i64| {
        let iso = market::iso_timestamp(t);
        if daily && t.rem_euclid(86_400) == 0 {
            iso[..10].to_owned()
        } else {
            iso
        }
    };
    let bars: Vec<market::Bar> = loaded.bars.iter().map(|b| market::Bar { label: label(b.time), open: b.open, high: b.high, low: b.low, close: b.close, volume: b.volume }).collect();
    let (first, last) = (loaded.bars.first().map(|b| b.time).unwrap_or(0), loaded.bars.last().map(|b| b.time).unwrap_or(0));
    let info = json!({
        "provider": h.provider,
        "symbol": symbol,
        "bar_size": size.to_string(),
        "bars": bars.len(),
        "first": market::iso_timestamp(first),
        "last": market::iso_timestamp(last),
        "from_cache": loaded.from_cache,
        "fetched": loaded.fetched,
        "meta": loaded.meta,
        "cache_note": loaded.cache_note,
    });
    Ok((bars, info))
}

fn default_symbol() -> String {
    "TEST".into()
}

/// `"ORCL, AAPL msft"` as separate symbols, without repeats.
fn symbol_list(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for s in text.split([',', ' ', ';']).filter(|s| !s.is_empty()) {
        if !out.iter().any(|o| o == s) {
            out.push(s.to_owned());
        }
    }
    out
}

fn default_bar_seconds() -> f64 {
    86_400.0
}

fn default_cash() -> f64 {
    100_000.0
}

#[derive(Deserialize)]
struct BacktestReq {
    source: String,
    #[serde(default)]
    machine: Option<String>,
    #[serde(default)]
    params: BTreeMap<String, Value>,
    data: DataSpec,
    /// Seconds per bar for generated and CSV data (default one day). Provider history uses
    /// its own bar size.
    #[serde(default)]
    bar_seconds: Option<f64>,
    #[serde(default = "default_cash")]
    initial_cash: f64,
    /// Left out, the fee and slippage are those of Settings.
    #[serde(default)]
    fee_bps: Option<f64>,
    #[serde(default)]
    slippage_bps: Option<f64>,
    /// When market orders fill: `same_close` or `next_open`. Left out, as in Settings.
    #[serde(default)]
    fill: Option<ezt_broker::FillRule>,
    /// Where the strategy's `news()` comes from (none: there is no news).
    #[serde(default)]
    news: Option<BacktestNews>,
    /// The trading calendar behind `session`, by its name in Settings (left out: the one for the symbol).
    #[serde(default)]
    calendar: Option<String>,
    /// How the simulated account lists and prices options.
    #[serde(default)]
    options: ezt_broker::options::SimulatedOptions,
    /// How the strategy's AI calls are answered (off by default).
    #[serde(default)]
    ai: BacktestAi,
}

#[derive(Deserialize)]
struct BacktestNews {
    provider: String,
}

/// A company's yearly reports, from the copy in the workspace if it is under a week old.
fn company_reports(st: &AppState, symbol: &str) -> Result<Vec<ezt_data::financials::Report>, String> {
    let file: String = symbol.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let path = st.dir.join(".financials").join(format!("{file}.json"));
    let fresh = std::fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e.as_secs() < 7 * 86_400));
    let saved = || std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok());
    if fresh {
        if let Some(r) = saved() {
            return Ok(r);
        }
    }
    match ezt_data::financials::fetch(symbol) {
        Ok(r) => {
            let _ = std::fs::create_dir_all(st.dir.join(".financials"));
            let _ = std::fs::write(&path, serde_json::to_vec(&r).unwrap_or_default());
            Ok(r)
        }
        // An old copy is better than nothing when the SEC cannot be reached.
        Err(e) => saved().ok_or(e),
    }
}

#[derive(Deserialize)]
struct FinancialsRequest {
    symbols: Vec<String>,
}

/// The yearly reports of some companies (for picking stocks).
async fn financials(st: web::Data<AppState>, req: web::Json<FinancialsRequest>) -> HttpResponse {
    let symbols = req.into_inner().symbols;
    if symbols.len() > 100 {
        return HttpResponse::BadRequest().json(json!({ "ok": false, "error": "at most 100 symbols" }));
    }
    let out = web::block(move || {
        let (mut found, mut missing) = (serde_json::Map::new(), serde_json::Map::new());
        for s in &symbols {
            match company_reports(&st, s) {
                Ok(r) => found.insert(s.clone(), json!(r)),
                Err(e) => missing.insert(s.clone(), json!(e)),
            };
        }
        json!({ "ok": true, "companies": found, "missing": missing })
    })
    .await;
    match out {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(e) => HttpResponse::InternalServerError().json(json!({ "ok": false, "error": e.to_string() })),
    }
}

/// Loads the news for a backtest's symbols and dates, keeping a copy in the workspace
/// so that running the same backtest again asks nothing.
fn backtest_news(st: &AppState, provider: &str, market: &Market, now: i64) -> Result<(sim::News, Value), String> {
    let spec = st.live.data().spec(provider)?;
    if spec.news.is_none() {
        return Err(format!("{provider} has no news"));
    }
    let mut news = sim::News::new();
    let mut counts = serde_json::Map::new();
    let mut source = None;
    for (symbol, bars) in &market.series {
        let close = |b: Option<&market::Bar>| b.and_then(|b| sim::news::bar_close(&b.label, market.bar_secs));
        let (Some(first), Some(last)) = (close(bars.first()), close(bars.last())) else {
            return Err("news needs price data with real dates: use history from a data provider or a CSV with dates".into());
        };
        // A week before the first bar, so it has something to look back on.
        let (from, to) = (first - 7 * 86_400, last.min(now));
        let file: String = format!("{provider}-{symbol}-{from}-{to}").chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
        let path = st.dir.join(".news").join(format!("{file}.json"));
        let saved = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Vec<ezt_data::NewsItem>>(&t).ok());
        let items = match saved {
            Some(i) => i,
            None => {
                if source.is_none() {
                    source = Some(st.live.data().open(provider).map_err(|e| e.message)?);
                }
                let items = source.as_ref().expect("opened above").news(symbol, from, to).map_err(|e| format!("news for {symbol} from {provider}: {}", e.message))?;
                // Only a range that is over cannot gain more articles later.
                if to < now - 86_400 {
                    let _ = std::fs::create_dir_all(st.dir.join(".news"));
                    let _ = std::fs::write(&path, serde_json::to_vec(&items).unwrap_or_default());
                }
                items
            }
        };
        counts.insert(symbol.clone(), json!(items.len()));
        news.insert(symbol.clone(), items);
    }
    Ok((news, json!({ "provider": provider, "articles": counts })))
}

#[derive(Deserialize)]
struct BacktestAi {
    #[serde(default)]
    mode: sim::AiMode,
    #[serde(default = "default_ai_calls")]
    max_calls: usize,
}

impl Default for BacktestAi {
    fn default() -> Self {
        BacktestAi { mode: sim::AiMode::Off, max_calls: default_ai_calls() }
    }
}

fn default_ai_calls() -> usize {
    200
}

fn fail(message: impl Into<String>) -> Value {
    json!({ "ok": false, "error": { "message": message.into() } })
}

/// What a backtest request asks for, with its prices loaded: ready to run, once or many times.
struct Prepared {
    strategy: model::Strategy,
    /// The first symbol.
    symbol: String,
    single: bool,
    market: Market,
    cfg: Config,
    calendar: Option<ezt_data::calendar::Calendar>,
    real_dates: bool,
    /// Bars that not every symbol has.
    dropped: usize,
    /// Where a provider's prices came from.
    data_info: Value,
    news_info: Value,
    financials_missing: Vec<String>,
}

/// Loads what a backtest request needs (blocking). An error is the answer to give the caller.
fn prepare_backtest(st: &AppState, req: &BacktestReq) -> Result<Prepared, Value> {
    let strategy = model::parse(&req.source).map_err(|d| json!({ "ok": false, "error": { "line": d.line, "message": d.message } }))?;
    let mut bar_seconds = req.bar_seconds.unwrap_or_else(default_bar_seconds);
    let mut data_info = Value::Null;
    // The symbol box may name several: "ORCL, AAPL, MSFT".
    let wanted = match &req.data {
        DataSpec::Generate { symbol, .. } | DataSpec::Csv { symbol, .. } => symbol_list(symbol),
        DataSpec::Provider(h) => symbol_list(&h.symbol),
    };
    if wanted.len() > market::MAX_SYMBOLS {
        return Err(fail(format!("at most {} symbols are supported", market::MAX_SYMBOLS)));
    }
    let mut series = vec![];
    let mut detail_bars: Vec<(String, Vec<market::Bar>)> = vec![];
    match &req.data {
        DataSpec::Generate { generator, .. } => {
            for (i, symbol) in wanted.iter().enumerate() {
                // Each symbol gets its own price path.
                let g = Generator { seed: generator.seed.wrapping_add(i as u64), ..generator.clone() };
                match market::generate(&g, bar_seconds) {
                    Ok(b) => series.push((symbol.clone(), b)),
                    Err(e) => return Err(fail(e)),
                }
            }
        }
        DataSpec::Csv { csv, .. } => {
            if wanted.len() > 1 {
                return Err(fail("CSV data holds one symbol; use a data provider or generated data for several"));
            }
            match market::parse_csv(csv, bar_seconds) {
                Ok(b) => series.push((wanted.first().cloned().unwrap_or_else(default_symbol), b)),
                Err(e) => return Err(fail(e)),
            }
        }
        DataSpec::Provider(h) => {
            if wanted.is_empty() {
                return Err(fail("choose a symbol"));
            }
            bar_seconds = h.bar_size.secs() as f64;
            let mut infos = vec![];
            for symbol in &wanted {
                match provider_history(st.live.data(), &ProviderHistory { symbol: symbol.clone(), ..h.clone() }, unix_now()) {
                    Ok((b, info)) => {
                        series.push((symbol.clone(), b));
                        infos.push(info);
                    }
                    Err(e) => return Err(fail(e)),
                }
            }
            if let Some(fine) = h.detail_bar_size {
                if fine.secs() >= h.bar_size.secs() {
                    return Err(fail(format!("the finer bar size ({fine}) must be smaller than the bar size ({})", h.bar_size)));
                }
                for (symbol, bars) in &series {
                    let (Some(first), Some(last)) = (bars.first(), bars.last()) else { continue };
                    let wanted = ProviderHistory { symbol: symbol.clone(), bar_size: fine, start: Some(first.label.clone()), end: Some(last.label.clone()), bars: None, detail_bar_size: None, ..h.clone() };
                    match provider_history(st.live.data(), &wanted, unix_now()) {
                        Ok((b, _)) => detail_bars.push((symbol.clone(), b)),
                        Err(e) => return Err(fail(e)),
                    }
                }
            }
            data_info = infos.first().cloned().unwrap_or(Value::Null);
            if infos.len() > 1 {
                data_info["symbols"] = Value::Array(infos);
            }
        }
    }
    if series.is_empty() {
        return Err(fail("choose a symbol"));
    }
    let single = series.len() == 1;
    let symbol = series[0].0.clone();
    let (market, dropped) = if single {
        let bars = series.pop().map(|s| s.1).unwrap_or_default();
        (Market::single(&symbol, bars, bar_seconds), 0)
    } else {
        match Market::aligned(series, bar_seconds) {
            Ok(m) => m,
            Err(e) => return Err(fail(e)),
        }
    };
    let mut detail = sim::Detail::new();
    for (symbol, fine) in &detail_bars {
        if let Some(bars) = market.series.get(symbol) {
            detail.insert(symbol.clone(), market::split_into(bars, fine));
        }
    }
    let mut news_info = Value::Null;
    let mut news = None;
    if let Some(n) = req.news.as_ref().filter(|n| !n.provider.is_empty()) {
        match backtest_news(st, &n.provider, &market, unix_now()) {
            Ok((items, info)) => {
                news = Some(Arc::new(items));
                news_info = info;
            }
            Err(e) => return Err(fail(e)),
        }
    }
    // Company figures are only fetched for a strategy that asks for them.
    let mut financials = None;
    let mut financials_missing = vec![];
    if req.source.contains("financials(") {
        let mut all = sim::Financials::new();
        for symbol in market.series.keys() {
            match company_reports(st, symbol) {
                Ok(r) => {
                    all.insert(symbol.clone(), r);
                }
                Err(e) => financials_missing.push(format!("no financials for {symbol}: {e}")),
            }
        }
        financials = Some(Arc::new(all));
    }
    let costs = st.live.simulated_costs();
    let mut calendar = None;
    if session::used_by(&strategy, req.machine.as_deref()) || req.calendar.is_some() {
        match session::Calendars::read(&st.settings).choose(req.calendar.as_deref(), &symbol) {
            Ok(c) => calendar = c,
            Err(e) => return Err(fail(e)),
        }
    }
    let real_dates = match &req.data {
        DataSpec::Generate { .. } => false,
        DataSpec::Csv { csv, .. } => market::csv_has_dates(csv),
        DataSpec::Provider(_) => true,
    };
    let session = match session::Sessions::of(calendar.as_ref(), real_dates, false) {
        Ok(s) => s,
        Err(e) => return Err(fail(e)),
    };
    let cfg = Config { session, machine: req.machine.clone(), params: req.params.clone(), initial_cash: req.initial_cash, fee_bps: req.fee_bps.unwrap_or(costs.fee_bps), slippage_bps: req.slippage_bps.unwrap_or(costs.slippage_bps), fill: req.fill.unwrap_or(costs.fill), detail: Arc::new(detail), news, financials, options: req.options.clone(), ..Default::default() };
    Ok(Prepared { strategy, symbol, single, market, cfg, calendar, real_dates, dropped, data_info, news_info, financials_missing })
}

/// Runs a backtest request (blocking). Errors the caller should see come back as `{"ok": false, ...}`.
fn backtest_value(st: &AppState, req: BacktestReq) -> Value {
    let kill = st.live.brokers().kill_switch();
    let ai = sim::for_backtest(req.ai.mode, req.ai.max_calls, st.live.inference(), &st.dir, st.ai_db.as_deref(), Arc::new(move || kill.is_tripped()));
    let Prepared { strategy, symbol, single, market, cfg, calendar, real_dates, dropped, data_info, news_info, mut financials_missing } = match prepare_backtest(st, &req) {
        Ok(p) => p,
        Err(answer) => return answer,
    };
    match sim::backtest_with_ai(&strategy, &market, &cfg, ai) {
        Err(e) => json!({ "ok": false, "error": { "line": e.line, "bar": e.bar, "message": e.message } }),
        Ok(mut b) => {
            b.warnings.append(&mut financials_missing);
            if dropped > 0 {
                b.warnings.push(left_out(dropped));
            }
            // A saved test holds one price series, so there is none to capture from several.
            let golden = single.then(|| {
                let prices = market.series[&symbol].iter().map(|b| b.close).collect();
                let mut t = testing::golden("captured from backtest", &symbol, prices, req.params.clone(), req.machine.clone(), &b);
                (t.fee_bps, t.slippage_bps) = (cfg.fee_bps, cfg.slippage_bps);
                t.fill = cfg.fill;
                let bars = market.series[&symbol].as_slice();
                // Closes alone are not enough for `session`, which needs dates, nor for orders that fill at real opens.
                let opens = cfg.fill == ezt_broker::FillRule::NextOpen && bars.windows(2).any(|b| b[1].open != b[0].close);
                if calendar.is_some() || opens {
                    (real_dates && t.keep_bars(bars, market.bar_secs, calendar.clone())).then_some(t)
                } else {
                    Some(t)
                }
            }).flatten();
            // A day is the exchange's trading date where its calendar is known.
            let hours = calendar.clone().or_else(|| session::Calendars::read(&st.settings).choose(None, &symbol).ok().flatten());
            let results = Results::of(&b, market.bar_secs, hours.and_then(|c| c.schedule().ok()).as_ref());
            let mut out = json!({ "ok": true, "backtest": b, "golden": golden, "results": results });
            if let Some(c) = &calendar {
                out["calendar"] = json!(c.name);
            }
            if !data_info.is_null() {
                out["data"] = data_info;
            }
            if !news_info.is_null() {
                out["news"] = news_info;
            }
            out
        }
    }
}

/// Tries many parameter values on the prices of a backtest request, which are loaded once (blocking).
fn sweep_value(st: &AppState, req: BacktestReq, plan: sweep::Plan) -> Result<(sweep::Report, Vec<String>), Value> {
    let limits = config::sweep_limits(&st.settings);
    // Before any price is loaded.
    sweep::count(&plan.values, limits.combinations).map_err(fail)?;
    let _turn = sweep::Turn::take(&st.dir).map_err(fail)?;
    let p = prepare_backtest(st, &req)?;
    let report = sweep::run(&p.strategy, &p.market, &p.cfg, &plan, &limits).map_err(fail)?;
    let mut notes = p.financials_missing;
    if p.dropped > 0 {
        notes.push(left_out(p.dropped));
    }
    Ok((report, notes))
}

fn left_out(bars: usize) -> String {
    format!("{bars} bar(s) were left out because not every symbol has a price at that time")
}

async fn run_backtest(state: web::Data<AppState>, body: web::Json<BacktestReq>) -> ApiResult {
    let req = body.into_inner();
    if req.source.len() > state.max_file_bytes() {
        return Err(ApiError::bad("source is too large"));
    }
    if req.ai.max_calls > sim::MAX_BACKTEST_CALLS {
        return Err(ApiError::bad(format!("ai.max_calls can be at most {}", sim::MAX_BACKTEST_CALLS)));
    }
    let st = state.clone();
    let resp = web::block(move || backtest_value(&st, req)).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(resp))
}

#[derive(Deserialize)]
struct TestReq {
    source: String,
    /// The text of a `.test.json` file.
    tests: String,
}

async fn run_tests(state: web::Data<AppState>, body: web::Json<TestReq>) -> ApiResult {
    let req = body.into_inner();
    let max_tests = state.settings.usize(config::LIMITS, "max_tests").max(1);
    let resp = web::block(move || -> Value {
        let strategy = match model::parse(&req.source) {
            Ok(s) => s,
            Err(d) => return json!({ "ok": false, "error": format!("the strategy has a syntax error on line {}: {}", d.line, d.message) }),
        };
        let file = match testing::parse_tests_limited(&req.tests, max_tests) {
            Ok(f) => f,
            Err(e) => return json!({ "ok": false, "error": e }),
        };
        let results = testing::run_tests(&strategy, &file);
        let passed = results.iter().filter(|r| r.passed).count();
        json!({ "ok": true, "results": results, "passed": passed, "failed": results.len() - passed })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(resp))
}

// ---- AI --------------------------------------------------------------------

/// The prompts the assistant uses: the built-in ones, or those in a folder of the workspace.
fn prompts_for(state: &AppState, s: &AssistantSettings) -> Result<Prompts, String> {
    if let Some(d) = s.prompts_dir() {
        if d.is_absolute() || d.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
            return Err("the assistant's prompts folder must be a folder inside the workspace, like `prompts`".into());
        }
    }
    Prompts::load(s.prompts_path(&state.dir).as_deref())
}

/// The assistant's settings, read again for every request, and the model they point at.
fn assistant_model(state: &AppState) -> Result<(AssistantSettings, SharedLlm), (String, String)> {
    let s = config::assistant_settings(&state.settings).map_err(|e| (String::new(), e))?;
    let m = assistant::model(state.live.inference(), &s).map_err(|e| (s.connection.clone(), e))?;
    Ok((s, m))
}

async fn ai_status(state: web::Data<AppState>) -> ApiResult {
    let st = state.clone();
    let v = web::block(move || match assistant_model(&st) {
        Ok((s, m)) => json!({ "enabled": true, "model": m.describe(), "connection": s.connection, "note": "" }),
        Err((connection, note)) => json!({ "enabled": false, "model": "", "connection": connection, "note": note }),
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(v))
}

#[derive(Deserialize, Default)]
struct AiReq {
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    source: String,
}

/// Runs one assistant task. `on_text` gets the model's text as it arrives (false from it stops the run).
fn run_ai(st: &AppState, task: &str, req: &AiReq, max_file_bytes: usize, on_text: Option<&dyn Fn(&str) -> bool>) -> Result<Value, ApiError> {
    let (s, llm) = match assistant_model(st) {
        Ok(v) => v,
        Err((_, e)) => return Ok(json!({ "ok": false, "error": e })),
    };
    if req.prompt.chars().count() > s.max_request_chars || req.source.len() > max_file_bytes {
        return Err(ApiError::bad("the request is too large"));
    }
    let prompts = match prompts_for(st, &s) {
        Ok(p) => p,
        Err(e) => return Ok(json!({ "ok": false, "error": e })),
    };
    let checker = FullCheck(st.checker.clone());
    let mut cfg = s.config(false, false);
    cfg.max_source_bytes = cfg.max_source_bytes.min(max_file_bytes);
    let ctx = Context { llm: &*llm, validator: &checker, stdlib: &st.stdlib, prompts: &prompts, on_text };
    let diagnostics;
    let t = match task {
        "generate" => {
            if req.prompt.trim().is_empty() {
                return Err(ApiError::bad("describe the strategy you want"));
            }
            Task::Generate(&req.prompt)
        }
        "fix" => {
            diagnostics = checker.check(&req.source).render();
            Task::Fix { source: &req.source, diagnostics: &diagnostics }
        }
        "explain" => Task::Explain(&req.source),
        other => return Err(ApiError::not_found(format!("unknown AI task `{other}`"))),
    };
    Ok(match agent::run(&ctx, t, &cfg) {
        Ok(o) => json!({
            "ok": true,
            "source": o.source,
            "summary": o.summary,
            "usage": { "turns": o.turns, "checks": o.checks, "input_tokens": o.input_tokens, "output_tokens": o.output_tokens },
        }),
        Err(e) => json!({ "ok": false, "error": e }),
    })
}

async fn ai_task(state: web::Data<AppState>, task: web::Path<String>, body: web::Json<AiReq>) -> ApiResult {
    let task = task.into_inner();
    let req = body.into_inner();
    let st = state.clone();
    let max_file_bytes = state.max_file_bytes();
    let resp = web::block(move || run_ai(&st, &task, &req, max_file_bytes, None))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    Ok(HttpResponse::Ok().json(resp))
}

/// One server-sent event.
fn sse(event: &str, data: &Value) -> web::Bytes {
    web::Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

/// The same task as `ai_task`, answered as a stream of events: `delta` ({"text"}) for each piece
/// of the model's text, then one `done` with what `ai_task` would have returned, or `error`
/// ({"error"}). Closing the connection stops the run.
async fn ai_task_stream(state: web::Data<AppState>, task: web::Path<String>, body: web::Json<AiReq>) -> HttpResponse {
    let task = task.into_inner();
    let req = body.into_inner();
    let st = state.clone();
    let max_file_bytes = state.max_file_bytes();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<web::Bytes, std::convert::Infallible>>();
    actix_web::rt::spawn(async move {
        let sender = tx.clone();
        let result = web::block(move || {
            let send = |t: &str| sender.send(Ok(sse("delta", &json!({ "text": t })))).is_ok();
            run_ai(&st, &task, &req, max_file_bytes, Some(&send))
        })
        .await;
        let last = match result {
            Ok(Ok(v)) => sse("done", &v),
            Ok(Err(e)) => sse("error", &json!({ "error": e.to_string() })),
            Err(e) => sse("error", &json!({ "error": e.to_string() })),
        };
        let _ = tx.send(Ok(last));
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|b| (b, rx)) });
    HttpResponse::Ok()
        .content_type("text/event-stream")
        .insert_header((header::CACHE_CONTROL, "no-cache"))
        .insert_header(("X-Accel-Buffering", "no"))
        .streaming(stream)
}

/// What the chat's tools do in Studio: the same tests and simulator as the Test and Backtest buttons.
struct StudioHost<'a>(&'a AppState);

impl ezt_agent::chat::Host for StudioHost<'_> {
    fn run_tests(&self, source: &str, tests: &Value) -> Result<String, String> {
        let strategy = model::parse(source).map_err(|d| format!("the strategy has a syntax error on line {}: {}", d.line, d.message))?;
        let text = match tests {
            Value::String(t) => t.clone(),
            other => other.to_string(),
        };
        let max_tests = self.0.settings.usize(config::LIMITS, "max_tests").max(1);
        let file = testing::parse_tests_limited(&text, max_tests)?;
        let results = testing::run_tests(&strategy, &file);
        let passed = results.iter().filter(|r| r.passed).count();
        let mut out = format!("{passed} passed, {} failed", results.len() - passed);
        for r in &results {
            out.push_str(&format!("\n{} {} ({} trades)", if r.passed { "PASS" } else { "FAIL" }, r.name, r.trades));
            if let Some(e) = &r.error {
                out.push_str(&format!("\n  could not run: {e}"));
            }
            for f in &r.failures {
                out.push_str(&format!("\n  - {f}"));
            }
        }
        Ok(out)
    }

    fn backtest(&self, source: &str, input: &Value) -> Result<String, String> {
        let symbol = input["symbol"].as_str().filter(|s| !s.is_empty()).unwrap_or("TEST").to_owned();
        let data = match input["csv"].as_str() {
            Some(csv) => json!({ "kind": "csv", "symbol": symbol, "csv": csv }),
            None => {
                let mut g = input.get("generator").filter(|g| g.is_object()).cloned().unwrap_or_else(|| json!({}));
                if g.get("kind").is_none() {
                    g["kind"] = json!("random_walk");
                }
                if g.get("bars").is_none() {
                    g["bars"] = json!(250);
                }
                json!({ "kind": "generate", "symbol": symbol, "generator": g })
            }
        };
        let req: BacktestReq = serde_json::from_value(json!({ "source": source, "params": input.get("params").cloned().unwrap_or_else(|| json!({})), "data": data }))
            .map_err(|e| format!("invalid backtest request: {e}"))?;
        let r = backtest_value(self.0, req);
        if r["ok"] != true {
            let e = &r["error"];
            return Err(match e["message"].as_str() {
                Some(m) => match e["line"].as_u64() {
                    Some(l) => format!("{m} (line {l})"),
                    None => m.to_owned(),
                },
                None => e.as_str().unwrap_or("the backtest failed").to_owned(),
            });
        }
        let b = &r["backtest"];
        let st = &b["stats"];
        let trades = b["trades"].as_array().cloned().unwrap_or_default();
        let mut out = format!(
            "{} bars of {}: {} fills, return {:.2}% (buy and hold {:.2}%), max drawdown {:.2}%",
            st["bars"], b["symbol"].as_str().unwrap_or(""), st["fills"], st["total_return_pct"].as_f64().unwrap_or(0.0),
            st["buy_hold_return_pct"].as_f64().unwrap_or(0.0), st["max_drawdown_pct"].as_f64().unwrap_or(0.0),
        );
        out.push_str(&format!("\nstats: {st}\nfinal states: {}", b["final_states"]));
        for t in trades.iter().take(15) {
            out.push_str(&format!("\nbar {} {} {} @ {}", t["bar"], t["side"].as_str().unwrap_or(""), t["shares"], t["price"]));
        }
        if trades.len() > 15 {
            out.push_str(&format!("\n… and {} more fills", trades.len() - 15));
        }
        if !r["results"]["longest_holding"].is_null() {
            out.push_str(&format!("\nlongest holding: {}", r["results"]["longest_holding"]));
        }
        for reason in r["results"]["by_reason"].as_array().into_iter().flatten() {
            out.push_str(&format!("\nsales by reason: {reason}"));
        }
        for w in b["warnings"].as_array().into_iter().flatten().take(5) {
            out.push_str(&format!("\nwarning: {}", w.as_str().unwrap_or("")));
        }
        Ok(out)
    }
}

#[derive(Deserialize)]
struct ChatTurnIn {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct ChatReq {
    messages: Vec<ChatTurnIn>,
    #[serde(default)]
    source: String,
}

const MAX_CHAT_MESSAGES: usize = 60;
const MAX_CHAT_CHARS: usize = 400_000;

/// The conversation as the model should see it: it starts with the user and alternates.
fn chat_history(req: &ChatReq, max_user_chars: usize) -> Result<Vec<ezt_inference::ChatMessage>, ApiError> {
    use ezt_inference::ChatMessage;
    if req.messages.is_empty() || req.messages.len() > MAX_CHAT_MESSAGES {
        return Err(ApiError::bad(format!("send between 1 and {MAX_CHAT_MESSAGES} messages")));
    }
    if req.messages.iter().map(|m| m.content.chars().count()).sum::<usize>() > MAX_CHAT_CHARS {
        return Err(ApiError::bad("the conversation is too long; start a new chat"));
    }
    let mut out: Vec<(bool, String)> = vec![];
    for m in &req.messages {
        let user = match m.role.as_str() {
            "user" => true,
            "assistant" => false,
            other => return Err(ApiError::bad(format!("unknown role `{other}`"))),
        };
        if user && m.content.chars().count() > max_user_chars {
            return Err(ApiError::bad("the message is too long"));
        }
        if m.content.trim().is_empty() {
            continue;
        }
        match out.last_mut() {
            Some((u, text)) if *u == user => {
                text.push_str("\n\n");
                text.push_str(&m.content);
            }
            None if !user => {}
            _ => out.push((user, m.content.clone())),
        }
    }
    if !matches!(out.last(), Some((true, _))) {
        return Err(ApiError::bad("the conversation must end with a message from the user"));
    }
    Ok(out.into_iter().map(|(user, text)| if user { ChatMessage::User(text) } else { ChatMessage::Assistant { text, calls: vec![], raw: None } }).collect())
}

/// One chat exchange. `on_text` gets the model's words as they arrive, `on_tool` each tool it used.
fn run_chat(
    st: &AppState,
    req: &ChatReq,
    max_file_bytes: usize,
    on_text: Option<&dyn Fn(&str) -> bool>,
    on_tool: &dyn Fn(&ezt_agent::chat::ToolEvent) -> bool,
) -> Result<Value, ApiError> {
    let (s, llm) = match assistant_model(st) {
        Ok(v) => v,
        Err((_, e)) => return Ok(json!({ "ok": false, "error": e })),
    };
    if req.source.len() > max_file_bytes {
        return Err(ApiError::bad("the strategy in the editor is too large"));
    }
    let history = chat_history(req, s.max_request_chars)?;
    let prompts = match prompts_for(st, &s) {
        Ok(p) => p,
        Err(e) => return Ok(json!({ "ok": false, "error": e })),
    };
    let checker = FullCheck(st.checker.clone());
    let mut cfg = s.config(false, false);
    cfg.max_source_bytes = cfg.max_source_bytes.min(max_file_bytes);
    let ctx = Context { llm: &*llm, validator: &checker, stdlib: &st.stdlib, prompts: &prompts, on_text };
    Ok(match ezt_agent::chat::chat(&ctx, &StudioHost(st), history, &req.source, &cfg, on_tool) {
        Ok(o) => json!({
            "ok": true,
            "reply": o.reply,
            "source": o.source,
            "usage": { "turns": o.turns, "tool_calls": o.tool_calls, "input_tokens": o.input_tokens, "output_tokens": o.output_tokens },
        }),
        Err(e) => json!({ "ok": false, "error": e }),
    })
}

/// Chat as a stream of events: `delta` ({"text"}), `tool` ({"name","ok","summary","detail","source"?}),
/// then `done` ({"ok","reply","source","usage"} or {"ok":false,"error"}). Closing the connection stops it.
async fn ai_chat_stream(state: web::Data<AppState>, body: web::Json<ChatReq>) -> HttpResponse {
    let req = body.into_inner();
    let st = state.clone();
    let max_file_bytes = state.max_file_bytes();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<web::Bytes, std::convert::Infallible>>();
    actix_web::rt::spawn(async move {
        let (t1, t2) = (tx.clone(), tx.clone());
        let result = web::block(move || {
            let text = |t: &str| t1.send(Ok(sse("delta", &json!({ "text": t })))).is_ok();
            let tool = |e: &ezt_agent::chat::ToolEvent| {
                let mut v = json!({ "name": e.name, "ok": e.ok, "summary": e.summary, "detail": e.detail });
                if let Some(src) = e.source {
                    v["source"] = json!(src);
                }
                t2.send(Ok(sse("tool", &v))).is_ok()
            };
            run_chat(&st, &req, max_file_bytes, Some(&text), &tool)
        })
        .await;
        let last = match result {
            Ok(Ok(v)) => sse("done", &v),
            Ok(Err(e)) => sse("error", &json!({ "error": e.to_string() })),
            Err(e) => sse("error", &json!({ "error": e.to_string() })),
        };
        let _ = tx.send(Ok(last));
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|b| (b, rx)) });
    HttpResponse::Ok()
        .content_type("text/event-stream")
        .insert_header((header::CACHE_CONTROL, "no-cache"))
        .insert_header(("X-Accel-Buffering", "no"))
        .streaming(stream)
}

// ---- settings ----------------------------------------------------------------

fn settings_err(e: SettingsError) -> ApiError {
    match e {
        SettingsError::Invalid(m) => ApiError::bad(m),
        SettingsError::NotFound(m) => ApiError::not_found(m),
        SettingsError::Conflict(m) => ApiError::conflict(m),
        SettingsError::Forbidden(m) => ApiError::forbidden(m),
        SettingsError::Internal(m) => ApiError::internal(m),
    }
}

/// Settings writes need loopback, or the settings token when one is configured.
fn may_write(state: &AppState, req: &actix_web::HttpRequest) -> Result<(), ApiError> {
    let token = req.headers().get("X-Settings-Token").and_then(|v| v.to_str().ok());
    state.settings.check_write(token).map_err(settings_err)
}

#[derive(Deserialize, Default)]
struct SettingsBody {
    #[serde(default)]
    values: serde_json::Map<String, Value>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    /// For an edit: the new name of the connection.
    #[serde(default)]
    rename: Option<String>,
}

async fn settings_get(state: web::Data<AppState>) -> HttpResponse {
    HttpResponse::Ok().insert_header((header::CACHE_CONTROL, "no-store")).json(state.settings.view())
}

async fn settings_put(state: web::Data<AppState>, req: actix_web::HttpRequest, section: web::Path<String>, body: web::Json<SettingsBody>) -> ApiResult {
    may_write(&state, &req)?;
    let r = state.settings.update(&section, &body.values).map_err(settings_err)?;
    Ok(HttpResponse::Ok().json(r))
}

async fn settings_add(state: web::Data<AppState>, req: actix_web::HttpRequest, section: web::Path<String>, body: web::Json<SettingsBody>) -> ApiResult {
    may_write(&state, &req)?;
    let b = body.into_inner();
    let name = b.name.ok_or_else(|| ApiError::bad("the connection needs a name"))?;
    let kind = b.kind.ok_or_else(|| ApiError::bad("the connection needs a type"))?;
    let r = state.settings.add_connection(&section, name.trim(), &kind, &b.values).map_err(settings_err)?;
    Ok(HttpResponse::Ok().json(r))
}

async fn settings_edit(state: web::Data<AppState>, req: actix_web::HttpRequest, path: web::Path<(String, String)>, body: web::Json<SettingsBody>) -> ApiResult {
    may_write(&state, &req)?;
    let (section, name) = path.into_inner();
    let b = body.into_inner();
    let r = state.settings.update_connection(&section, &name, b.kind.as_deref(), b.rename.as_deref().map(str::trim), &b.values).map_err(settings_err)?;
    Ok(HttpResponse::Ok().json(r))
}

async fn settings_remove(state: web::Data<AppState>, req: actix_web::HttpRequest, path: web::Path<(String, String)>) -> ApiResult {
    may_write(&state, &req)?;
    let (section, name) = path.into_inner();
    let r = state.settings.remove_connection(&section, &name).map_err(settings_err)?;
    Ok(HttpResponse::Ok().json(r))
}

/// Every saved value as JSON, never a secret's value (see `Settings::export`).
async fn settings_export(state: web::Data<AppState>, req: actix_web::HttpRequest) -> ApiResult {
    // guarded like a change: the file names every connection and address
    may_write(&state, &req)?;
    Ok(HttpResponse::Ok().insert_header((header::CONTENT_DISPOSITION, "attachment; filename=\"eztrading-settings.json\"")).json(state.settings.export()))
}

async fn settings_import(state: web::Data<AppState>, req: actix_web::HttpRequest, body: web::Json<Value>) -> ApiResult {
    may_write(&state, &req)?;
    let settings = state.settings.clone();
    let doc = body.into_inner();
    let r = web::block(move || settings.import(&doc)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(settings_err)?;
    Ok(HttpResponse::Ok().json(r))
}

#[derive(Deserialize)]
struct SecretBody {
    value: String,
}

/// Saves a secret under an id. Write-only: no route ever returns its value.
async fn secret_put(state: web::Data<AppState>, req: actix_web::HttpRequest, id: web::Path<String>, body: web::Json<SecretBody>) -> ApiResult {
    may_write(&state, &req)?;
    let r = state.settings.set_secret(&id, &body.value).map_err(settings_err)?;
    Ok(HttpResponse::Ok().json(r))
}

async fn secret_remove(state: web::Data<AppState>, req: actix_web::HttpRequest, id: web::Path<String>) -> ApiResult {
    may_write(&state, &req)?;
    let r = state.settings.remove_secret(&id).map_err(settings_err)?;
    Ok(HttpResponse::Ok().json(r))
}

/// Tests values from the form before they are saved (a saved connection's secrets are used for
/// fields left empty, as long as its address did not change).
async fn settings_test(state: web::Data<AppState>, req: actix_web::HttpRequest, section: web::Path<String>, body: web::Json<SettingsBody>) -> ApiResult {
    // A test makes outbound requests with the stored secrets, so it is guarded like a write.
    may_write(&state, &req)?;
    let st = state.settings.clone();
    let b = body.into_inner();
    let r = web::block(move || st.test_candidate(&section, b.name.as_deref(), b.kind.as_deref().unwrap_or(""), &b.values))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(settings_err)?;
    Ok(HttpResponse::Ok().json(r))
}

async fn settings_test_saved(state: web::Data<AppState>, req: actix_web::HttpRequest, path: web::Path<(String, String)>) -> ApiResult {
    may_write(&state, &req)?;
    let st = state.settings.clone();
    let (section, name) = path.into_inner();
    let r = web::block(move || st.test(&section, Some(&name))).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(settings_err)?;
    Ok(HttpResponse::Ok().json(r))
}

// ---- live deployments -------------------------------------------------------

fn live_err(e: LiveError) -> ApiError {
    match e {
        LiveError::Invalid(m) => ApiError::bad(m),
        LiveError::NotFound => ApiError::not_found("no such deployment"),
        LiveError::Conflict(m) => ApiError::conflict(m),
        LiveError::Internal(m) => ApiError::internal(m),
    }
}

// ---- options view ------------------------------------------------------------
//
// Option chains and option positions, read-only: nothing here places an order.

/// Where chains can come from: the simulated account, every brokerage connection, and the
/// market-data providers that can give the underlying's price.
async fn options_sources(state: web::Data<AppState>) -> ApiResult {
    let brokers: Vec<Value> = state
        .live
        .brokers()
        .list()
        .into_iter()
        .map(|b| serde_json::to_value(&b).unwrap_or(Value::Null))
        .collect();
    Ok(HttpResponse::Ok().json(json!({
        "simulated": crate::options_view::SIMULATED,
        "brokers": brokers,
        "data_providers": state.live.data().list(),
    })))
}

async fn options_chain(state: web::Data<AppState>, body: web::Json<crate::options_view::ChainRequest>) -> ApiResult {
    let source = body.source.trim();
    if !source.is_empty() && source != crate::options_view::SIMULATED && !crate::brokers::valid_name(source) {
        return Err(ApiError::bad("invalid connection name"));
    }
    let (brokers, data, req) = (state.live.brokers().clone(), state.live.data().clone(), body.into_inner());
    let out = web::block(move || crate::options_view::chain(&brokers, &data, &req, unix_now())).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(out.map_err(ApiError::bad)?))
}

#[derive(Deserialize)]
struct OptionsPositionsQuery {
    #[serde(default)]
    source: Option<String>,
}

async fn options_positions(state: web::Data<AppState>, q: web::Query<OptionsPositionsQuery>) -> ApiResult {
    let source = q.into_inner().source.filter(|s| !s.trim().is_empty());
    if let Some(s) = source.as_deref().filter(|s| *s != crate::options_view::SIMULATED) {
        if !crate::brokers::valid_name(s) {
            return Err(ApiError::bad("invalid connection name"));
        }
    }
    let (live, brokers) = (state.live.clone(), state.live.brokers().clone());
    let out = web::block(move || crate::options_view::positions(&live, &brokers, source.as_deref(), unix_now())).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(out))
}

async fn live_list(state: web::Data<AppState>) -> ApiResult {
    Ok(HttpResponse::Ok().json(json!({
        "deployments": state.live.list(),
        "max_running": state.live.limits().max_running,
        "max_deployments": state.live.limits().max_deployments,
        "max_bars": state.live.limits().max_bars,
        "data_providers": state.live.data().list(),
        "kill_switch": state.live.brokers().kill_switch().is_tripped(),
        "paper_only": state.live.paper_only(),
        "simulated_costs": state.live.simulated_costs(),
    })))
}

// ---- paper runs ----------------------------------------------------------------

fn paper_store(state: &AppState) -> Result<Arc<crate::paper::PaperResults>, ApiError> {
    state.live.results().ok_or_else(|| ApiError::conflict("paper results are not available: Studio has no database open"))
}

/// Paper runs with their results so far, and what a new one can use: connections that pass the
/// sandbox check, providers with daily history, and the default strategy.
async fn paper_list(state: web::Data<AppState>) -> ApiResult {
    let live = state.live.clone();
    let store = state.live.results();
    let v = web::block(move || -> Result<Value, String> {
        let ids: std::collections::BTreeSet<String> = live.list().into_iter().map(|d| d.id).collect();
        let (runs, storage) = match &store {
            Some(s) => (s.summaries(&|id| ids.contains(id))?, Some(s.describe())),
            None => (vec![], None),
        };
        let connections: Vec<Value> = live
            .brokers()
            .list()
            .into_iter()
            .map(|b| {
                let check = live.brokers().spec(&b.name).and_then(|spec| crate::paper::check_sandbox(&spec));
                json!({ "name": b.name, "description": b.description, "ready": b.ready, "sandbox": check.is_ok(), "why": check.err() })
            })
            .collect();
        let providers: Vec<Value> = live
            .data()
            .list()
            .into_iter()
            .filter(|p| p.history && p.bar_sizes.iter().any(|s| s == "1day"))
            .map(|p| json!({ "name": p.name, "description": p.description, "ready": p.ready }))
            .collect();
        Ok(json!({
            "runs": runs,
            "storage": storage,
            "paper_only": live.paper_only(),
            "connections": connections,
            "providers": providers,
            "default_strategy": { "name": "trend_rider.sm", "source": TREND_RIDER },
        }))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(ApiError::internal)?;
    Ok(HttpResponse::Ok().json(v))
}

async fn paper_report(state: web::Data<AppState>, id: web::Path<String>) -> ApiResult {
    let store = paper_store(&state)?;
    let deployed = state.live.get(&id).is_ok();
    let id = id.into_inner();
    let r = web::block(move || store.report(&id, deployed)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::internal)?;
    match r {
        Some(r) => Ok(HttpResponse::Ok().json(r)),
        None => Err(ApiError::not_found("no such paper run")),
    }
}

/// Removes a run's saved results. A run whose deployment is still there must be deleted from the
/// Live view first, so results are never removed from under a running deployment.
async fn paper_delete(state: web::Data<AppState>, id: web::Path<String>) -> ApiResult {
    let store = paper_store(&state)?;
    if state.live.get(&id).is_ok() {
        return Err(ApiError::conflict("stop and delete the deployment in the Live view first; its results stay here until you delete them"));
    }
    let id = id.into_inner();
    let removed = web::block(move || store.delete(&id)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::internal)?;
    if !removed {
        return Err(ApiError::not_found("no such paper run"));
    }
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

// ---- the server cluster (srvman) -------------------------------------------

/// Who is asking. With sign-in on, anyone but the owner is limited to their own bots;
/// if their cluster user can't be found they get nothing, never everything.
async fn cluster_viewer(state: &web::Data<AppState>, req: &HttpRequest) -> Result<Viewer, ApiError> {
    let who = req.extensions().get::<crate::accounts::Who>().cloned();
    let Some(who) = who.filter(|w| !w.owner) else { return Ok(Viewer::Admin) };
    let c = state.cluster.clone();
    if !c.configured() {
        return Err(ApiError::bad("no server cluster is set up"));
    }
    web::block(move || c.account_user(&who.name))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map(Viewer::User)
        .map_err(|_| ApiError::conflict("the cluster can't be reached; ask the admin"))
}

/// Runs `f` on the cluster if the bot is the asker's.
async fn on_own_bot<T: Send + 'static>(state: &web::Data<AppState>, req: &HttpRequest, bot: u32, f: impl FnOnce(&crate::cluster::Cluster) -> Result<T, String> + Send + 'static) -> Result<T, ApiError> {
    let viewer = cluster_viewer(state, req).await?;
    let c = state.cluster.clone();
    web::block(move || {
        viewer.check_bot(&c, bot)?;
        f(&c).map_err(Refused::Cluster)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| match e {
        Refused::NoSuchBot => ApiError::not_found(format!("no bot {bot}")),
        Refused::Cluster(m) => ApiError::conflict(m),
    })
}

async fn cluster_status(state: web::Data<AppState>, req: HttpRequest) -> ApiResult {
    if !state.cluster.configured() {
        return Ok(HttpResponse::Ok().json(json!({ "configured": false })));
    }
    let viewer = match cluster_viewer(&state, &req).await {
        Ok(v) => v,
        Err(e) => return Ok(HttpResponse::Ok().json(json!({ "configured": true, "connected": false, "admin": false, "error": e.message }))),
    };
    let c = state.cluster.clone();
    let owner = req.extensions().get::<crate::accounts::Who>().filter(|w| w.owner).map(|w| w.name.clone());
    let v = web::block(move || {
        // The owner needs a cluster user too: without one, a new cluster has nobody to run a bot as.
        if let Some(name) = owner {
            if let Err(e) = c.account_user(&name) {
                eprintln!("no cluster user for `{name}`: {e}");
            }
        }
        c.status()
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(viewer.status(v)))
}

async fn cluster_deploy(state: web::Data<AppState>, req: HttpRequest, body: web::Json<crate::cluster::DeployRequest>) -> ApiResult {
    let mut request = cluster_viewer(&state, &req).await?.restrict(body.into_inner());
    request.choose_calendar(&session::Calendars::read(&state.settings)).map_err(ApiError::bad)?;
    let c = state.cluster.clone();
    let id = web::block(move || c.deploy(request)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "task": id })))
}

async fn cluster_tasks(state: web::Data<AppState>, req: HttpRequest) -> ApiResult {
    if !state.cluster.configured() {
        return Ok(HttpResponse::Ok().json(json!({ "tasks": [] })));
    }
    let viewer = cluster_viewer(&state, &req).await?;
    let tasks: Vec<_> = state.cluster.tasks().into_iter().filter(|t| viewer.may_see_task(t)).collect();
    Ok(HttpResponse::Ok().json(json!({ "tasks": tasks })))
}

async fn cluster_task(state: web::Data<AppState>, req: HttpRequest, id: web::Path<u64>) -> ApiResult {
    let viewer = cluster_viewer(&state, &req).await?;
    match state.cluster.task(*id).filter(|t| viewer.may_see_task(t)) {
        Some(t) => Ok(HttpResponse::Ok().json(t)),
        None => Err(ApiError::not_found("no such task")),
    }
}

async fn cluster_stop(state: web::Data<AppState>, req: HttpRequest, id: web::Path<u32>) -> ApiResult {
    let id = id.into_inner();
    on_own_bot(&state, &req, id, move |c| c.stop_bot(id)).await?;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct BotAiReq {
    /// `true`: stop the bot's AI calls (every call uses its fallback); `false`: allow them again.
    stopped: bool,
}

/// A bot's AI kill switch.
async fn cluster_bot_ai(state: web::Data<AppState>, req: HttpRequest, id: web::Path<u32>, body: web::Json<BotAiReq>) -> ApiResult {
    let (id, stopped) = (id.into_inner(), body.stopped);
    if !stopped && !cluster_viewer(&state, &req).await?.is_admin() {
        return Err(ApiError::forbidden("only the admin can allow AI calls: they use the admin's AI account"));
    }
    on_own_bot(&state, &req, id, move |c| c.set_bot_ai(id, stopped)).await?;
    Ok(HttpResponse::Ok().json(json!({ "ok": true, "ai_stopped": stopped })))
}

/// What a bot printed lately.
async fn cluster_bot_log(state: web::Data<AppState>, req: HttpRequest, id: web::Path<u32>) -> ApiResult {
    let id = id.into_inner();
    let lines = on_own_bot(&state, &req, id, move |c| c.bot_log(id)).await?;
    Ok(HttpResponse::Ok().json(json!({ "lines": lines })))
}

/// How the bots are doing: one line per recorded run, the viewer's own (all, for the admin).
async fn cluster_performance(state: web::Data<AppState>, req: HttpRequest) -> ApiResult {
    let viewer = cluster_viewer(&state, &req).await?;
    let c = state.cluster.clone();
    let all = web::block(move || c.perf_list()).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::conflict)?;
    Ok(HttpResponse::Ok().json(json!({ "runs": viewer.runs(all) })))
}

/// One bot's record in full: the account's value over time, trades, holdings and the numbers.
async fn cluster_performance_run(state: web::Data<AppState>, req: HttpRequest, id: web::Path<u32>, q: web::Query<std::collections::HashMap<String, String>>) -> ApiResult {
    let id = id.into_inner();
    let started = q.get("started").and_then(|s| s.parse::<i64>().ok());
    let viewer = cluster_viewer(&state, &req).await?;
    let c = state.cluster.clone();
    let found = web::block(move || c.perf_run(id, started)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::conflict)?;
    match found {
        Some(p) if viewer.owns_run(p.user_id) => {
            let stats = p.stats();
            Ok(HttpResponse::Ok().json(json!({ "run": p, "stats": stats })))
        }
        _ => Err(ApiError::not_found(format!("no record for bot {id}"))),
    }
}

// ---- brokerage connections -----------------------------------------------

async fn brokers_list(state: web::Data<AppState>) -> ApiResult {
    let brokers = state.live.brokers().clone();
    Ok(HttpResponse::Ok().json(json!({
        "brokers": brokers.list(),
        "kill_switch": brokers.kill_switch().is_tripped(),
        "allow_live": brokers.allow_live(),
        "storage": brokers.storage(),
    })))
}

/// The APIs a connection can use, each as the form a settings page offers for it:
/// paper and live environments (live marked as real money), credential fields
/// (secret ones masked; values are never returned), limits and capabilities.
async fn brokers_schema(state: web::Data<AppState>) -> ApiResult {
    let brokers = state.live.brokers().clone();
    let schema = web::block(move || brokers.settings_schema()).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(schema))
}

/// One connection as a settings page shows it: where each credential comes from, never its value.
async fn brokers_settings(state: web::Data<AppState>, name: web::Path<String>) -> ApiResult {
    let name = name.into_inner();
    if !crate::brokers::valid_name(&name) {
        return Err(ApiError::bad("invalid connection name"));
    }
    let v = state.live.brokers().settings(&name).map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(v))
}

/// Saves mappings and connections from JSON: one document, or a list of them (mappings
/// first, so an API and its accounts can come in one file). Each is checked; the reply
/// says what was saved and why anything was refused.
async fn brokers_import(state: web::Data<AppState>, body: web::Json<Value>) -> ApiResult {
    let brokers = state.live.brokers().clone();
    let docs = match body.into_inner() {
        Value::Array(a) => a,
        v => vec![v],
    };
    let report = web::block(move || brokers.import(&docs)).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(report))
}

/// A stored mapping, to show or edit (mappings hold no credentials).
async fn broker_mapping_get(state: web::Data<AppState>, api: web::Path<String>) -> ApiResult {
    let api = api.into_inner();
    if !crate::brokers::valid_name(&api) {
        return Err(ApiError::bad("invalid mapping name"));
    }
    let v = state.live.brokers().mapping_json(&api).map_err(ApiError::not_found)?;
    Ok(HttpResponse::Ok().json(v))
}

/// Adds or replaces a mapping; its `api` must be the name in the address.
async fn broker_mapping_put(state: web::Data<AppState>, api: web::Path<String>, body: web::Json<Value>) -> ApiResult {
    let (api, doc) = (api.into_inner(), body.into_inner());
    if doc.get("api").and_then(Value::as_str) != Some(api.as_str()) {
        return Err(ApiError::bad(format!("the mapping's `api` must be `{api}`")));
    }
    let brokers = state.live.brokers().clone();
    let name = web::block(move || brokers.save_mapping(&doc)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "saved": name })))
}

async fn broker_mapping_delete(state: web::Data<AppState>, api: web::Path<String>) -> ApiResult {
    if !crate::brokers::valid_name(&api) {
        return Err(ApiError::bad("invalid mapping name"));
    }
    let removed = state.live.brokers().delete_mapping(&api).map_err(ApiError::conflict)?;
    if !removed {
        return Err(ApiError::not_found(format!("there is no mapping named `{api}`")));
    }
    Ok(HttpResponse::Ok().json(json!({ "deleted": api.into_inner() })))
}

/// Adds or changes a connection (`{"type": <mapping>, "values": {...}}`, as in Settings; values
/// left out are kept). A `name` in the body must be the name in the address. A credential is its
/// value, saved encrypted and never sent back, or `{"env": NAME}`.
async fn broker_connection_put(state: web::Data<AppState>, name: web::Path<String>, body: web::Json<Value>) -> ApiResult {
    let (name, mut doc) = (name.into_inner(), body.into_inner());
    match doc.get("name") {
        None if doc.is_object() => doc["name"] = Value::String(name.clone()),
        Some(n) if n.as_str() == Some(name.as_str()) => {}
        _ => return Err(ApiError::bad(format!("the connection's `name` must be `{name}`"))),
    }
    let brokers = state.live.brokers().clone();
    let saved = web::block(move || brokers.save_connection(&doc)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "saved": saved })))
}

/// Removes a connection that no running deployment trades or reads quotes through.
async fn broker_connection_delete(state: web::Data<AppState>, name: web::Path<String>) -> ApiResult {
    let name = name.into_inner();
    let quotes = format!("quotes from {name} ");
    let in_use: Vec<String> = state.live.list().into_iter().filter(|d| !d.status.is_final() && (d.execution == name || d.feed.contains(&quotes))).map(|d| d.name).collect();
    if !in_use.is_empty() {
        return Err(ApiError::conflict(format!("`{name}` is used by {}: stop those deployments first", in_use.join(", "))));
    }
    let removed = state.live.brokers().delete_connection(&name).map_err(ApiError::bad)?;
    if !removed {
        return Err(ApiError::not_found(format!("there is no connection named `{name}`")));
    }
    Ok(HttpResponse::Ok().json(json!({ "deleted": name })))
}

/// Where a brokerage's sign-in page sends the browser back to.
const BROKER_SIGN_IN: &str = "/broker-sign-in";

/// Starts a browser sign-in for a connection to a brokerage that has one. Answers with the
/// brokerage's address to open.
async fn broker_sign_in(state: web::Data<AppState>, req: HttpRequest, name: web::Path<String>) -> ApiResult {
    may_write(&state, &req)?;
    let back = crate::auth::address_of(&req) + BROKER_SIGN_IN;
    let brokers = state.live.brokers().clone();
    let url = web::block(move || brokers.sign_in(&name, &back)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "open": url })))
}

/// The page the browser comes back to. Its address holds a one-time code, so it is not kept.
async fn broker_signed_in() -> HttpResponse {
    HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, "text/html; charset=utf-8"))
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .insert_header(("X-Content-Type-Options", "nosniff"))
        .insert_header(("X-Frame-Options", "DENY"))
        .insert_header(("Referrer-Policy", "no-referrer"))
        .body(BROKER_SIGN_IN_HTML)
}

/// Finishes it with what the browser came back with.
async fn broker_sign_in_finish(state: web::Data<AppState>, body: web::Json<crate::sign_in::Answer>) -> ApiResult {
    let brokers = state.live.brokers().clone();
    let name = web::block(move || brokers.finish_sign_in(&body)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "connection": name })))
}

#[derive(Deserialize)]
struct KillBody {
    on: bool,
}

/// Turns the global kill switch on (no deployment can buy) or off.
async fn brokers_kill(state: web::Data<AppState>, body: web::Json<KillBody>) -> ApiResult {
    let k = state.live.brokers().kill_switch();
    if body.on {
        k.trip();
    } else {
        k.reset();
    }
    Ok(HttpResponse::Ok().json(json!({ "kill_switch": k.is_tripped() })))
}

#[derive(Deserialize, Default)]
struct TestBody {
    #[serde(default)]
    symbol: Option<String>,
}

/// Read-only checks of a connection (account, positions, orders, optionally a quote).
async fn brokers_test(state: web::Data<AppState>, name: web::Path<String>, body: web::Json<TestBody>) -> ApiResult {
    let brokers = state.live.brokers().clone();
    let name = name.into_inner();
    if !crate::brokers::valid_name(&name) {
        return Err(ApiError::bad("invalid connection name"));
    }
    if let Some(sym) = body.symbol.as_deref().filter(|s| !s.is_empty()) {
        if !crate::feed::valid_symbol(sym) {
            return Err(ApiError::bad("invalid symbol"));
        }
    }
    let symbol = body.into_inner().symbol;
    let steps = web::block(move || brokers.test(&name, symbol.as_deref())).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(json!({ "ok": steps.iter().all(|s| s.ok), "steps": steps })))
}

// ---- notifications ---------------------------------------------------------

/// The account's channels (secret values are never sent back) and what can be added.
async fn notify_list(state: web::Data<AppState>) -> ApiResult {
    let n = state.live.notifier().clone();
    let channels = web::block(move || -> Result<Vec<Value>, String> {
        let mut out = vec![];
        for name in n.names()? {
            let Some(c) = n.channel(&name)? else { continue };
            let fields: Vec<Value> = c.fields.iter().map(|f| json!({ "name": f.name, "label": f.label, "help": f.help, "secret": f.secret, "value": c.values.get(&f.name), "set": f.secret && n.has_secret(&name, &c, &f.name) })).collect();
            out.push(json!({ "name": name, "title": c.title, "channel": c.channel, "enabled": c.enabled, "events": c.events, "max_per_hour": c.max_per_hour, "fields": fields, "last": n.last(&name) }));
        }
        Ok(out)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(ApiError::internal)?;
    let events: Vec<Value> = crate::notify::EVENTS.iter().map(|(id, label)| json!([id, label])).collect();
    Ok(HttpResponse::Ok().json(json!({ "channels": channels, "presets": crate::notify::presets_view(), "events": events })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotifyBody {
    /// Starts a new channel from a preset.
    preset: Option<String>,
    #[serde(default)]
    values: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    secrets: std::collections::BTreeMap<String, String>,
    events: Option<Vec<String>>,
    enabled: Option<bool>,
    max_per_hour: Option<u32>,
}

async fn notify_save(state: web::Data<AppState>, name: web::Path<String>, body: web::Json<NotifyBody>) -> ApiResult {
    let n = state.live.notifier().clone();
    let b = body.into_inner();
    web::block(move || -> Result<(), String> {
        let mut c = match &b.preset {
            Some(id) => crate::notify::preset(id).ok_or_else(|| format!("there is no preset `{id}`"))?,
            None => n.channel(&name)?.ok_or("there is no such channel")?,
        };
        c.values.extend(b.values);
        c.events = b.events.unwrap_or(c.events);
        c.enabled = b.enabled.unwrap_or(c.enabled);
        c.max_per_hour = b.max_per_hour.unwrap_or(c.max_per_hour);
        n.save(&name, &c, &b.secrets)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

async fn notify_delete(state: web::Data<AppState>, name: web::Path<String>) -> ApiResult {
    let n = state.live.notifier().clone();
    web::block(move || n.delete(&name)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

async fn notify_test(state: web::Data<AppState>, name: web::Path<String>) -> ApiResult {
    let n = state.live.notifier().clone();
    web::block(move || n.test(&name)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

// ---- market-data providers -------------------------------------------------
//
// Nothing is built in: providers are imported (JSON) or written here, and kept with their key
// settings in the platform database (key values encrypted with the master key). Key values are
// never sent back.

fn data_name(name: &str) -> Result<(), ApiError> {
    if ezt_data::spec::valid_name(name) { Ok(()) } else { Err(ApiError::bad("invalid provider name")) }
}

async fn data_list(state: web::Data<AppState>) -> ApiResult {
    let reg = state.live.data().clone();
    let settings = web::block(move || reg.settings_schema()).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(json!({ "providers": state.live.data().list(), "settings": settings })))
}

async fn data_schema() -> ApiResult {
    Ok(HttpResponse::Ok().json(ezt_data::Registry::schema()))
}

async fn data_get(state: web::Data<AppState>, name: web::Path<String>) -> ApiResult {
    data_name(&name)?;
    let spec = state.live.data().spec(&name).map_err(ApiError::not_found)?;
    Ok(HttpResponse::Ok().json(json!({ "mapping": spec, "info": state.live.data().info(&name) })))
}

/// Creates or replaces a provider. The body is the mapping; its `name` must match the path.
async fn data_save(state: web::Data<AppState>, name: web::Path<String>, body: web::Json<Value>) -> ApiResult {
    data_name(&name)?;
    let v = body.into_inner();
    if v.get("name").and_then(Value::as_str) != Some(name.as_str()) {
        return Err(ApiError::bad("the mapping's `name` must match the provider in the address"));
    }
    state.live.data().save(&v).map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(state.live.data().info(&name)))
}

/// Imports one mapping or a list of them (the request body). Every mapping is checked before any
/// is saved; one of the same name is replaced.
async fn data_import(state: web::Data<AppState>, body: web::Json<Value>) -> ApiResult {
    let text = body.into_inner().to_string();
    let reg = state.live.data().clone();
    let names = web::block(move || reg.import(&text)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "imported": names, "providers": state.live.data().list() })))
}

// ---- trading calendars filled from a provider ------------------------------------

/// What a calendar can be filled from, and the refreshes that did not work.
async fn calendars_get(state: web::Data<AppState>) -> ApiResult {
    let v = web::block(move || calendar_fill::overview(&state)).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(v))
}

async fn calendars_fill(state: web::Data<AppState>, req: HttpRequest, body: web::Json<calendar_fill::Fill>) -> ApiResult {
    may_write(&state, &req)?;
    let done = web::block(move || calendar_fill::fill(&state, &body, calendar_fill::now())).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(done.map_err(settings_err)?))
}

async fn calendars_refresh(state: web::Data<AppState>, req: HttpRequest, name: web::Path<String>) -> ApiResult {
    may_write(&state, &req)?;
    let done = web::block(move || calendar_fill::refresh(&state, &name, calendar_fill::now())).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(done.map_err(settings_err)?))
}

async fn data_remove(state: web::Data<AppState>, name: web::Path<String>) -> ApiResult {
    data_name(&name)?;
    state.live.data().remove(&name).map_err(ApiError::not_found)?;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

/// Where a key comes from: `{"value": "..."}` (saved here), `{"env": "VAR"}` (an environment
/// variable of this server) or `{"file": "/path"}` (a file on this server).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyBody {
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    env: Option<String>,
    #[serde(default)]
    file: Option<String>,
}

async fn data_set_key(state: web::Data<AppState>, path: web::Path<(String, String)>, body: web::Json<KeyBody>) -> ApiResult {
    let (name, key) = path.into_inner();
    data_name(&name)?;
    let source = match body.into_inner() {
        KeyBody { value: Some(v), env: None, file: None } => ezt_data::KeySource::Store(v),
        KeyBody { value: None, env: Some(e), file: None } => ezt_data::KeySource::Env(e),
        KeyBody { value: None, env: None, file: Some(f) } => ezt_data::KeySource::File(f),
        _ => return Err(ApiError::bad("give one of `value`, `env` or `file`")),
    };
    let (reg, provider) = (state.live.data().clone(), name.clone());
    web::block(move || reg.set_key_source(&provider, &key, &source)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(state.live.data().info(&name)))
}

async fn data_clear_key(state: web::Data<AppState>, path: web::Path<(String, String)>) -> ApiResult {
    let (name, key) = path.into_inner();
    data_name(&name)?;
    state.live.data().clear_key(&name, Some(&key)).map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(state.live.data().info(&name)))
}

/// Asks the provider for a quote (or its latest bars) for one symbol.
async fn data_test(state: web::Data<AppState>, name: web::Path<String>, body: web::Json<TestBody>) -> ApiResult {
    let name = name.into_inner();
    data_name(&name)?;
    let symbol = body.into_inner().symbol.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).ok_or_else(|| ApiError::bad("give a `symbol` to test with"))?;
    if !crate::feed::valid_symbol(&symbol) {
        return Err(ApiError::bad("invalid symbol"));
    }
    let reg = state.live.data().clone();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let r = web::block(move || reg.test(&name, &symbol, now)).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(r))
}

/// The providers the cluster keeps for whoever is signed in (the admin's, or their own and the
/// ones the admin shared). The body is one [`ezt_data::remote::ProviderOp`].
async fn cluster_data(state: web::Data<AppState>, req: HttpRequest, body: web::Json<Value>) -> ApiResult {
    // Not the parser's message: it can quote the body, which may hold a key.
    let op: ezt_data::remote::ProviderOp = serde_json::from_value(body.into_inner()).map_err(|_| ApiError::bad("not a data provider operation"))?;
    let owner = match cluster_viewer(&state, &req).await? {
        Viewer::Admin => 0,
        Viewer::User(id) => id,
    };
    let c = state.cluster.clone();
    let r = web::block(move || c.providers(owner, &op)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(r))
}

// ---- AI connections ------------------------------------------------------------

async fn inference_schema(state: web::Data<AppState>) -> ApiResult {
    Ok(HttpResponse::Ok().json(state.live.inference().schema()))
}

async fn inference_providers(state: web::Data<AppState>) -> ApiResult {
    let (providers, errors) = state.live.inference().providers();
    let list: Vec<Value> = providers
        .values()
        .map(|p| json!({ "name": p.name, "description": p.description, "base_url": p.base_url, "key_env": p.key.env, "key_required": p.key.required, "fields": p.field_forms() }))
        .collect();
    Ok(HttpResponse::Ok().json(json!({ "providers": list, "errors": errors })))
}

async fn inference_provider_get(state: web::Data<AppState>, name: web::Path<String>) -> ApiResult {
    let reg = state.live.inference().clone();
    let name = name.into_inner();
    let mapping = web::block(move || reg.provider_record(&name)).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(json!({ "mapping": mapping.ok_or_else(|| ApiError::not_found("no such provider mapping"))? })))
}

/// Adds or replaces a provider mapping (the mapping's JSON is the body).
async fn inference_provider_save(state: web::Data<AppState>, req: HttpRequest, name: web::Path<String>, body: web::Json<Value>) -> ApiResult {
    may_write(&state, &req)?;
    let name = name.into_inner();
    let mapping = body.into_inner();
    if mapping.get("name").and_then(Value::as_str) != Some(name.as_str()) {
        return Err(ApiError::bad("the mapping's name must match the address"));
    }
    let reg = state.live.inference().clone();
    let spec = web::block(move || reg.save_provider(&mapping)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "provider": { "name": spec.name, "description": spec.description, "base_url": spec.base_url } })))
}

async fn inference_provider_delete(state: web::Data<AppState>, req: HttpRequest, name: web::Path<String>) -> ApiResult {
    may_write(&state, &req)?;
    let name = name.into_inner();
    let reg = state.live.inference().clone();
    if reg.provider_record(&name).is_none() {
        return Err(ApiError::not_found("no such provider mapping"));
    }
    web::block(move || reg.delete_provider(&name)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "deleted": true })))
}

/// The AI records as the database's configuration file, keys by name only.
async fn inference_export(state: web::Data<AppState>) -> ApiResult {
    let reg = state.live.inference().clone();
    let file = web::block(move || reg.export()).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::internal)?;
    Ok(HttpResponse::Ok().json(file))
}

/// Imports provider mappings and connections from JSON (see
/// `Registry::import`): the database's configuration file or bare records.
async fn inference_import(state: web::Data<AppState>, req: HttpRequest, body: web::Json<Value>) -> ApiResult {
    may_write(&state, &req)?;
    let reg = state.live.inference().clone();
    let doc = body.into_inner();
    let got = web::block(move || reg.import(&doc)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "imported": got })))
}

async fn inference_list(state: web::Data<AppState>) -> ApiResult {
    let reg = state.live.inference().clone();
    let list: Vec<Value> = reg.connections().iter().map(|c| reg.view(c)).collect();
    Ok(HttpResponse::Ok().json(json!({ "connections": list, "storage": reg.storage() })))
}

#[derive(Deserialize)]
struct SaveConnection {
    #[serde(flatten)]
    connection: ezt_inference::ConnectionConfig,
    /// Write-only: stored in the workspace's secrets folder, never returned.
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    clear_key: bool,
}

async fn inference_save(state: web::Data<AppState>, req: HttpRequest, name: web::Path<String>, body: web::Json<SaveConnection>) -> ApiResult {
    may_write(&state, &req)?;
    let name = name.into_inner();
    let body = body.into_inner();
    if body.connection.name != name {
        return Err(ApiError::bad("the connection's name must match the address"));
    }
    let key = body.api_key.filter(|k| !k.trim().is_empty());
    if key.as_ref().is_some_and(|k| k.len() > 4096 || k.chars().any(char::is_control)) {
        return Err(ApiError::bad("the API key is not valid"));
    }
    let reg = state.live.inference().clone();
    let c = body.connection;
    let clear = body.clear_key;
    let view = web::block(move || reg.save(&c, key.as_deref(), clear).map(|()| reg.view(&c))).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "connection": view })))
}

async fn inference_delete(state: web::Data<AppState>, req: HttpRequest, name: web::Path<String>) -> ApiResult {
    may_write(&state, &req)?;
    let name = name.into_inner();
    let reg = state.live.inference().clone();
    if reg.get(&name).filter(|c| c.name == name).is_none() {
        return Err(ApiError::not_found("no such AI connection"));
    }
    web::block(move || reg.delete(&name)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(ApiError::bad)?;
    Ok(HttpResponse::Ok().json(json!({ "deleted": true })))
}

#[derive(Deserialize, Default)]
struct InferenceTest {
    #[serde(default)]
    prompt: Option<String>,
}

/// Sends one short question through the connection (it counts toward its limits).
async fn inference_test(state: web::Data<AppState>, req: HttpRequest, name: web::Path<String>, body: web::Json<InferenceTest>) -> ApiResult {
    // A test sends the saved key out, so it is guarded like a change.
    may_write(&state, &req)?;
    let name = name.into_inner();
    let reg = state.live.inference().clone();
    if reg.get(&name).filter(|c| c.name == name).is_none() {
        return Err(ApiError::not_found("no such AI connection"));
    }
    let prompt = body.into_inner().prompt.filter(|p| !p.trim().is_empty()).unwrap_or_else(|| "Reply with the single word OK.".into());
    if prompt.chars().count() > 2000 {
        return Err(ApiError::bad("the test prompt is too long"));
    }
    let started = std::time::Instant::now();
    let r = web::block(move || reg.complete(&name, &ezt_inference::Prompt { system: String::new(), prompt })).await.map_err(|e| ApiError::internal(e.to_string()))?;
    let ms = started.elapsed().as_millis() as u64;
    Ok(HttpResponse::Ok().json(match r {
        Ok(a) => json!({ "ok": true, "text": a.text.chars().take(500).collect::<String>(), "input_tokens": a.input_tokens, "output_tokens": a.output_tokens, "ms": ms }),
        Err(e) => json!({ "ok": false, "error": e.to_string(), "ms": ms }),
    }))
}

#[derive(Deserialize)]
struct TryConnection {
    #[serde(flatten)]
    connection: ezt_inference::ConnectionConfig,
    /// A key to try instead of the saved one; never stored.
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
}

/// Asks one short question with values that may not be saved yet (the Test button of
/// the connection form). A saved key is only used if the values still talk to the host it
/// was saved for. Not counted toward the connection's limits.
async fn inference_try(state: web::Data<AppState>, req: HttpRequest, body: web::Json<TryConnection>) -> ApiResult {
    may_write(&state, &req)?;
    let body = body.into_inner();
    let key = body.api_key.filter(|k| !k.trim().is_empty());
    if key.as_ref().is_some_and(|k| k.len() > 4096 || k.chars().any(char::is_control)) {
        return Err(ApiError::bad("the API key is not valid"));
    }
    let prompt = body.prompt.filter(|p| !p.trim().is_empty()).unwrap_or_else(|| "Reply with the single word OK.".into());
    if prompt.chars().count() > 2000 {
        return Err(ApiError::bad("the test prompt is too long"));
    }
    let reg = state.live.inference().clone();
    let c = body.connection;
    let started = std::time::Instant::now();
    let r = web::block(move || reg.try_config(&c, key.as_deref(), &ezt_inference::Prompt { system: String::new(), prompt })).await.map_err(|e| ApiError::internal(e.to_string()))?;
    let ms = started.elapsed().as_millis() as u64;
    Ok(HttpResponse::Ok().json(match r {
        Ok(a) => json!({ "ok": true, "text": a.text.chars().take(500).collect::<String>(), "input_tokens": a.input_tokens, "output_tokens": a.output_tokens, "ms": ms }),
        Err(e) => json!({ "ok": false, "error": e.to_string(), "ms": ms }),
    }))
}

/// Kill switch on, every brokerage deployment paused, working orders cancelled.
async fn live_emergency(state: web::Data<AppState>) -> ApiResult {
    let manager = state.live.clone();
    let paused = web::block(move || manager.emergency_stop()).await.map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(HttpResponse::Ok().json(json!({ "kill_switch": true, "paused": paused })))
}

async fn live_deploy(state: web::Data<AppState>, body: web::Json<DeployRequest>) -> ApiResult {
    let manager = state.live.clone();
    let req = body.into_inner();
    let summary = web::block(move || manager.deploy(req)).await.map_err(|e| ApiError::internal(e.to_string()))?.map_err(live_err)?;
    Ok(HttpResponse::Ok().json(summary))
}

async fn live_detail(state: web::Data<AppState>, id: web::Path<String>, cursor: web::Query<Cursor>) -> ApiResult {
    let dep = state.live.get(&id).map_err(live_err)?;
    Ok(HttpResponse::Ok().json(dep.detail(&cursor)))
}

async fn live_source(state: web::Data<AppState>, id: web::Path<String>) -> ApiResult {
    let (source, file, machine) = state.live.get(&id).map_err(live_err)?.source();
    Ok(HttpResponse::Ok().json(json!({ "source": source, "strategy_file": file, "machine": machine })))
}

#[derive(Deserialize, Default)]
struct ActionBody {
    /// For `stop`: close open positions first.
    #[serde(default)]
    flatten: bool,
}

async fn live_action(state: web::Data<AppState>, path: web::Path<(String, String)>, body: web::Json<ActionBody>) -> ApiResult {
    let (id, action) = path.into_inner();
    if !["pause", "resume", "stop", "flatten", "cancel-orders"].contains(&action.as_str()) {
        return Err(ApiError::not_found(format!("unknown action `{action}`")));
    }
    let manager = state.live.clone();
    let flatten = body.flatten;
    // Flatten, stop and cancel talk to the brokerage with blocking HTTP, which must not run on the async workers.
    let r = web::block(move || -> Result<live::Summary, LiveError> {
        match action.as_str() {
            "pause" => manager.get(&id)?.pause()?,
            "resume" => {
                manager.resume(&id)?;
            }
            "stop" => manager.get(&id)?.stop(flatten)?,
            "flatten" => manager.get(&id)?.flatten()?,
            "cancel-orders" => {
                manager.get(&id)?.cancel_orders()?;
            }
            other => return Err(LiveError::Invalid(format!("unknown action `{other}`"))),
        }
        Ok(manager.get(&id)?.summary())
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(live_err)?;
    Ok(HttpResponse::Ok().json(r))
}

fn double_option<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<f64>>, D::Error> {
    Ok(Some(Option::<f64>::deserialize(d)?))
}

/// A missing field leaves the limit unchanged; `null` removes it.
#[derive(Deserialize)]
struct LimitsBody {
    #[serde(default, deserialize_with = "double_option")]
    max_drawdown_pct: Option<Option<f64>>,
    #[serde(default, deserialize_with = "double_option")]
    max_position_value: Option<Option<f64>>,
}

async fn live_limits(state: web::Data<AppState>, id: web::Path<String>, body: web::Json<LimitsBody>) -> ApiResult {
    let dep = state.live.get(&id).map_err(live_err)?;
    dep.set_limits(body.max_drawdown_pct, body.max_position_value).map_err(live_err)?;
    Ok(HttpResponse::Ok().json(dep.summary()))
}

async fn live_delete(state: web::Data<AppState>, id: web::Path<String>) -> ApiResult {
    state.live.delete(&id).map_err(live_err)?;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

// ---- workspace seeding ----------------------------------------------------

/// Creates the workspace and fills it with the examples when it is new or empty.
pub fn prepare_workspace(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let has_strategies = std::fs::read_dir(dir)?.flatten().any(|e| e.file_name().to_string_lossy().ends_with(".sm"));
    if !has_strategies && std::fs::read_dir(dir)?.flatten().all(|e| [".studio", ".live", ".secrets", ".runs"].iter().any(|n| e.file_name() == *n)) {
        for (name, content) in [
            ("threshold.sm", include_str!("../../../examples/threshold.sm")),
            ("threshold.test.json", include_str!("../../../examples/threshold.test.json")),
            ("momentum.sm", include_str!("../../../examples/momentum.sm")),
            ("momentum.test.json", include_str!("../../../examples/momentum.test.json")),
            ("bracket.sm", include_str!("../../../examples/bracket.sm")),
            ("bracket.test.json", include_str!("../../../examples/bracket.test.json")),
            ("options.sm", include_str!("../../../examples/options.sm")),
            ("options.test.json", include_str!("../../../examples/options.test.json")),
        ] {
            std::fs::write(dir.join(name), content)?;
        }
    }
    // No brokerage setups and no market-data providers are installed: the user imports or adds them in Settings.
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use actix_web::{http::StatusCode, test as atest, App};
    use ezt_agent::llm::{ChatReply, ChatRequest, Stop};
    use ezt_inference::AiError;
    use std::sync::Mutex;

    /// Replays canned model replies and keeps the system prompts it was sent.
    struct Script {
        replies: Mutex<Vec<ChatReply>>,
        seen: Mutex<Vec<String>>,
    }
    impl Llm for Script {
        fn chat(&self, req: &ChatRequest) -> Result<ChatReply, AiError> {
            self.seen.lock().unwrap().push(req.system.to_owned());
            self.replies.lock().unwrap().pop().ok_or_else(|| AiError::Provider("script exhausted".into()))
        }
        fn describe(&self) -> String {
            "test-model".into()
        }
    }

    fn says(text: &str) -> ChatReply {
        ChatReply { text: text.into(), calls: vec![], stop: Stop::Done, input_tokens: 3, output_tokens: 4, raw: None }
    }

    /// Sets up an AI connection named `ai` (on the example OpenAI-style mapping) that answers from `replies`.
    fn connect_script(st: &web::Data<AppState>, replies: Vec<ChatReply>) -> Arc<Script> {
        let reg = st.live.inference();
        reg.import(&serde_json::from_str(include_str!("../../../examples/inference-providers/openai-chat.json")).unwrap()).unwrap();
        let c: ezt_inference::ConnectionConfig = serde_json::from_value(json!({"name": "ai", "provider": "openai-chat", "model": "some-model"})).unwrap();
        reg.save(&c, None, false).unwrap();
        let script = Arc::new(Script { replies: Mutex::new(replies), seen: Mutex::new(vec![]) });
        reg.fake_chat("ai", script.clone());
        script
    }

    /// The assistant is told about a misspelt field that the compiler lets through.
    #[cfg(unix)]
    #[test]
    fn the_assistants_check_adds_the_analysis_to_the_compiler() {
        let libs = tempfile::tempdir().unwrap();
        let accepts_all = FullCheck(Arc::new(Checker::new(PathBuf::from("true"), libs.path().to_path_buf())));
        let src = |field: &str| format!("machine M {{ param sym: Symbol; init {{ launch (p, A); }} process p {{\n state A: goto A on Tickers[sym].{field} > 1; }} }}");
        assert!(accepts_all.check(&src("close")).ok);
        let r = accepts_all.check(&src("clsoe"));
        assert!(!r.ok && r.render().contains("line 2:") && r.render().contains("did you mean `close`?"), "{r:?}");
    }

    fn test_settings() -> Arc<Settings> {
        let s = Settings::in_memory(Arc::new(|_| None));
        config::register(&s);
        s
    }

    pub(crate) fn state(dir: &std::path::Path) -> web::Data<AppState> {
        prepare_workspace(dir).unwrap();
        // The compiler binary is not needed by these tests (compile is exercised in the CLI tests).
        let checker = Arc::new(Checker::new(PathBuf::from("/nonexistent/compile"), PathBuf::from("/nonexistent/libs")));
        // Brokerage connections are a section of the same settings, as in `main`.
        let settings = test_settings();
        let mappings = Arc::new(crate::config_store::FileConfig::in_workspace(dir));
        let brokers = crate::brokers::Brokers::new(mappings, settings.clone(), false, Arc::new(|_| None));
        let st = web::Data::new(AppState {
            dir: dir.to_path_buf(),
            checker,
            stdlib: String::new(),
            allowed_hosts: vec!["studio.example".into()],
            live: test_manager(dir, brokers),
            cluster: crate::cluster::Cluster::new(None),
            settings,
            ai_db: None,
            calendars: Default::default(),
        });
        config::wire(&st.settings, st.live.clone(), st.cluster.clone());
        st
    }

    /// A manager whose providers are kept in an in-memory database with a test master key.
    fn test_manager(dir: &std::path::Path, brokers: crate::brokers::Brokers) -> Arc<live::Manager> {
        let (data, _) = crate::data_store::for_tests();
        live::Manager::open_full(dir, Arc::new(brokers), Arc::new(ezt_inference::Registry::from_process_env(dir)), Default::default(), Arc::new(data)).unwrap()
    }

    macro_rules! app {
        ($state:expr) => {
            atest::init_service(App::new().configure(|c| configure(c, $state.clone()))).await
        };
    }

    fn get(uri: &str) -> atest::TestRequest {
        atest::TestRequest::get().uri(uri).insert_header((header::HOST, "localhost:8787"))
    }

    fn post(uri: &str, body: Value) -> atest::TestRequest {
        atest::TestRequest::post().uri(uri).insert_header((header::HOST, "127.0.0.1:8787")).set_json(body)
    }

    fn put_doc(uri: &str, body: Value) -> atest::TestRequest {
        atest::TestRequest::put().uri(uri).insert_header((header::HOST, "127.0.0.1:8787")).set_json(body)
    }

    fn delete_at(uri: &str) -> atest::TestRequest {
        atest::TestRequest::delete().uri(uri).insert_header((header::HOST, "127.0.0.1:8787"))
    }

    #[test]
    fn host_allow_list() {
        let allowed = vec!["studio.example".to_string()];
        for ok in ["localhost", "localhost:8787", "127.0.0.1:1", "[::1]:8787", "LOCALHOST", "studio.example:443"] {
            assert!(host_allowed(Some(ok), &allowed), "{ok}");
        }
        for bad in ["evil.com", "evil.com:8787", "127.0.0.1.evil.com", "localhost.evil.com", ""] {
            assert!(!host_allowed(Some(bad), &allowed), "{bad}");
        }
        assert!(!host_allowed(None, &allowed));
    }

    #[test]
    fn file_names_are_restricted() {
        for ok in ["a.sm", "my-strategy_2.sm", "x.test.json"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", ".hidden.sm", "../x.sm", "a/b.sm", "a\\b.sm", "x.txt", "x.sm.exe", "a..sm", &"a".repeat(70)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[actix_web::test]
    async fn serves_the_ui_and_rejects_foreign_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let r = atest::call_service(&app, get("/").to_request()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let r = atest::call_service(&app, atest::TestRequest::get().uri("/").insert_header((header::HOST, "evil.com")).to_request()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = atest::call_service(&app, atest::TestRequest::get().uri("/api/files").insert_header((header::HOST, "studio.example")).to_request()).await;
        assert_eq!(r.status(), StatusCode::OK);
    }

    fn put(uri: &str, body: Value) -> atest::TestRequest {
        atest::TestRequest::put().uri(uri).insert_header((header::HOST, "127.0.0.1:8787")).set_json(body)
    }

    #[actix_web::test]
    async fn settings_change_limits_and_never_return_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        st.settings.set_write_policy(true, None);
        let app = app!(st);
        let v: Value = atest::call_and_read_body_json(&app, get("/api/settings").to_request()).await;
        assert_eq!(v["editable"], true);
        assert!(v["schema"].as_array().unwrap().iter().any(|s| s["id"] == "limits"));

        let r = atest::call_service(&app, put("/api/settings/limits", json!({"values": {"max_running": 3, "max_file_kib": 1}})).to_request()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let l: Value = atest::call_and_read_body_json(&app, get("/api/live").to_request()).await;
        assert_eq!(l["max_running"], 3);
        // The file limit applies at once.
        let big = "x".repeat(2000);
        let r = atest::call_service(&app, put("/api/files/big.sm", json!({"content": big})).to_request()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);

        let r = atest::call_service(&app, put("/api/settings/limits", json!({"values": {"max_running": 0}})).to_request()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "out of range");
        let r = atest::call_service(&app, put("/api/settings/nope", json!({"values": {}})).to_request()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);

        // A section with a secret (the AI assistant's keys live with its AI connections now).
        st.settings.register(crate::settings::Section::single("demo", "Demo", vec![crate::settings::Field::secret("api_key", "Key")]));
        let r = atest::call_service(&app, put("/api/settings/demo", json!({"values": {"api_key": "sk-very-secret"}})).to_request()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let body = atest::read_body(atest::call_service(&app, get("/api/settings").to_request()).await).await;
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("sk-very-secret"));
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["sections"]["demo"]["values"]["api_key"]["set"], true);

        // saved secrets: write-only, listed by id
        let r = atest::call_service(&app, put("/api/settings/saved-secrets/broker-token", json!({"value": "tok-very-secret"})).to_request()).await;
        assert_eq!(r.status(), StatusCode::OK);
        let r = atest::call_service(&app, put("/api/settings/saved-secrets/bad%20id", json!({"value": "x"})).to_request()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let body = atest::read_body(atest::call_service(&app, get("/api/settings").to_request()).await).await;
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("broker-token") && !text.contains("tok-very-secret"));
        let r = atest::call_service(&app, atest::TestRequest::delete().uri("/api/settings/saved-secrets/broker-token").insert_header((header::HOST, "127.0.0.1:8787")).to_request()).await;
        assert_eq!(r.status(), StatusCode::OK);

        // export leaves secret values out; import merges and checks every value
        let ex = atest::TestRequest::get().uri("/api/settings/export").insert_header((header::HOST, "127.0.0.1:8787")).to_request();
        let doc: Value = atest::call_and_read_body_json(&app, ex).await;
        assert_eq!(doc["sections"]["limits"]["values"]["max_running"], 3);
        assert!(!doc.to_string().contains("sk-very-secret"));
        let imp = |body: Value| atest::TestRequest::post().uri("/api/settings/import").insert_header((header::HOST, "127.0.0.1:8787")).set_json(body).to_request();
        let r = atest::call_service(&app, imp(json!({"sections": {"limits": {"values": {"max_running": 4}}}}))).await;
        assert_eq!(r.status(), StatusCode::OK);
        let r = atest::call_service(&app, imp(json!({"sections": {"limits": {"values": {"max_running": -1}}}}))).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let v: Value = atest::call_and_read_body_json(&app, get("/api/settings").to_request()).await;
        assert_eq!(v["sections"]["limits"]["values"]["max_running"]["value"], 4);
    }

    #[actix_web::test]
    async fn settings_writes_need_loopback_or_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        st.settings.set_write_policy(false, None);
        let app = app!(st);
        let change = || put("/api/settings/limits", json!({"values": {"max_running": 2}}));
        assert_eq!(atest::call_service(&app, change().to_request()).await.status(), StatusCode::FORBIDDEN);
        let v: Value = atest::call_and_read_body_json(&app, get("/api/settings").to_request()).await;
        assert_eq!(v["editable"], false);

        st.settings.set_write_policy(false, Some("s3cret-token".into()));
        assert_eq!(atest::call_service(&app, change().to_request()).await.status(), StatusCode::FORBIDDEN);
        let wrong = change().insert_header(("X-Settings-Token", "nope")).to_request();
        assert_eq!(atest::call_service(&app, wrong).await.status(), StatusCode::FORBIDDEN);
        let right = change().insert_header(("X-Settings-Token", "s3cret-token")).to_request();
        assert_eq!(atest::call_service(&app, right).await.status(), StatusCode::OK);
        // Tests send the stored secrets out, so they are guarded too.
        st.settings.set_write_policy(false, None);
        let t = atest::call_service(&app, post("/api/settings/cluster/test", json!({"values": {}})).to_request()).await;
        assert_eq!(t.status(), StatusCode::FORBIDDEN);
    }

    /// A stand-in for Twelve Data's `/time_series`: daily weekday bars of 2026, newest first,
    /// close 100 + day of the year. Counts the requests it answers.
    fn fake_daily_history() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = count.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                let _ = r.read_line(&mut line);
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).is_err() || h.trim().is_empty() {
                        break;
                    }
                }
                let target = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let decode = |t: &str| {
                    let b = t.replace('+', " ").into_bytes();
                    let mut out = vec![];
                    let mut i = 0;
                    while i < b.len() {
                        if b[i] == b'%' && i + 2 < b.len() {
                            out.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap(), 16).unwrap());
                            i += 3;
                        } else {
                            out.push(b[i]);
                            i += 1;
                        }
                    }
                    String::from_utf8(out).unwrap()
                };
                let q: BTreeMap<String, String> = target.split_once('?').map(|(_, q)| q.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (decode(k), decode(v))).collect()).unwrap_or_default();
                let body = if q.get("apikey").map(String::as_str) != Some("td-test-key-1234") {
                    json!({"code": 401, "message": "apikey is incorrect", "status": "error"})
                } else if q.get("symbol").map(String::as_str) == Some("BAD") {
                    json!({"code": 400, "message": "symbol BAD not found", "status": "error"})
                } else {
                    n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let at = |k: &str| ezt_data::time::parse(&json!(q[k]), Some("%Y-%m-%d %H:%M:%S"), ezt_data::time::Tz::UTC).unwrap();
                    let (lo, hi) = (at("start_date"), at("end_date"));
                    let jan1 = 1_767_225_600;
                    let v: Vec<Value> = (0..365i64)
                        .map(|d| jan1 + d * 86_400)
                        .filter(|t| !matches!((t / 86_400).rem_euclid(7), 2 | 3) && *t >= lo && *t <= hi)
                        .rev()
                        .map(|t| {
                            let c = 100 + (t - jan1) / 86_400;
                            json!({"datetime": market::iso_timestamp(t)[..10].to_owned(), "open": c.to_string(), "high": (c + 1).to_string(), "low": (c - 1).to_string(), "close": c.to_string(), "volume": "500"})
                        })
                        .collect();
                    if v.is_empty() {
                        json!({"code": 400, "message": "No data is available on the specified dates.", "status": "error"})
                    } else {
                        json!({"meta": {"symbol": q["symbol"], "exchange": "NASDAQ"}, "values": v, "status": "ok"})
                    }
                };
                let body = body.to_string();
                let mut s = s;
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        (url, count)
    }

    #[actix_web::test]
    async fn backtests_load_history_from_a_data_provider_and_reuse_it() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let src = include_str!("../../../examples/threshold.sm");
        let provider = |extra: Value| {
            let mut d = json!({"kind": "provider", "provider": "twelvedata", "symbol": "AAPL", "bar_size": "1day"});
            d.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            json!({"source": src, "data": d, "bar_seconds": 60})
        };
        // Nothing is built in.
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", provider(json!({"start": "2026-03-02"}))).to_request()).await;
        assert_eq!(r["ok"], false);
        assert!(r["error"]["message"].as_str().unwrap().contains("no data provider called `twelvedata`"), "{r}");

        // The user imports the example mapping, points it at the stand-in and saves a key.
        let (url, count) = fake_daily_history();
        let reg = st.live.data().clone();
        let file = format!("{}/../../examples/data-providers/twelvedata.json", env!("CARGO_MANIFEST_DIR"));
        let mut m = web::block({
            let reg = reg.clone();
            move || {
                reg.import_file(std::path::Path::new(&file)).unwrap();
                reg.export("twelvedata").unwrap()
            }
        })
        .await
        .unwrap();
        m["base_url"] = json!(url);
        web::block({
            let reg = reg.clone();
            move || {
                reg.save(&m).unwrap();
                reg.set_key("twelvedata", "TWELVEDATA_API_KEY", "td-test-key-1234").unwrap();
            }
        })
        .await
        .unwrap();

        let range = json!({"start": "2026-03-02", "end": "2026-03-27"});
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", provider(range.clone())).to_request()).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["backtest"]["stats"]["bars"], 20, "four weeks of weekdays, the whole last day included");
        assert_eq!(r["data"]["first"], "2026-03-02T00:00:00Z");
        assert_eq!(r["data"]["last"], "2026-03-27T00:00:00Z");
        assert_eq!((r["data"]["fetched"].as_u64(), r["data"]["from_cache"].as_u64()), (Some(20), Some(0)));
        assert_eq!(r["data"]["meta"]["exchange"], "NASDAQ");
        let asked = count.load(std::sync::atomic::Ordering::SeqCst);

        // The same backtest again reads the saved history and gives the same result.
        let again: Value = atest::call_and_read_body_json(&app, post("/api/backtest", provider(range.clone())).to_request()).await;
        assert_eq!((again["data"]["fetched"].as_u64(), again["data"]["from_cache"].as_u64()), (Some(0), Some(20)));
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), asked, "the provider was not asked again");
        assert_eq!(again["backtest"]["stats"], r["backtest"]["stats"]);
        assert_eq!(again["golden"]["prices"], r["golden"]["prices"]);

        // Clear errors.
        for (extra, want) in [
            (json!({"symbol": "BAD", "start": "2026-03-02", "end": "2026-03-06"}), "AAPL"),
            (json!({"start": "March"}), "not a date"),
            (json!({}), "give a start date"),
            (json!({"bar_size": "90s", "start": "2026-03-02"}), "cannot provide 90s"),
            (json!({"start": "2026-03-02 09:30", "time_zone": "Mars/Olympus"}), "IANA"),
            (json!({"bars": 0}), "1 to"),
        ] {
            let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", provider(extra.clone())).to_request()).await;
            assert_eq!(r["ok"], false, "{extra}");
            let msg = r["error"]["message"].as_str().unwrap();
            let want = if extra["symbol"] == "BAD" { "BAD not found" } else { want };
            assert!(msg.contains(want), "{extra}: {msg}");
            assert!(!msg.contains("td-test-key-1234"));
        }
    }

    #[actix_web::test]
    async fn files_round_trip_and_reject_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let body: Value = atest::call_and_read_body_json(&app, get("/api/files").to_request()).await;
        let names: Vec<_> = body["files"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap().to_owned()).collect();
        assert_eq!(names, ["bracket.sm", "bracket.test.json", "momentum.sm", "momentum.test.json", "options.sm", "options.test.json", "threshold.sm", "threshold.test.json"]);

        let put = atest::TestRequest::put().uri("/api/files/new.sm").insert_header((header::HOST, "localhost")).set_json(json!({"content": "machine M {}"})).to_request();
        assert_eq!(atest::call_service(&app, put).await.status(), StatusCode::OK);
        let got: Value = atest::call_and_read_body_json(&app, get("/api/files/new.sm").to_request()).await;
        assert_eq!(got["content"], "machine M {}");
        assert_eq!(std::fs::read_to_string(dir.path().join("new.sm")).unwrap(), "machine M {}");

        for bad in ["/api/files/..%2Fsecret.sm", "/api/files/notes.txt", "/api/files/.env.sm"] {
            let r = atest::call_service(&app, get(bad).to_request()).await;
            assert!(r.status() == StatusCode::BAD_REQUEST || r.status() == StatusCode::NOT_FOUND, "{bad}: {}", r.status());
        }
        let put = atest::TestRequest::put().uri("/api/files/..%2Fescape.sm").insert_header((header::HOST, "localhost")).set_json(json!({"content": "x"})).to_request();
        assert_ne!(atest::call_service(&app, put).await.status(), StatusCode::OK);
        assert!(!dir.path().parent().unwrap().join("escape.sm").exists());
        assert_eq!(atest::call_service(&app, get("/api/files/missing.sm").to_request()).await.status(), StatusCode::NOT_FOUND);

        // Non-JSON mutations are refused.
        let put = atest::TestRequest::put().uri("/api/files/x.sm").insert_header((header::HOST, "localhost")).insert_header((header::CONTENT_TYPE, "text/plain")).set_payload("{\"content\":\"x\"}").to_request();
        assert_eq!(atest::call_service(&app, put).await.status(), StatusCode::BAD_REQUEST);
    }

    #[actix_web::test]
    async fn analyze_returns_diagram_params_and_positioned_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let src = include_str!("../../../examples/threshold.sm");
        let r: Value = atest::call_and_read_body_json(&app, post("/api/analyze", json!({"source": src})).to_request()).await;
        assert_eq!(r["ok"], true);
        assert_eq!(r["machines"], json!(["Threshold"]));
        assert!(r["diagram"]["mermaid"].as_str().unwrap().starts_with("flowchart TB"));
        let names: Vec<_> = r["params"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["equities", "account", "invest", "floor", "ceiling"]);
        assert_eq!(r["params"][0]["hint"], "all symbols in the data");
        assert_eq!(r["params"][3]["default"], "10");
        assert_eq!(r["params"][3]["required"], false);

        let r: Value = atest::call_and_read_body_json(&app, post("/api/analyze", json!({"source": "machine M {\n init { launch (p, A) }\n}"})).to_request()).await;
        assert_eq!(r["ok"], false);
        assert_eq!(r["diagnostics"][0]["line"], 2);
        assert_eq!(r["diagnostics"][0]["severity"], "error");

        // A machine name left over from another file does not break the analysis.
        let r: Value = atest::call_and_read_body_json(&app, post("/api/analyze", json!({"source": src, "machine": "FromAnotherFile"})).to_request()).await;
        assert!(r["diagram"]["mermaid"].as_str().unwrap().starts_with("flowchart TB"));
        assert_eq!(r["params"].as_array().unwrap().len(), 5);

        let bad = "machine M {\n init { launch (p, A); }\n process p {\n  state A: goto Z;\n }\n}";
        let r: Value = atest::call_and_read_body_json(&app, post("/api/analyze", json!({"source": bad})).to_request()).await;
        assert_eq!(r["diagnostics"][0]["line"], 4);
    }

    #[actix_web::test]
    async fn backtest_over_several_symbols() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let src = include_str!("../../../examples/trend_rider.sm");
        let data = json!({"kind": "generate", "symbol": "AAA, BBB,AAA CCC", "generator": {"kind": "random_walk", "bars": 150}});
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", json!({"source": src, "data": data})).to_request()).await;
        assert_eq!(r["ok"], true, "{r}");
        let b = &r["backtest"];
        assert_eq!(b["symbols"], json!(["AAA", "BBB", "CCC"]));
        assert_eq!(b["final_states"].as_object().unwrap().len(), 3, "one process per symbol: {}", b["final_states"]);
        assert!(r["golden"].is_null());
        // Buy and hold is an equal mix, so it starts at the initial cash.
        assert!((b["buy_hold"][0].as_f64().unwrap() - 100_000.0).abs() < 1e-6);
        let csv = json!({"kind": "csv", "symbol": "A,B", "csv": "1\n2"});
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", json!({"source": src, "data": csv})).to_request()).await;
        assert!(r["error"]["message"].as_str().unwrap().contains("one symbol"), "{r}");
    }

    #[actix_web::test]
    async fn backtest_with_generated_and_csv_data() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let src = include_str!("../../../examples/threshold.sm");
        let req = json!({
            "source": src,
            "params": {"floor": 95, "ceiling": 105},
            "data": {"kind": "generate", "symbol": "ABC", "generator": {"kind": "sine", "bars": 120, "period": 40, "amplitude": 0.2, "vol": 0.0}},
        });
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", req).to_request()).await;
        assert_eq!(r["ok"], true, "{r}");
        let b = &r["backtest"];
        assert_eq!(b["symbol"], "ABC");
        assert_eq!(b["equity"].as_array().unwrap().len(), 120);
        assert!(b["trades"].as_array().unwrap().len() >= 4, "{}", b["trades"]);
        assert_eq!(r["golden"]["symbol"], "ABC");
        assert_eq!(r["golden"]["prices"].as_array().unwrap().len(), 120);

        // The golden test it returns passes when fed back.
        let golden = serde_json::to_string(&json!({"tests": [r["golden"].clone()]})).unwrap();
        let t: Value = atest::call_and_read_body_json(&app, post("/api/test", json!({"source": src, "tests": golden})).to_request()).await;
        assert_eq!((t["ok"].clone(), t["passed"].clone(), t["failed"].clone()), (json!(true), json!(1), json!(0)), "{t}");

        // Orders that fill at the next open, named in the request or in Settings.
        let bars = "date,open,high,low,close\n2024-01-01,12,12,12,12\n2024-01-02,10,10,9,9\n2024-01-03,9.5,10,9,9\n2024-01-04,14,16,14,16\n2024-01-05,15,16,15,16\n";
        let mut req = json!({"source": src, "fill": "next_open", "data": {"kind": "csv", "symbol": "XYZ", "csv": bars}});
        let first = |r: &Value| (r["backtest"]["trades"][0]["bar"].clone(), r["backtest"]["trades"][0]["price"].clone(), r["backtest"]["stats"]["fill"].clone());
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", req.clone()).to_request()).await;
        assert_eq!(first(&r), (json!(3), json!(14.0), json!("next_open")), "{r}");
        assert_eq!((&r["golden"]["fill"], &r["golden"]["bars"][2]["open"]), (&json!("next_open"), &json!(9.5)), "{}", r["golden"]);
        let golden = serde_json::to_string(&json!({"tests": [r["golden"].clone()]})).unwrap();
        let t: Value = atest::call_and_read_body_json(&app, post("/api/test", json!({"source": src, "tests": golden})).to_request()).await;
        assert_eq!((&t["passed"], &t["results"][0]["fill"]), (&json!(1), &json!("next_open")), "{t}");
        req["fill"] = Value::Null;
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", req.clone()).to_request()).await;
        assert_eq!(first(&r), (json!(2), json!(9.0), json!("same_close")), "{r}");
        st.live.set_simulated_costs(crate::live::SimulatedCosts { fill: ezt_broker::FillRule::NextOpen, ..Default::default() });
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", req.clone()).to_request()).await;
        assert_eq!(first(&r).2, "next_open", "{r}");
        req["fill"] = json!("tomorrow");
        assert_eq!(atest::call_service(&app, post("/api/backtest", req).to_request()).await.status(), StatusCode::BAD_REQUEST);
        st.live.set_simulated_costs(Default::default());

        let csv = "date,close\n2024-01-01,12\n2024-01-02,9\n2024-01-03,9\n2024-01-04,16\n2024-01-05,16\n";
        let req = json!({"source": src, "data": {"kind": "csv", "symbol": "XYZ", "csv": csv}});
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", req).to_request()).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["backtest"]["bars"][1]["label"], "2024-01-02");
        assert_eq!(r["backtest"]["trades"][0]["side"], "buy");
    }

    #[actix_web::test]
    async fn a_backtest_uses_the_calendar_of_its_symbol() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let src = include_str!("../../../examples/end_of_day.sm");
        let csv = "date,close\n2026-11-27T14:30:00Z,100\n2026-11-27T14:45:00Z,101\n2026-11-27T15:00:00Z,102\n2026-11-27T17:15:00Z,103\n2026-11-27T17:30:00Z,104\n2026-11-27T17:45:00Z,105\n";
        let ask = |csv: &str, calendar: Value| json!({"source": src, "bar_seconds": 900, "calendar": calendar, "data": {"kind": "csv", "symbol": "XYZ", "csv": csv}});
        let error = |r: &Value| r["error"]["message"].as_str().unwrap_or_default().to_owned();
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", ask(csv, Value::Null)).to_request()).await;
        assert!(r["ok"] == false && error(&r).contains("Trading calendars"), "{r}");

        for file in [include_str!("../../../examples/calendars/us-stocks.json"), include_str!("../../../examples/calendars/around-the-clock.json")] {
            st.settings.import(&serde_json::from_str(file).unwrap()).unwrap();
        }
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", ask(csv, Value::Null)).to_request()).await;
        assert_eq!((&r["ok"], &r["calendar"]), (&json!(true), &json!("us-stocks")), "{r}");
        let bars: Vec<_> = r["backtest"]["trades"].as_array().unwrap().iter().map(|t| t["bar"].clone()).collect();
        assert_eq!(bars, [2, 4], "sold before the early close");
        // the test made from it keeps the dates and the calendar, so it passes by itself
        let golden = json!({"tests": [r["golden"].clone()]}).to_string();
        let t: Value = atest::call_and_read_body_json(&app, post("/api/test", json!({"source": src, "tests": golden})).to_request()).await;
        assert_eq!((&t["passed"], &t["failed"]), (&json!(1), &json!(0)), "{t}");

        // another calendar by name, a name that is not there, and prices with no dates
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", ask(csv, json!("around-the-clock"))).to_request()).await;
        assert_eq!(r["calendar"], "around-the-clock", "{r}");
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", ask(csv, json!("nowhere"))).to_request()).await;
        assert!(error(&r).contains("nowhere") && error(&r).contains("us-stocks"), "{r}");
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", ask("close\n1\n2\n3\n", Value::Null)).to_request()).await;
        assert!(r["ok"] == false && error(&r).contains("real dates and times"), "{r}");
    }

    #[actix_web::test]
    async fn backtest_reports_domain_errors_with_ok_false() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let gen = json!({"kind": "generate", "generator": {"bars": 10}});
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", json!({"source": "machine M {", "data": gen.clone()})).to_request()).await;
        assert_eq!((r["ok"].clone(), r["error"]["line"].clone()), (json!(false), json!(1)));
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", json!({"source": include_str!("../../../examples/threshold.sm"), "data": {"kind": "csv", "csv": "abc"}})).to_request()).await;
        assert_eq!(r["ok"], false);
        let r: Value = atest::call_and_read_body_json(&app, post("/api/backtest", json!({"source": "machine M { init { launch (p, A); } process p { state A: goto A { record x in y; } } }", "data": gen})).to_request()).await;
        assert!(r["error"]["message"].as_str().unwrap().contains("not simulated"), "{r}");
        assert!(r["error"]["line"].is_number());
        assert_eq!(atest::call_service(&app, post("/api/backtest", json!({"nonsense": 1})).to_request()).await.status(), StatusCode::BAD_REQUEST);
    }

    struct Echo(Arc<std::sync::atomic::AtomicUsize>);
    impl ezt_inference::Model for Echo {
        fn complete(&self, p: &ezt_inference::Prompt) -> Result<ezt_inference::Answer, ezt_inference::AiError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ezt_inference::Answer { text: format!("echo {}", p.prompt), input_tokens: 3, output_tokens: 2 })
        }
    }

    #[actix_web::test]
    async fn ai_settings_need_write_access_and_unsaved_values_can_be_tried() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let req = |m: atest::TestRequest, uri: &str, body: Value| m.uri(uri).insert_header((header::HOST, "localhost")).set_json(body).to_request();
        let example: Value = serde_json::from_str(include_str!("../../../examples/inference-providers/anthropic.json")).unwrap();
        let mapping = example["configs"][0]["body"].clone();
        let conn = json!({"name": "probe", "provider": "anthropic", "model": "m", "api_key": "sk-probe"});

        // Like every other setting: refused when Studio listens beyond loopback without a token.
        st.settings.set_write_policy(false, None);
        for (m, uri, body) in [
            (atest::TestRequest::post(), "/api/inference/import", example.clone()),
            (atest::TestRequest::put(), "/api/inference/providers/anthropic", mapping.clone()),
            (atest::TestRequest::put(), "/api/inference/connections/probe", conn.clone()),
            (atest::TestRequest::post(), "/api/inference/connections/probe/test", json!({})),
            (atest::TestRequest::post(), "/api/inference/test", conn.clone()),
            (atest::TestRequest::delete(), "/api/inference/connections/probe", json!({})),
            (atest::TestRequest::delete(), "/api/inference/providers/anthropic", json!({})),
        ] {
            assert_eq!(atest::call_service(&app, req(m, uri, body)).await.status(), StatusCode::FORBIDDEN, "{uri}");
        }
        st.settings.set_write_policy(false, Some("tok".into()));
        let with_token = atest::TestRequest::post().insert_header(("X-Settings-Token", "tok"));
        assert_eq!(atest::call_service(&app, req(with_token, "/api/inference/import", example)).await.status(), StatusCode::OK);
        st.settings.set_write_policy(true, None);

        // A copy of a mapping for another server can't take the environment's key with it.
        let mut copy = mapping.clone();
        copy["name"] = json!("elsewhere");
        copy["base_url"] = json!("https://llm.example.net");
        let r = atest::call_service(&app, req(atest::TestRequest::put(), "/api/inference/providers/elsewhere", copy.clone())).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        copy["key"] = json!({"required": true});
        assert_eq!(atest::call_service(&app, req(atest::TestRequest::put(), "/api/inference/providers/elsewhere", copy)).await.status(), StatusCode::OK);

        // The form's Test button: values that are not saved, and a key that is not kept.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        st.live.inference().fake("probe", Arc::new(Echo(calls.clone())));
        let t: Value = atest::call_and_read_body_json(&app, req(atest::TestRequest::post(), "/api/inference/test", json!({"name": "probe", "provider": "elsewhere", "model": "m", "api_key": "sk-probe", "prompt": "hi"}))).await;
        assert_eq!((t["ok"].clone(), t["text"].clone()), (json!(true), json!("echo hi")), "{t}");
        assert!(st.live.inference().get("probe").is_none(), "trying saves nothing");
        assert!(!dir.path().join(".secrets").join("inference--probe--api_key.json").exists());
        let t: Value = atest::call_and_read_body_json(&app, req(atest::TestRequest::post(), "/api/inference/test", json!({"name": "nokey", "provider": "elsewhere", "model": "m"}))).await;
        assert_eq!(t["ok"], false, "{t}");
        let bad = req(atest::TestRequest::post(), "/api/inference/test", json!({"name": "x", "provider": "elsewhere", "model": "m", "base_url": "http://example.com"}));
        let t: Value = atest::call_and_read_body_json(&app, bad).await;
        assert!(t["error"].as_str().unwrap().contains("https"), "{t}");
    }

    #[actix_web::test]
    async fn ai_connections_are_set_in_settings_and_keys_never_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let schema: Value = atest::call_and_read_body_json(&app, get("/api/inference/schema").to_request()).await;
        assert_eq!((schema["section"].clone(), schema["key"].clone()), (json!("inference"), json!("provider")));
        let p: Value = atest::call_and_read_body_json(&app, get("/api/inference/providers").to_request()).await;
        assert_eq!(p["providers"], json!([]), "nothing is built in");

        // Mappings come in as JSON: an import, or one mapping at a time.
        let example: Value = serde_json::from_str(include_str!("../../../examples/inference-providers/anthropic.json")).unwrap();
        let imp: Value = atest::call_and_read_body_json(&app, post("/api/inference/import", example).to_request()).await;
        assert_eq!(imp["imported"]["providers"], json!(["anthropic"]), "{imp}");
        let mine = json!({"name": "my-llm", "base_url": "http://127.0.0.1:9", "path": "/gen", "body": {"q": "{{prompt}}"}, "response": {"text": "out"}});
        let put_json = |uri: String, body: Value| atest::TestRequest::put().uri(&uri).insert_header((header::HOST, "localhost")).set_json(body).to_request();
        assert_eq!(atest::call_service(&app, put_json("/api/inference/providers/my-llm".into(), mine.clone())).await.status(), StatusCode::OK);
        assert_eq!(atest::call_service(&app, put_json("/api/inference/providers/other".into(), mine)).await.status(), StatusCode::BAD_REQUEST);
        let got: Value = atest::call_and_read_body_json(&app, get("/api/inference/providers/my-llm").to_request()).await;
        assert_eq!(got["mapping"]["path"], "/gen");
        let keyed = json!({"name": "k", "provider": "my-llm", "model": "m", "api_key": "sk-x"});
        assert_eq!(atest::call_service(&app, post("/api/inference/import", keyed).to_request()).await.status(), StatusCode::BAD_REQUEST);
        let ex: Value = atest::call_and_read_body_json(&app, get("/api/inference/export").to_request()).await;
        assert_eq!(ex["format"], "eztrading-config");
        assert_eq!(ex["configs"].as_array().unwrap().len(), 2, "{ex}");
        let del = atest::TestRequest::delete().uri("/api/inference/providers/my-llm").insert_header((header::HOST, "localhost")).to_request();
        assert_eq!(atest::call_service(&app, del).await.status(), StatusCode::OK);

        let put = |name: &str, body: Value| atest::TestRequest::put().uri(&format!("/api/inference/connections/{name}")).insert_header((header::HOST, "localhost")).set_json(body).to_request();
        let conn = json!({"name": "brain", "provider": "anthropic", "model": "some-model", "api_key": "sk-test-secret-123"});
        let r = atest::call_service(&app, put("brain", conn.clone())).await;
        assert_eq!(r.status(), StatusCode::OK);
        let body = String::from_utf8(atest::read_body(r).await.to_vec()).unwrap();
        assert!(!body.contains("sk-test-secret-123"), "{body}");
        assert!(body.contains("\"key_source\":\"saved\""), "{body}");
        let list = String::from_utf8(atest::read_body(atest::call_service(&app, get("/api/inference/connections").to_request()).await).await.to_vec()).unwrap();
        assert!(list.contains("brain") && !list.contains("sk-test-secret-123"), "{list}");
        assert_eq!(atest::call_service(&app, put("other", conn)).await.status(), StatusCode::BAD_REQUEST);
        let secret = dir.path().join(".secrets").join("inference--brain--api_key.json");
        assert!(secret.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // A stand-in model answers the test and backtests (no network).
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        st.live.inference().fake("brain", Arc::new(Echo(calls.clone())));
        let t: Value = atest::call_and_read_body_json(&app, post("/api/inference/connections/brain/test", json!({"prompt": "hi"})).to_request()).await;
        assert_eq!((t["ok"].clone(), t["text"].clone()), (json!(true), json!("echo hi")), "{t}");

        let src = "machine M { param sym: Symbol; init { launch (p, A); } process p { listen Tickers[sym]; state A: goto A { printf(\"%s\", AI.ask(\"bar \" + str(bar_index()), \"fallback\")); } } }";
        let gen = json!({"kind": "generate", "symbol": "ABC", "generator": {"bars": 4}});
        let logs = |r: &Value| r["backtest"]["logs"].as_array().unwrap().iter().map(|l| l.as_str().unwrap().to_owned()).collect::<Vec<_>>();
        let off: Value = atest::call_and_read_body_json(&app, post("/api/backtest", json!({"source": src, "data": gen})).to_request()).await;
        assert_eq!(off["backtest"]["stats"]["costs"]["slippage_bps"], 0.0);
        // The costs of Settings, unless the request names its own.
        st.live.set_simulated_costs(crate::live::SimulatedCosts { fee_bps: 1.0, slippage_bps: 6.0, ..Default::default() });
        let own: Value = atest::call_and_read_body_json(&app, post("/api/backtest", json!({"source": src, "data": gen, "slippage_bps": 0})).to_request()).await;
        let costs = &own["backtest"]["stats"]["costs"];
        assert_eq!((&costs["fee_bps"], &costs["slippage_bps"]), (&json!(1.0), &json!(0.0)), "{costs}");
        st.live.set_simulated_costs(Default::default());
        assert!(logs(&off).iter().all(|l| l.ends_with("fallback")), "{off}");
        assert_eq!((off["backtest"]["ai_calls"].clone(), off["backtest"]["ai_fallbacks"].clone()), (json!(4), json!(4)));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "AI is off by default in backtests");

        let cached: Value = atest::call_and_read_body_json(&app, post("/api/backtest", json!({"source": src, "data": gen, "ai": {"mode": "cache"}})).to_request()).await;
        assert!(logs(&cached).iter().all(|l| l.contains("echo bar ")), "{cached}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 5);
        let again: Value = atest::call_and_read_body_json(&app, post("/api/backtest", json!({"source": src, "data": gen, "ai": {"mode": "cache", "max_calls": 0}})).to_request()).await;
        assert_eq!(logs(&again), logs(&cached), "the rerun replays the cached answers");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 5, "and asks nothing again");
        let capped: Value = atest::call_and_read_body_json(&app, post("/api/backtest", json!({"source": src, "data": gen, "ai": {"mode": "live", "max_calls": 2}})).to_request()).await;
        assert_eq!(capped["backtest"]["ai_fallbacks"], 2, "{capped}");
        assert_eq!(atest::call_service(&app, post("/api/backtest", json!({"source": src, "data": gen, "ai": {"mode": "live", "max_calls": 1_000_000}})).to_request()).await.status(), StatusCode::BAD_REQUEST);

        let del = atest::TestRequest::delete().uri("/api/inference/connections/brain").insert_header((header::HOST, "localhost")).to_request();
        assert_eq!(atest::call_service(&app, del).await.status(), StatusCode::OK);
        assert!(!secret.exists(), "deleting the connection deletes its key");
        let del = atest::TestRequest::delete().uri("/api/inference/connections/brain").insert_header((header::HOST, "localhost")).to_request();
        assert_eq!(atest::call_service(&app, del).await.status(), StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn tests_endpoint_runs_the_shipped_examples() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let req = json!({"source": include_str!("../../../examples/momentum.sm"), "tests": include_str!("../../../examples/momentum.test.json")});
        let t: Value = atest::call_and_read_body_json(&app, post("/api/test", req).to_request()).await;
        assert_eq!((t["passed"].clone(), t["failed"].clone()), (json!(3), json!(0)), "{t}");
        let t: Value = atest::call_and_read_body_json(&app, post("/api/test", json!({"source": "machine M {}", "tests": "nope"})).to_request()).await;
        assert_eq!(t["ok"], false);
    }

    #[actix_web::test]
    async fn ai_is_off_without_a_connection_and_runs_the_agent_with_one() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let s: Value = atest::call_and_read_body_json(&app, get("/api/ai/status").to_request()).await;
        assert_eq!(s["enabled"], false);
        assert!(s["note"].as_str().unwrap().contains("AI connections"), "{s}");
        let r: Value = atest::call_and_read_body_json(&app, post("/api/ai/explain", json!({"source": "machine M {}"})).to_request()).await;
        assert_eq!(r["ok"], false);

        // With a connection: explain returns text and no tools are involved.
        let _script = connect_script(&st, vec![says("It does nothing.")]);
        let s: Value = atest::call_and_read_body_json(&app, get("/api/ai/status").to_request()).await;
        assert_eq!((s["enabled"].clone(), s["model"].clone()), (json!(true), json!("test-model")), "{s}");
        let r: Value = atest::call_and_read_body_json(&app, post("/api/ai/explain", json!({"source": "machine M {}"})).to_request()).await;
        assert_eq!(r["summary"], "It does nothing.", "{r}");
        assert_eq!(r["usage"]["output_tokens"], 4);

        let r = atest::call_service(&app, post("/api/ai/generate", json!({"prompt": "  "})).to_request()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = atest::call_service(&app, post("/api/ai/frobnicate", json!({})).to_request()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn the_assistant_can_answer_as_a_stream_of_events() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        connect_script(&st, vec![says("It does nothing.")]);
        let resp = atest::call_service(&app, post("/api/ai/explain/stream", json!({"source": "machine M {}"})).to_request()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), "text/event-stream");
        let body = String::from_utf8(atest::read_body(resp).await.to_vec()).unwrap();
        let events: Vec<(&str, Value)> = body
            .split("\n\n")
            .filter(|e| !e.trim().is_empty())
            .map(|e| {
                let (ev, data) = e.split_once("\ndata: ").unwrap();
                (ev.strip_prefix("event: ").unwrap(), serde_json::from_str(data).unwrap())
            })
            .collect();
        assert_eq!(events.len(), 2, "{body}");
        assert_eq!((events[0].0, events[0].1["text"].clone()), ("delta", json!("It does nothing.")));
        assert_eq!((events[1].0, events[1].1["ok"].clone(), events[1].1["summary"].clone()), ("done", json!(true), json!("It does nothing.")));

        // A request that cannot run ends the stream with an error event, not a broken connection.
        let resp = atest::call_service(&app, post("/api/ai/generate/stream", json!({"prompt": "  "})).to_request()).await;
        let body = String::from_utf8(atest::read_body(resp).await.to_vec()).unwrap();
        assert!(body.starts_with("event: error\n") && body.contains("describe the strategy"), "{body}");
    }

    fn uses(id: &str, name: &str, input: Value) -> ChatReply {
        ChatReply { text: "Let me run that.".into(), calls: vec![ezt_inference::ToolCall { id: id.into(), name: name.into(), input }], stop: Stop::ToolUse, input_tokens: 3, output_tokens: 4, raw: None }
    }

    fn events_of(body: &str) -> Vec<(String, Value)> {
        body.split("\n\n")
            .filter(|e| !e.trim().is_empty())
            .map(|e| {
                let (ev, data) = e.split_once("\ndata: ").unwrap();
                (ev.strip_prefix("event: ").unwrap().to_owned(), serde_json::from_str(data).unwrap())
            })
            .collect()
    }

    #[actix_web::test]
    async fn the_chat_runs_tests_and_backtests_and_streams_what_it_does() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let src = include_str!("../../../examples/threshold.sm");
        let tests: Value = serde_json::from_str(include_str!("../../../examples/threshold.test.json")).unwrap();
        // Replies are taken from the end: test run, backtest, then the answer.
        let script = connect_script(&st, vec![
            says("All three tests pass and the backtest trades."),
            uses("2", "backtest", json!({"params": {"floor": 95, "ceiling": 105}, "generator": {"kind": "sine", "bars": 120, "period": 40, "amplitude": 0.2, "vol": 0.0, "start": 100}})),
            uses("1", "run_tests", json!({"tests": tests})),
        ]);
        let body = json!({"source": src, "messages": [
            {"role": "assistant", "content": "ignored: a conversation starts with the user"},
            {"role": "user", "content": "hello"}, {"role": "assistant", "content": "Hi!"},
            {"role": "user", "content": "run the tests and a backtest"}, {"role": "user", "content": "please"}]});
        let resp = atest::call_service(&app, post("/api/ai/chat/stream", body).to_request()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let text = String::from_utf8(atest::read_body(resp).await.to_vec()).unwrap();
        let ev = events_of(&text);
        let tools: Vec<&Value> = ev.iter().filter(|(k, _)| k == "tool").map(|(_, v)| v).collect();
        assert_eq!(tools.len(), 2, "{text}");
        assert_eq!((tools[0]["name"].clone(), tools[0]["ok"].clone()), (json!("run_tests"), json!(true)));
        assert!(tools[0]["summary"].as_str().unwrap().starts_with("3 passed, 0 failed"), "{}", tools[0]);
        assert_eq!((tools[1]["name"].clone(), tools[1]["ok"].clone()), (json!("backtest"), json!(true)));
        assert!(tools[1]["summary"].as_str().unwrap().contains("120 bars"), "{}", tools[1]);
        let (kind, done) = ev.last().unwrap();
        assert_eq!((kind.as_str(), done["ok"].clone(), done["source"].clone()), ("done", json!(true), Value::Null), "{done}");
        assert!(done["reply"].as_str().unwrap().ends_with("the backtest trades."));
        // Three requests were made (one per step), each with the chat's instructions.
        let seen = script.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().all(|sys| sys.contains("Studio's chat panel")));
    }

    #[actix_web::test]
    async fn the_chat_refuses_bad_conversations() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        connect_script(&st, vec![says("unused")]);
        for bad in [json!({"messages": []}), json!({"messages": [{"role": "assistant", "content": "x"}]}), json!({"messages": [{"role": "system", "content": "x"}]})] {
            let text = String::from_utf8(atest::read_body(atest::call_service(&app, post("/api/ai/chat/stream", bad).to_request()).await).await.to_vec()).unwrap();
            assert!(text.starts_with("event: error\n"), "{text}");
        }
    }

    #[actix_web::test]
    async fn the_ai_switch_in_settings_turns_the_assistant_off() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        connect_script(&st, vec![says("unused")]);
        st.settings.set_override(config::ASSISTANT, "enabled", json!(false), "command line");
        let s: Value = atest::call_and_read_body_json(&app, get("/api/ai/status").to_request()).await;
        assert_eq!(s["enabled"], false);
        assert!(s["note"].as_str().unwrap().contains("turned off"), "{s}");
    }

    #[actix_web::test]
    async fn assistant_settings_come_from_the_settings_page() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let script = connect_script(&st, vec![says("first")]);

        // The section is the agent's own description, plus the on/off switch.
        let sec = config::assistant_section();
        let keys: Vec<_> = sec["fields"].as_array().unwrap().iter().map(|f| f["key"].as_str().unwrap().to_owned()).collect();
        assert_eq!(keys[0], "enabled");
        assert!(keys.contains(&"connection".to_owned()) && keys.contains(&"prompts_dir".to_owned()), "{keys:?}");

        // A prompts folder outside the workspace is refused when it is used.
        let mut m = serde_json::Map::new();
        m.insert("prompts_dir".into(), json!("../elsewhere"));
        st.settings.update(config::ASSISTANT, &m).unwrap();
        let r: Value = atest::call_and_read_body_json(&app, post("/api/ai/explain", json!({"source": "machine M {}"})).to_request()).await;
        assert_eq!(r["ok"], false, "{r}");
        assert!(r["error"].as_str().unwrap().contains("inside the workspace"), "{r}");

        // A prompts folder in the workspace replaces the built-in prompt it names; changes apply to the next request.
        std::fs::create_dir_all(dir.path().join("my-prompts")).unwrap();
        std::fs::write(dir.path().join("my-prompts/system.md"), "Be brief.").unwrap();
        let mut m = serde_json::Map::new();
        for (k, v) in [("connection", json!("ai")), ("max_tokens", json!(900)), ("prompts_dir", json!("my-prompts")), ("max_request_chars", json!(100))] {
            m.insert(k.into(), v);
        }
        st.settings.update(config::ASSISTANT, &m).unwrap();
        let r: Value = atest::call_and_read_body_json(&app, post("/api/ai/explain", json!({"source": "machine M {}"})).to_request()).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(script.seen.lock().unwrap()[0], "Be brief.");

        // The request-size limit comes from the settings too.
        let r = atest::call_service(&app, post("/api/ai/generate", json!({"prompt": "x".repeat(101)})).to_request()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn origin_allow_list() {
        let allowed = vec!["studio.example".to_string()];
        for ok in [None, Some("http://localhost:8787"), Some("http://127.0.0.1:8787"), Some("https://studio.example")] {
            assert!(origin_allowed(ok, &allowed), "{ok:?}");
        }
        for bad in ["http://evil.com", "https://evil.com:8787", "null", "http://localhost.evil.com", "file://x", ""] {
            assert!(!origin_allowed(Some(bad), &allowed), "{bad}");
        }
    }

    #[actix_web::test]
    async fn option_chains_and_positions_over_http() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let s: Value = atest::call_and_read_body_json(&app, get("/api/options/sources").to_request()).await;
        assert_eq!((s["simulated"].as_str(), s["brokers"].as_array().map(Vec::len)), (Some("simulated"), Some(0)), "{s}");
        let c: Value = atest::call_and_read_body_json(&app, post("/api/options/chain", json!({"source": "simulated", "symbol": "SPY", "spot": 500, "volatility": 0.2, "strikes_around": 5})).to_request()).await;
        assert_eq!((c["symbol"].as_str(), c["rows"].as_array().map(Vec::len)), (Some("SPY"), Some(10)), "{c}");
        let call = &c["rows"][5]["call"];
        assert!(call["greeks"]["delta"].as_f64().unwrap() > 0.3 && call["iv"] == json!(0.2), "{call}");
        assert!(call["symbol"].as_str().unwrap().starts_with("SPY"));
        // Mistakes are explained, not 500s.
        for bad in [json!({"symbol": "SPY"}), json!({"symbol": "SPY", "spot": 500, "source": "../x"}), json!({"symbol": "SPY", "spot": 500, "source": "nope"}), json!({"symbol": "", "spot": 1})] {
            let r = atest::call_service(&app, post("/api/options/chain", bad.clone()).to_request()).await;
            assert_eq!(r.status(), 400, "{bad}");
        }
        let p: Value = atest::call_and_read_body_json(&app, get("/api/options/positions").to_request()).await;
        assert_eq!((p["deployments"].clone(), p["account"].clone()), (json!([]), Value::Null), "{p}");
        let r = atest::call_service(&app, get("/options.js").to_request()).await;
        assert_eq!(r.status(), 200);
    }

    #[actix_web::test]
    async fn data_providers_over_http() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let req = |m: actix_web::http::Method, uri: &str| atest::TestRequest::default().method(m).uri(uri).insert_header((header::HOST, "127.0.0.1:8787"));
        let (put, delete) = (actix_web::http::Method::PUT, actix_web::http::Method::DELETE);
        const SECRET: &str = "tok-0123456789-secret";

        let l: Value = atest::call_and_read_body_json(&app, get("/api/data-providers").to_request()).await;
        assert_eq!(l["providers"], json!([]), "nothing is built in: {l}");
        let example = |n: &str| -> Value { serde_json::from_str(&std::fs::read_to_string(format!("{}/../../examples/data-providers/{n}.json", env!("CARGO_MANIFEST_DIR"))).unwrap()).unwrap() };
        for n in ["twelvedata", "tradier"] {
            let r: Value = atest::call_and_read_body_json(&app, post("/api/data-providers/import", example(n)).to_request()).await;
            assert_eq!(r["imported"], json!([n]), "{r}");
        }
        // An imported file can't make this server read its own variables or files.
        for secret in [json!({"env": "HOME"}), json!({"file": "/etc/passwd"})] {
            let doc = json!({"format": "eztrading-config", "version": 1, "configs": [], "secrets": {"data_provider/tradier/TRADIER_TOKEN": secret}});
            let refused = atest::call_service(&app, post("/api/data-providers/import", doc).to_request()).await;
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        }
        let bad = atest::call_service(&app, post("/api/data-providers/import", json!({"name": "x"})).to_request()).await;
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let l: Value = atest::call_and_read_body_json(&app, get("/api/data-providers").to_request()).await;
        let names: Vec<&str> = l["providers"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["tradier", "twelvedata"], "{l}");
        assert_eq!(l["settings"]["section"], "data");
        assert!(l["settings"]["mapping_schema"]["properties"]["quote"].is_object());

        // A key typed in Settings is saved for the provider and never sent back.
        let r: Value = atest::call_and_read_body_json(&app, req(put.clone(), "/api/data-providers/tradier/keys/TRADIER_TOKEN").set_json(json!({"value": SECRET})).to_request()).await;
        assert_eq!(r["ready"], true, "{r}");
        for uri in ["/api/data-providers", "/api/data-providers/tradier", "/api/live"] {
            let body = atest::read_body(atest::call_service(&app, get(uri).to_request()).await).await;
            assert!(!String::from_utf8_lossy(&body).contains(SECRET), "{uri}");
        }
        let store = st.live.data().config();
        assert_eq!(store.secret(&ezt_data::config::secret_name("tradier", "TRADIER_TOKEN")).unwrap().as_deref(), Some(SECRET), "a value typed here is kept as an encrypted secret");
        assert!(!store.get(ezt_data::config::KEYS, "tradier").unwrap().unwrap().to_string().contains(SECRET), "the key record only refers to it");
        let bad_key = atest::call_service(&app, req(put.clone(), "/api/data-providers/tradier/keys/HOME").set_json(json!({"value": "x"})).to_request()).await;
        assert_eq!(bad_key.status(), StatusCode::BAD_REQUEST, "only keys the mapping declares");
        // ...or read from an environment variable or a file the user names.
        let file = dir.path().join("token.txt");
        std::fs::write(&file, SECRET).unwrap();
        let r: Value = atest::call_and_read_body_json(&app, req(put.clone(), "/api/data-providers/tradier/keys/TRADIER_TOKEN").set_json(json!({"file": file.to_str().unwrap()})).to_request()).await;
        assert_eq!((r["ready"].clone(), r["keys"][0]["origin"].clone()), (json!(true), json!("file")), "{r}");
        assert!(!r.to_string().contains(SECRET));
        let two = atest::call_service(&app, req(put.clone(), "/api/data-providers/tradier/keys/TRADIER_TOKEN").set_json(json!({"env": "X", "file": "/x"})).to_request()).await;
        assert_eq!(two.status(), StatusCode::BAD_REQUEST);
        let r: Value = atest::call_and_read_body_json(&app, req(put.clone(), "/api/data-providers/tradier/keys/TRADIER_TOKEN").set_json(json!({"env": "EZT_TEST_UNSET_TOKEN"})).to_request()).await;
        assert_eq!(r["ready"], false, "{r}");
        assert!(r["keys"][0]["note"].as_str().unwrap().contains("EZT_TEST_UNSET_TOKEN is not set"), "{r}");
        let r: Value = atest::call_and_read_body_json(&app, req(delete.clone(), "/api/data-providers/tradier/keys/TRADIER_TOKEN").to_request()).await;
        assert_eq!(r["ready"], false);

        // Add, test, and remove a provider of one's own.
        let demo = json!({"name": "demo", "base_url": "http://127.0.0.1:1", "quote": {"path": "/q", "query": {"s": "{symbol}"}, "map": {"last": "p"}}});
        let mismatch = atest::call_service(&app, req(put.clone(), "/api/data-providers/other").set_json(demo.clone()).to_request()).await;
        assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
        let r: Value = atest::call_and_read_body_json(&app, req(put.clone(), "/api/data-providers/demo").set_json(demo).to_request()).await;
        assert_eq!((r["name"].clone(), r["ready"].clone(), r["quotes"].clone()), (json!("demo"), json!(true), json!(true)), "{r}");
        let t: Value = atest::call_and_read_body_json(&app, post("/api/data-providers/demo/test", json!({"symbol": "ACME"})).to_request()).await;
        assert_eq!(t["ok"], false, "nothing listens there: {t}");
        let no_symbol = atest::call_service(&app, post("/api/data-providers/demo/test", json!({})).to_request()).await;
        assert_eq!(no_symbol.status(), StatusCode::BAD_REQUEST);
        let got: Value = atest::call_and_read_body_json(&app, get("/api/data-providers/demo").to_request()).await;
        assert_eq!(got["mapping"]["base_url"], "http://127.0.0.1:1");
        assert_eq!(atest::call_service(&app, req(delete.clone(), "/api/data-providers/demo").to_request()).await.status(), StatusCode::OK);
        assert_eq!(atest::call_service(&app, get("/api/data-providers/demo").to_request()).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(atest::call_service(&app, get("/api/data-providers/..%2Fx").to_request()).await.status(), StatusCode::BAD_REQUEST);
        let schema: Value = atest::call_and_read_body_json(&app, get("/api/data-providers/schema").to_request()).await;
        assert!(schema["properties"]["history"].is_object());
    }

    #[actix_web::test]
    async fn a_calendar_is_filled_over_http() {
        use ezt_broker::fake::{FakeServer, Flavor};
        let fake = FakeServer::start(Flavor::Tradier, "tok-abcdef", "ACC1", 1_000.0);
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let l: Value = atest::call_and_read_body_json(&app, get("/api/calendars").to_request()).await;
        assert_eq!(l, json!({ "sources": [], "problems": {} }));
        let mut demo = json!({"name": "demo", "base_url": fake.url(), "keys": [{"name": "DEMO_TOKEN"}], "headers": {"Authorization": "Bearer ${DEMO_TOKEN}"}});
        demo["quote"] = json!({"path": "/q", "query": {"s": "{symbol}"}, "map": {"last": "p"}});
        demo["trading_hours"] = json!({"path": "/v1/markets/calendar", "query": {"year": "{year}", "month": "{month}"}, "at": "calendar.days.day", "time_zone": "America/New_York", "closed_when": "status=closed", "map": {"date": "date", "open": "open.start", "close": "open.end"}, "days_back": 30, "days_ahead": 40});
        st.live.data().save(&demo).unwrap();
        st.live.data().set_key("demo", "DEMO_TOKEN", "tok-abcdef").unwrap();
        let r: Value = atest::call_and_read_body_json(&app, post("/api/calendars/fill", json!({"source": "data:demo", "name": "floor"})).to_request()).await;
        assert_eq!((r["name"].clone(), r["default"].clone()), (json!("floor"), json!(true)), "{r}");
        let r: Value = atest::call_and_read_body_json(&app, post("/api/calendars/floor/refresh", json!({})).to_request()).await;
        assert_eq!(r["name"], "floor", "{r}");
        // The Settings page gets what it shows, and hides the fields that Studio keeps itself.
        let v: Value = atest::call_and_read_body_json(&app, get("/api/settings").to_request()).await;
        assert_eq!(v["sections"]["calendars"]["connections"][0]["values"]["source"]["value"], "data:demo", "{v}");
        let section = v["schema"].as_array().unwrap().iter().find(|s| s["id"] == "calendars").unwrap();
        let hidden: Vec<&str> = section["types"][0]["fields"].as_array().unwrap().iter().filter(|f| f["hidden"] == true).map(|f| f["key"].as_str().unwrap()).collect();
        assert_eq!(hidden, ["source", "filled_at", "covers_from", "covers_to"]);
        let status = |uri: &str, body: Value| post(uri, body).to_request();
        assert_eq!(atest::call_service(&app, status("/api/calendars/none/refresh", json!({}))).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(atest::call_service(&app, status("/api/calendars/fill", json!({"source": "data:none"}))).await.status(), StatusCode::BAD_REQUEST);
        // Like every change in Settings, it can be locked.
        st.settings.set_write_policy(false, None);
        for (uri, body) in [("/api/calendars/fill", json!({"source": "data:demo", "name": "floor"})), ("/api/calendars/floor/refresh", json!({}))] {
            assert_eq!(atest::call_service(&app, status(uri, body)).await.status(), StatusCode::FORBIDDEN, "{uri}");
        }
    }

    #[actix_web::test]
    async fn brokerage_connections_over_http() {
        use ezt_broker::fake::{FakeServer, Flavor};
        let fake = FakeServer::start(Flavor::Alpaca, "key-123", "", 50_000.0);
        fake.price("ACME", 100.0);
        let (dir, brokers) = crate::brokers::tests::workspace_with("alpaca-paper.json", &fake.url());
        prepare_workspace(dir.path()).unwrap();
        let checker = Arc::new(Checker::new(PathBuf::from("/nonexistent/compile"), PathBuf::from("/nonexistent/libs")));
        let st = web::Data::new(AppState {
            dir: dir.path().to_path_buf(),
            checker,
            stdlib: String::new(),
            allowed_hosts: vec![],
            live: live::Manager::open_with(dir.path(), Arc::new(brokers)).unwrap(),
            cluster: crate::cluster::Cluster::new(None),
            settings: test_settings(),
            ai_db: None,
            calendars: Default::default(),
        });
        let app = app!(st);
        let l: Value = atest::call_and_read_body_json(&app, get("/api/brokers").to_request()).await;
        assert_eq!(l["brokers"][0]["name"], "alpaca-paper", "{l}");
        assert_eq!((l["brokers"][0]["ready"].clone(), l["kill_switch"].clone(), l["allow_live"].clone()), (json!(true), json!(false), json!(false)));
        let t: Value = atest::call_and_read_body_json(&app, post("/api/brokers/alpaca-paper/test", json!({"symbol": "ACME"})).to_request()).await;
        assert_eq!(t["ok"], true, "{t}");
        assert_eq!(t["steps"].as_array().unwrap().len(), 5);
        let bad = atest::call_service(&app, post("/api/brokers/..%2Fx/test", json!({})).to_request()).await;
        assert!(bad.status().is_client_error());
        let t: Value = atest::call_and_read_body_json(&app, post("/api/brokers/missing/test", json!({})).to_request()).await;
        assert_eq!(t["ok"], false);
        let m: Value = atest::call_and_read_body_json(&app, get("/api/brokers/schema").to_request()).await;
        assert_eq!((m["section"].clone(), m["key"].clone()), (json!("brokers"), json!("mapping")), "{m}");
        let apis: Vec<&str> = m["backends"].as_array().unwrap().iter().filter_map(|x| x["name"].as_str()).collect();
        assert!(apis.contains(&"tradier") && apis.contains(&"alpaca"), "{m}");
        let s: Value = atest::call_and_read_body_json(&app, get("/api/brokers/alpaca-paper/settings").to_request()).await;
        assert_eq!((s["mapping"].clone(), s["real_money"].clone()), (json!("alpaca"), json!(false)), "{s}");
        assert_eq!(s["credentials"]["key_id"], json!({"env": "ALPACA_KEY_ID"}));
        assert!(!s.to_string().contains("key-123") && !s.to_string().contains("secret-456"), "values never leave the server");

        let mut body = deploy_body(json!({"kind": "broker", "broker": "alpaca-paper", "symbols": ["ACME"], "tick_ms": 250}));
        body["execution"] = json!({"kind": "broker", "broker": "alpaca-paper"});
        let s: Value = atest::call_and_read_body_json(&app, post("/api/live", body).to_request()).await;
        assert_eq!((s["status"].clone(), s["execution"].clone()), (json!("running"), json!("alpaca-paper")), "{s}");
        let id = s["id"].as_str().unwrap().to_owned();
        fake.price("ACME", 90.0);
        let mut detail = Value::Null;
        for _ in 0..200 {
            detail = atest::call_and_read_body_json(&app, get(&format!("/api/live/{id}")).to_request()).await;
            if !detail["positions"].as_array().unwrap().is_empty() { break; }
            actix_web::rt::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(detail["broker"]["name"], "alpaca-paper");
        assert_eq!(detail["orders"][0]["state"], "filled", "{detail}");

        let e: Value = atest::call_and_read_body_json(&app, post("/api/live/emergency-stop", json!({})).to_request()).await;
        assert_eq!(e["paused"], json!([id]));
        let l: Value = atest::call_and_read_body_json(&app, get("/api/brokers").to_request()).await;
        assert_eq!(l["kill_switch"], true);
        assert_eq!(atest::call_service(&app, post(&format!("/api/live/{id}/resume"), json!({})).to_request()).await.status(), StatusCode::CONFLICT);
        let k: Value = atest::call_and_read_body_json(&app, post("/api/brokers/kill", json!({"on": false})).to_request()).await;
        assert_eq!(k["kill_switch"], false);
        let r: Value = atest::call_and_read_body_json(&app, post(&format!("/api/live/{id}/resume"), json!({})).to_request()).await;
        assert_eq!(r["status"], "running");
        let r: Value = atest::call_and_read_body_json(&app, post(&format!("/api/live/{id}/cancel-orders"), json!({})).to_request()).await;
        assert_eq!(r["id"], id);
        st.live.shutdown();
    }

    #[actix_web::test]
    async fn a_brokerage_is_opened_with_a_browser_sign_in_over_http() {
        let dir = tempfile::tempdir().unwrap();
        prepare_workspace(dir.path()).unwrap();
        let root = dir.path().to_owned();
        let (fake, brokers) = web::block(move || {
            let fake = ezt_broker::fake_mcp::FakeMcp::start("ACC1", 5_000.0);
            let brokers = crate::brokers::tests::robinhood_at(&root, &fake);
            (fake, brokers)
        })
        .await
        .unwrap();
        fake.price("ACME", 100.0);
        let st = web::Data::new(AppState {
            dir: dir.path().to_path_buf(),
            checker: Arc::new(Checker::new(PathBuf::from("/nonexistent/compile"), PathBuf::from("/nonexistent/libs"))),
            stdlib: String::new(),
            allowed_hosts: vec![],
            live: live::Manager::open_with(dir.path(), Arc::new(brokers)).unwrap(),
            cluster: crate::cluster::Cluster::new(None),
            settings: test_settings(),
            ai_db: None,
            calendars: Default::default(),
        });
        let app = app!(st);
        let l: Value = atest::call_and_read_body_json(&app, get("/api/brokers").to_request()).await;
        assert_eq!((l["brokers"][0]["ready"].clone(), l["brokers"][0]["signed_in"].clone()), (json!(false), json!(false)), "{l}");
        let r: Value = atest::call_and_read_body_json(&app, post("/api/brokers/connections/robinhood/sign-in", json!({})).to_request()).await;
        let open = r["open"].as_str().unwrap().to_owned();
        // It comes back to the address this browser uses for Studio.
        assert!(open.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A8787%2Fbroker-sign-in"), "{open}");
        let to = web::block(move || {
            let http = reqwest::blocking::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
            http.get(open).send().unwrap().headers()["location"].to_str().unwrap().to_owned()
        })
        .await
        .unwrap();
        let q: serde_json::Map<String, Value> = reqwest::Url::parse(&to).unwrap().query_pairs().map(|(k, v)| (k.into_owned(), Value::String(v.into_owned()))).collect();
        let r: Value = atest::call_and_read_body_json(&app, post("/api/brokers/sign-in", Value::Object(q)).to_request()).await;
        assert_eq!(r, json!({ "connection": "robinhood" }));
        let t: Value = atest::call_and_read_body_json(&app, post("/api/brokers/robinhood/test", json!({ "symbol": "ACME" })).to_request()).await;
        assert_eq!(t["ok"], true, "{t}");
        assert_eq!(atest::call_service(&app, post("/api/brokers/connections/nope/sign-in", json!({})).to_request()).await.status(), StatusCode::BAD_REQUEST);

        // A bot trades through it, and keeps trading when the access runs out on the way.
        let mut body = deploy_body(json!({"kind": "broker", "broker": "robinhood", "symbols": ["ACME"], "tick_ms": 250}));
        body["execution"] = json!({"kind": "broker", "broker": "robinhood"});
        let s: Value = atest::call_and_read_body_json(&app, post("/api/live", body).to_request()).await;
        assert_eq!((s["status"].clone(), s["execution"].clone()), (json!("running"), json!("robinhood")), "{s}");
        let id = s["id"].as_str().unwrap().to_owned();
        fake.expire();
        fake.price("ACME", 90.0);
        let mut detail = Value::Null;
        for _ in 0..200 {
            detail = atest::call_and_read_body_json(&app, get(&format!("/api/live/{id}")).to_request()).await;
            if !detail["positions"].as_array().unwrap().is_empty() { break; }
            actix_web::rt::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(detail["orders"][0]["state"], "filled", "{detail}");
        let sent = fake.calls().iter().filter(|c| c.contains("place_equity_order")).count();
        assert_eq!(sent, detail["orders"].as_array().unwrap().len(), "{detail}");
        st.live.shutdown();
    }

    #[actix_web::test]
    async fn brokerage_setups_are_imported_and_edited_from_the_dashboard() {
        use crate::brokers::tests::example;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let l: Value = atest::call_and_read_body_json(&app, get("/api/brokers").to_request()).await;
        assert_eq!(l["brokers"], json!([]), "nothing is built in");
        let m: Value = atest::call_and_read_body_json(&app, get("/api/brokers/schema").to_request()).await;
        assert_eq!(m["backends"], json!([]));

        // one import file: an API and an account on it (plus something that is neither)
        let body = json!([example("tradier.json"), {"name": "odd"}]);
        let r: Value = atest::call_and_read_body_json(&app, post("/api/brokers/import", body).to_request()).await;
        assert_eq!((r["mappings"].clone(), r["connections"].clone(), r["errors"].as_array().unwrap().len()), (json!(["tradier"]), json!(["tradier-sandbox"]), 1), "{r}");
        let m: Value = atest::call_and_read_body_json(&app, get("/api/brokers/mappings/tradier").to_request()).await;
        assert_eq!(m["api"], "tradier");
        // the account is a connection of the Settings page, which tells the browser no secret
        let v: Value = atest::call_and_read_body_json(&app, get("/api/settings").to_request()).await;
        assert_eq!(v["sections"]["brokers"]["connections"][0]["name"], "tradier-sandbox", "{v}");

        // edit a connection, and add one with its token typed in
        let edit = json!({"type": "tradier", "values": {"description": "edited"}});
        let ok = atest::call_service(&app, put_doc("/api/brokers/connections/tradier-sandbox", edit.clone()).to_request()).await;
        assert_eq!(ok.status(), StatusCode::OK);
        let mut wrong = edit.clone();
        wrong["name"] = "other".into();
        assert_eq!(atest::call_service(&app, put_doc("/api/brokers/connections/tradier-sandbox", wrong).to_request()).await.status(), StatusCode::BAD_REQUEST);
        let mine = json!({"type": "tradier", "values": {"credentials.token": "pasted-token-1", "credentials.account": {"env": "MY_ACCOUNT"}}});
        let ok = atest::call_service(&app, put_doc("/api/brokers/connections/mine", mine).to_request()).await;
        assert_eq!(ok.status(), StatusCode::OK);
        let reserved = json!({"type": "tradier", "values": {}});
        assert_eq!(atest::call_service(&app, put_doc("/api/brokers/connections/schema", reserved).to_request()).await.status(), StatusCode::BAD_REQUEST);
        let l: Value = atest::call_and_read_body_json(&app, get("/api/brokers").to_request()).await;
        assert_eq!(l["brokers"].as_array().unwrap().len(), 2, "{l}");
        assert_eq!(l["brokers"][0]["description"], "edited");
        let shown = atest::call_and_read_body(&app, get("/api/brokers/mine/settings").to_request()).await;
        let v = atest::call_and_read_body(&app, get("/api/settings").to_request()).await;
        for text in [l.to_string(), String::from_utf8_lossy(&shown).into_owned(), String::from_utf8_lossy(&v).into_owned()] {
            assert!(!text.contains("pasted-token-1"), "{text}");
        }

        // a mapping in use stays until its connections go; then it can be removed
        assert_eq!(atest::call_service(&app, delete_at("/api/brokers/mappings/tradier").to_request()).await.status(), StatusCode::CONFLICT);
        for n in ["mine", "tradier-sandbox"] {
            assert_eq!(atest::call_service(&app, delete_at(&format!("/api/brokers/connections/{n}")).to_request()).await.status(), StatusCode::OK);
        }
        assert_eq!(atest::call_service(&app, delete_at("/api/brokers/connections/mine").to_request()).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(atest::call_service(&app, delete_at("/api/brokers/mappings/tradier").to_request()).await.status(), StatusCode::OK);
        assert_eq!(atest::call_service(&app, get("/api/brokers/mappings/tradier").to_request()).await.status(), StatusCode::NOT_FOUND);

        // a write from another web page is refused
        let foreign = put_doc("/api/brokers/mappings/tradier", crate::brokers::tests::example_mapping("tradier")).insert_header((header::ORIGIN, "https://evil.example")).to_request();
        assert!(atest::call_service(&app, foreign).await.status().is_client_error());
        st.live.shutdown();
    }

    fn deploy_body(feed: Value) -> Value {
        json!({
            "name": "api test",
            "source": include_str!("../../../examples/threshold.sm"),
            "strategy_file": "threshold.sm",
            "params": {"floor": 95, "ceiling": 105},
            "feed": feed,
        })
    }

    #[actix_web::test]
    async fn live_lifecycle_over_http() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        let l: Value = atest::call_and_read_body_json(&app, get("/api/live").to_request()).await;
        assert_eq!(l["deployments"], json!([]));
        assert_eq!(l["max_running"], live::LiveLimits::default().max_running);

        let feed = json!({"kind": "simulated", "generator": {"kind": "sine", "seed": 3, "vol": 0.004, "period": 40, "amplitude": 0.2}, "tick_ms": 20});
        let s: Value = atest::call_and_read_body_json(&app, post("/api/live", deploy_body(feed)).to_request()).await;
        assert_eq!(s["status"], "running", "{s}");
        let id = s["id"].as_str().unwrap().to_owned();

        // wait for some bars, then read the detail with cursors
        let mut n = 0;
        for _ in 0..300 {
            let d: Value = atest::call_and_read_body_json(&app, get(&format!("/api/live/{id}")).to_request()).await;
            n = d["summary"]["bars"].as_u64().unwrap();
            if n >= 5 { break; }
            actix_web::rt::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(n >= 5);
        let d: Value = atest::call_and_read_body_json(&app, get(&format!("/api/live/{id}?bars_from={n}&after_seq=1000000")).to_request()).await;
        assert_eq!(d["series"]["from"], n);
        assert_eq!(d["events"], json!([]));
        assert!(d["processes"][0]["states"].is_array());
        let src: Value = atest::call_and_read_body_json(&app, get(&format!("/api/live/{id}/source")).to_request()).await;
        assert!(src["source"].as_str().unwrap().contains("machine Threshold"));
        assert_eq!(src["strategy_file"], "threshold.sm");

        let r: Value = atest::call_and_read_body_json(&app, post(&format!("/api/live/{id}/pause"), json!({})).to_request()).await;
        assert_eq!(r["status"], "paused");
        let r: Value = atest::call_and_read_body_json(&app, post(&format!("/api/live/{id}/resume"), json!({})).to_request()).await;
        assert_eq!(r["status"], "running");
        let lim = atest::TestRequest::put().uri(&format!("/api/live/{id}/limits")).insert_header((header::HOST, "localhost")).set_json(json!({"max_drawdown_pct": 15.0, "max_position_value": null})).to_request();
        let r: Value = atest::call_and_read_body_json(&app, lim).await;
        assert_eq!(r["id"], id);
        let d: Value = atest::call_and_read_body_json(&app, get(&format!("/api/live/{id}")).to_request()).await;
        assert_eq!(d["limits"]["max_drawdown_pct"], 15.0);

        // deleting a running deployment is a conflict; stopping then deleting works
        let del = atest::TestRequest::delete().uri(&format!("/api/live/{id}")).insert_header((header::HOST, "localhost")).to_request();
        assert_eq!(atest::call_service(&app, del).await.status(), StatusCode::CONFLICT);
        let r: Value = atest::call_and_read_body_json(&app, post(&format!("/api/live/{id}/stop"), json!({"flatten": true})).to_request()).await;
        assert_eq!(r["status"], "stopped");
        let del = atest::TestRequest::delete().uri(&format!("/api/live/{id}")).insert_header((header::HOST, "localhost")).to_request();
        assert_eq!(atest::call_service(&app, del).await.status(), StatusCode::OK);
        assert_eq!(atest::call_service(&app, get(&format!("/api/live/{id}")).to_request()).await.status(), StatusCode::NOT_FOUND);
        st.live.shutdown();
    }

    #[actix_web::test]
    async fn paper_runs_over_http() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        // Without a database there is nothing to list yet, and nothing to read.
        let p: Value = atest::call_and_read_body_json(&app, get("/api/paper").to_request()).await;
        assert_eq!((p["runs"].clone(), p["storage"].clone(), p["paper_only"].clone()), (json!([]), Value::Null, json!(false)));
        assert!(p["default_strategy"]["source"].as_str().unwrap().contains("machine"));
        assert_eq!(atest::call_service(&app, get("/api/paper/x").to_request()).await.status(), StatusCode::CONFLICT);
        assert_eq!(atest::call_service(&app, get("/paper.js").to_request()).await.status(), StatusCode::OK);

        st.live.set_results(Arc::new(crate::paper::PaperResults::in_memory()));
        let prices: Vec<String> = (0..30).map(|i| format!("{}", 100 + (i % 7) * 2 - 6)).collect();
        let feed = json!({"kind": "replay", "data": {"source": "csv", "csv": format!("close\n{}", prices.join("\n"))}, "tick_ms": 20});
        let mut body = deploy_body(feed);
        body["paper"] = json!(true);
        let s: Value = atest::call_and_read_body_json(&app, post("/api/live", body).to_request()).await;
        assert_eq!(s["paper"], true, "{s}");
        let id = s["id"].as_str().unwrap().to_owned();
        let mut days = 0;
        for _ in 0..500 {
            let p: Value = atest::call_and_read_body_json(&app, get("/api/paper").to_request()).await;
            days = p["runs"][0]["days"].as_u64().unwrap_or(0);
            if days >= 30 { break; }
            actix_web::rt::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(days, 30);
        let r: Value = atest::call_and_read_body_json(&app, get(&format!("/api/paper/{id}")).to_request()).await;
        assert_eq!(r["labels"].as_array().unwrap().len(), 30);
        assert_eq!(r["buy_hold"].as_array().unwrap().len(), 30);
        assert_eq!(r["summary"]["deployed"], true);
        assert!(!r["fills"].as_array().unwrap().is_empty(), "the threshold strategy trades on these prices");

        // Results stay until the deployment is gone and they are deleted on purpose.
        assert_eq!(atest::call_service(&app, delete_at(&format!("/api/paper/{id}")).to_request()).await.status(), StatusCode::CONFLICT);
        let _ = atest::call_service(&app, post(&format!("/api/live/{id}/stop"), json!({})).to_request()).await;
        assert_eq!(atest::call_service(&app, delete_at(&format!("/api/live/{id}")).to_request()).await.status(), StatusCode::OK);
        let r: Value = atest::call_and_read_body_json(&app, get(&format!("/api/paper/{id}")).to_request()).await;
        assert_eq!(r["summary"]["deployed"], false);
        assert_eq!(atest::call_service(&app, delete_at(&format!("/api/paper/{id}")).to_request()).await.status(), StatusCode::OK);
        assert_eq!(atest::call_service(&app, get(&format!("/api/paper/{id}")).to_request()).await.status(), StatusCode::NOT_FOUND);
        st.live.shutdown();
    }

    #[actix_web::test]
    async fn live_rejects_bad_requests_and_cross_site_writes() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let app = app!(st);
        // invalid strategy -> 400 with the message
        let mut body = deploy_body(json!({"kind": "simulated"}));
        body["source"] = json!("machine M {\n init { launch(p, A) }\n}");
        let r = atest::call_service(&app, post("/api/live", body).to_request()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let msg: Value = atest::read_body_json(r).await;
        assert!(msg["error"].as_str().unwrap().contains("syntax error on line 2"), "{msg}");
        // A provider without its key, or one that does not exist, is a clear 400, not a crash
        std::env::remove_var("TWELVEDATA_API_KEY");
        let r = atest::call_service(&app, post("/api/live", deploy_body(json!({"kind": "twelve_data", "symbols": ["AAPL"]}))).to_request()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = atest::call_service(&app, post("/api/live", deploy_body(json!({"kind": "data", "provider": "tradier", "symbols": ["AAPL"], "bar_size": "5min"}))).to_request()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let msg: Value = atest::read_body_json(r).await;
        assert!(msg["error"].as_str().unwrap().contains("import its mapping"), "nothing is built in: {msg}");
        let tradier: Value = serde_json::from_str(&std::fs::read_to_string(format!("{}/../../examples/data-providers/tradier.json", env!("CARGO_MANIFEST_DIR"))).unwrap()).unwrap();
        assert_eq!(atest::call_service(&app, post("/api/data-providers/import", tradier).to_request()).await.status(), StatusCode::OK);
        let r = atest::call_service(&app, post("/api/live", deploy_body(json!({"kind": "data", "provider": "tradier", "symbols": ["AAPL"], "bar_size": "5min"}))).to_request()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let msg: Value = atest::read_body_json(r).await;
        assert!(msg["error"].as_str().unwrap().contains("TRADIER_TOKEN"), "{msg}");
        let r = atest::call_service(&app, post("/api/live", deploy_body(json!({"kind": "data", "provider": "nope", "symbols": ["AAPL"]}))).to_request()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        // unknown deployment / action
        assert_eq!(atest::call_service(&app, post("/api/live/nope/pause", json!({})).to_request()).await.status(), StatusCode::NOT_FOUND);

        let s: Value = atest::call_and_read_body_json(&app, post("/api/live", deploy_body(json!({"kind": "simulated", "tick_ms": 3600000}))).to_request()).await;
        let id = s["id"].as_str().unwrap();
        assert_eq!(atest::call_service(&app, post(&format!("/api/live/{id}/explode"), json!({})).to_request()).await.status(), StatusCode::NOT_FOUND);

        // CSRF: a "simple" cross-site POST (text/plain, no preflight) is refused...
        let plain = atest::TestRequest::post().uri(&format!("/api/live/{id}/stop")).insert_header((header::HOST, "127.0.0.1:8787")).insert_header((header::CONTENT_TYPE, "text/plain")).set_payload("{}").to_request();
        assert_eq!(atest::call_service(&app, plain).await.status(), StatusCode::BAD_REQUEST);
        // ...and so is a JSON one that declares a foreign Origin.
        let foreign = atest::TestRequest::post().uri(&format!("/api/live/{id}/stop")).insert_header((header::HOST, "127.0.0.1:8787")).insert_header((header::ORIGIN, "http://evil.com")).set_json(json!({})).to_request();
        assert_eq!(atest::call_service(&app, foreign).await.status(), StatusCode::NOT_FOUND);
        let d: Value = atest::call_and_read_body_json(&app, get(&format!("/api/live/{id}")).to_request()).await;
        assert_eq!(d["summary"]["status"], "running", "neither request reached the deployment");
        // a same-origin one works
        let ok = atest::TestRequest::post().uri(&format!("/api/live/{id}/stop")).insert_header((header::HOST, "127.0.0.1:8787")).insert_header((header::ORIGIN, "http://127.0.0.1:8787")).set_json(json!({})).to_request();
        assert_eq!(atest::call_service(&app, ok).await.status(), StatusCode::OK);
        st.live.shutdown();
    }

    #[test]
    fn compiler_lines_become_positioned_diagnostics() {
        let d = compiler_diagnostics(&["strategy.sm:(3,7): syntax error: expected x".into(), "lint: `goto B` ...".into(), "weird output".into()]);
        assert_eq!(d.len(), 2);
        assert_eq!((d[0].line, d[0].col, d[0].message.as_str()), (3, 7, "syntax error: expected x"));
        assert_eq!((d[1].line, d[1].message.as_str()), (1, "weird output"));
    }

    #[test]
    fn seeds_only_an_empty_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        prepare_workspace(&ws).unwrap();
        assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 8, "eight example files, and no brokerage setups or market-data providers");
        std::fs::remove_file(ws.join("momentum.sm")).unwrap();
        prepare_workspace(&ws).unwrap();
        assert!(!ws.join("momentum.sm").exists(), "existing workspaces are left alone");
    }
}
