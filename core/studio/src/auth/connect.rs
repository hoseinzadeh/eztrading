//! Lets AI apps (Claude, ChatGPT and others) sign in to use this Studio over MCP, the way the
//! MCP specification describes: OAuth 2.1 with PKCE, for apps without a secret of their own.
//!
//! 1. The app asks for `/mcp`, is refused, and finds the documents under `/.well-known/`.
//! 2. It registers itself at `/connect/register`.
//! 3. It opens `/connect` in the person's browser. The page says which app asks, where the
//!    person will be sent back to and what the app may do; signing in to Studio comes first.
//! 4. If the person allows it, the browser goes back to the app with a one-time code, which the
//!    app swaps for tokens at `/connect/token`.
//!
//! An access token opens `/mcp` and nothing else, and the browser's session cookie does not open
//! `/mcp`: neither can stand in for the other. The tokens are in [`crate::accounts::apps`], the
//! tools in `server/mcp.rs`.

use super::{address_of, asset, bad, done, now, signed_in, Auth};
use crate::accounts::apps::{Allowed, Client, Refused, Tokens, ACCESS_SECS};
use actix_web::http::{header, StatusCode};
use actix_web::{web, HttpRequest, HttpResponse};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

const PAGE: &str = include_str!("../../assets/connect.html");
const PAGE_JS: &str = include_str!("../../assets/connect.js");

/// Where the MCP endpoint is.
pub(super) const MCP: &str = "/mcp";
const RESOURCE: &str = "/.well-known/oauth-protected-resource";
const SERVER: &str = "/.well-known/oauth-authorization-server";

/// Reading, writing, checking and testing strategies.
const STRATEGIES: &str = "strategies";
/// Starting and stopping practice bots.
const BOTS: &str = "practice-bots";

/// The parts of this that work without a Studio session.
pub(super) fn public(path: &str) -> bool {
    matches!(path, "/connect" | "/connect.js" | "/connect/token" | "/connect/register") || [RESOURCE, SERVER].iter().any(|p| path.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest == MCP))
}

/// The token in `Authorization: Bearer ...`.
pub(super) fn bearer(req: &HttpRequest) -> Option<&str> {
    let (kind, token) = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?.split_once(' ')?;
    kind.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Tells an app without a good token where to sign in.
pub(super) fn ask_to_sign_in(req: &HttpRequest) -> HttpResponse {
    let mut how = format!("Bearer resource_metadata=\"{}{RESOURCE}{MCP}\", scope=\"{STRATEGIES} {BOTS}\"", address_of(req));
    if bearer(req).is_some() {
        how.push_str(", error=\"invalid_token\"");
    }
    HttpResponse::Unauthorized().insert_header((header::WWW_AUTHENTICATE, how)).json(json!({ "error": "connect this app to your eztrading account first" }))
}

fn json_doc(v: Value) -> HttpResponse {
    HttpResponse::Ok().insert_header((header::CACHE_CONTROL, "no-store")).json(v)
}

async fn resource_doc(req: HttpRequest) -> HttpResponse {
    let base = address_of(&req);
    json_doc(json!({
        "resource": format!("{base}{MCP}"),
        "authorization_servers": [base],
        "scopes_supported": [STRATEGIES, BOTS],
        "bearer_methods_supported": ["header"],
        "resource_name": "EZTrading",
    }))
}

async fn server_doc(req: HttpRequest) -> HttpResponse {
    let base = address_of(&req);
    json_doc(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/connect"),
        "token_endpoint": format!("{base}/connect/token"),
        "registration_endpoint": format!("{base}/connect/register"),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        "authorization_response_iss_parameter_supported": true,
        "scopes_supported": [STRATEGIES, BOTS],
    }))
}

/// OAuth's form of an error.
fn oauth_error(status: StatusCode, error: &str, why: &str) -> HttpResponse {
    HttpResponse::build(status).insert_header((header::CACHE_CONTROL, "no-store")).json(json!({ "error": error, "error_description": why }))
}

fn loopback(u: &Url) -> bool {
    matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// An address the browser may be sent back to: a web site over HTTPS, or an app on the person's
/// own computer.
fn redirect(text: &str) -> Option<Url> {
    let u = Url::parse(text).ok()?;
    let ok = u.host_str().is_some() && u.username().is_empty() && u.password().is_none() && u.fragment().is_none() && (u.scheme() == "https" || (u.scheme() == "http" && loopback(&u)));
    ok.then_some(u)
}

/// Whether `asked` is one of the registered addresses. An app on the person's computer listens
/// on a port of the moment, so there the port may differ.
fn registered(client: &Client, asked: &str) -> bool {
    let without_port = |text: &str| {
        let mut u = redirect(text).filter(|u| u.scheme() == "http" && loopback(u))?;
        u.set_port(None).ok()?;
        Some(u)
    };
    client.redirects.iter().any(|r| r == asked || without_port(asked).is_some_and(|a| without_port(r) == Some(a)))
}

#[derive(Deserialize)]
struct Registration {
    #[serde(default)]
    client_name: String,
    redirect_uris: Vec<String>,
}

async fn register(auth: web::Data<Arc<Auth>>, body: web::Bytes) -> HttpResponse {
    let r: Registration = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return oauth_error(StatusCode::BAD_REQUEST, "invalid_client_metadata", &e.to_string()),
    };
    if r.redirect_uris.iter().any(|u| redirect(u).is_none()) {
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_redirect_uri", "redirect addresses must be https, or http on localhost");
    }
    let at = now();
    match auth.accounts.register_app(&r.client_name, r.redirect_uris.clone(), at) {
        Ok(id) => HttpResponse::Created().insert_header((header::CACHE_CONTROL, "no-store")).json(json!({
            "client_id": id,
            "client_id_issued_at": at,
            "client_name": r.client_name,
            "redirect_uris": r.redirect_uris,
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        })),
        Err(e) => oauth_error(StatusCode::BAD_REQUEST, "invalid_client_metadata", &e),
    }
}

/// What an app put in the address of the consent page.
#[derive(Deserialize)]
struct Ask {
    #[serde(default)]
    response_type: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

fn right_resource(resource: Option<&str>, req: &HttpRequest) -> bool {
    resource.is_none_or(|r| r.trim_end_matches('/') == format!("{}{MCP}", address_of(req)))
}

/// Who is asking and where the answer goes, or what is wrong with the request.
fn check(auth: &Auth, req: &HttpRequest, a: &Ask) -> Result<(Client, Url), String> {
    let client = auth.accounts.app_client(&a.client_id).ok_or("This app is not registered here any more. Remove the connection in the app and add it again.")?;
    if !registered(&client, &a.redirect_uri) {
        return Err("The app asks to be answered at an address it did not register, so nothing was allowed.".into());
    }
    let back = redirect(&a.redirect_uri).ok_or("The app's return address is not usable.")?;
    if a.response_type != "code" || a.code_challenge_method != "S256" || a.code_challenge.len() != 43 {
        return Err("The app's request is not one Studio understands (it needs a code with a PKCE S256 challenge).".into());
    }
    if !right_resource(a.resource.as_deref(), req) {
        return Err(format!("The app asks for another address. Use {}{MCP} in the app.", address_of(req)));
    }
    Ok((client, back))
}

fn wants_bots(a: &Ask) -> bool {
    a.scope.as_deref().is_none_or(|s| s.trim().is_empty() || s.split_whitespace().any(|x| x == BOTS))
}

/// What the consent page shows.
async fn asked(auth: web::Data<Arc<Auth>>, req: HttpRequest, a: web::Json<Ask>) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    match check(&auth, &req, &a) {
        Ok((client, back)) => HttpResponse::Ok().json(json!({
            "app": client.name,
            "site": back.host_str(),
            "this_computer": loopback(&back),
            "account": who.name,
            "bots": wants_bots(&a),
        })),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct Answer {
    #[serde(flatten)]
    ask: Ask,
    allow: bool,
    #[serde(default)]
    bots: bool,
}

/// The person's answer; gives the address to send the browser to.
async fn answer(auth: web::Data<Arc<Auth>>, req: HttpRequest, body: web::Json<Answer>) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    let Answer { ask, allow, bots } = body.into_inner();
    let (_, mut back) = match check(&auth, &req, &ask) {
        Ok(x) => x,
        Err(e) => return bad(e),
    };
    let site = back.host_str().unwrap_or("").to_owned();
    let result = if allow {
        let allowed = Allowed { client: &ask.client_id, redirect: &ask.redirect_uri, site: &site, challenge: &ask.code_challenge, bots: bots && wants_bots(&ask) };
        match auth.accounts.allow_app(&who.name, &allowed, now()) {
            Ok(code) => ("code", code),
            Err(e) => return bad(e),
        }
    } else {
        ("error", "access_denied".to_owned())
    };
    {
        let mut q = back.query_pairs_mut();
        q.append_pair(result.0, &result.1);
        if let Some(s) = &ask.state {
            q.append_pair("state", s);
        }
        q.append_pair("iss", &address_of(&req));
    }
    HttpResponse::Ok().insert_header((header::CACHE_CONTROL, "no-store")).json(json!({ "go": back.as_str() }))
}

#[derive(Deserialize)]
struct TokenAsk {
    #[serde(default)]
    grant_type: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    code_verifier: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    resource: Option<String>,
}

async fn token(auth: web::Data<Arc<Auth>>, req: HttpRequest, form: Result<web::Form<TokenAsk>, actix_web::Error>) -> HttpResponse {
    let f = match form {
        Ok(f) => f.into_inner(),
        Err(e) => return oauth_error(StatusCode::BAD_REQUEST, "invalid_request", &e.to_string()),
    };
    if !right_resource(f.resource.as_deref(), &req) {
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_target", "this sign-in is for this Studio's /mcp address only");
    }
    let a = &auth.accounts;
    let given = match f.grant_type.as_str() {
        "authorization_code" => a.app_tokens(&f.code, &f.client_id, &f.redirect_uri, &f.code_verifier, now()),
        "refresh_token" => a.renew_app(&f.refresh_token, &f.client_id, now()),
        _ => return oauth_error(StatusCode::BAD_REQUEST, "unsupported_grant_type", "use authorization_code or refresh_token"),
    };
    match given {
        Ok(Tokens { access, renew, bots }) => json_doc(json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": ACCESS_SECS,
            "refresh_token": renew,
            "scope": if bots { format!("{STRATEGIES} {BOTS}") } else { STRATEGIES.to_owned() },
        })),
        Err(Refused::Client) => oauth_error(StatusCode::UNAUTHORIZED, "invalid_client", "this app is not registered here"),
        Err(Refused::Grant(why)) => oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", why),
        Err(Refused::Failed(e)) => {
            eprintln!("warning: connecting an app: {e}");
            oauth_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "Studio could not save the connection")
        }
    }
}

/// For Settings: the address to give an app, and the apps that are connected.
async fn apps(auth: web::Data<Arc<Auth>>, req: HttpRequest) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    HttpResponse::Ok().json(json!({ "address": format!("{}{MCP}", address_of(&req)), "sign_in": true, "apps": auth.accounts.apps(&who.name, now()) }))
}

async fn disconnect(auth: web::Data<Arc<Auth>>, req: HttpRequest, id: web::Path<String>) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    auth.accounts.disconnect_app(&who.name, &id).map_or_else(bad, |()| done())
}

pub(super) fn routes(cfg: &mut web::ServiceConfig) {
    cfg.route(RESOURCE, web::get().to(resource_doc))
        .route("/.well-known/oauth-protected-resource/mcp", web::get().to(resource_doc))
        .route(SERVER, web::get().to(server_doc))
        .route("/.well-known/oauth-authorization-server/mcp", web::get().to(server_doc))
        // The page holds nothing: its script asks for the details with the session cookie, which
        // the browser leaves out when it comes from another site.
        .route("/connect", web::get().to(|| async { asset("text/html; charset=utf-8", PAGE) }))
        .route("/connect.js", web::get().to(|| async { asset("text/javascript; charset=utf-8", PAGE_JS) }))
        .route("/connect/register", web::post().to(register))
        .route("/connect/token", web::post().to(token))
        .route("/api/connect/ask", web::post().to(asked))
        .route("/api/connect/answer", web::post().to(answer))
        .route("/api/connect/apps", web::get().to(apps))
        .route("/api/connect/apps/{id}", web::delete().to(disconnect));
}
