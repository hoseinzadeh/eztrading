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

/// Cursor's own address, which opens the app on the person's computer. Any program can claim an
/// address of this kind, so each one allowed is written out here.
const APP_LINKS: &[&str] = &["cursor://anysphere.cursor-mcp/oauth/callback"];

/// Whether the answer goes to an app on the person's own computer.
fn this_computer(u: &Url) -> bool {
    loopback(u) || APP_LINKS.contains(&u.as_str())
}

/// An address the browser may be sent back to: a web site over HTTPS, or an app on the person's
/// own computer.
fn redirect(text: &str) -> Option<Url> {
    let u = Url::parse(text).ok()?;
    if APP_LINKS.contains(&text) {
        return Some(u);
    }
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
    // Some apps list every address they might use. The ones Studio will not send anyone to are
    // left out, and the reply says which were kept.
    let redirects: Vec<String> = r.redirect_uris.into_iter().filter(|u| redirect(u).is_some()).collect();
    if redirects.is_empty() {
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_redirect_uri", "redirect addresses must be https, or http on localhost");
    }
    let at = now();
    match auth.accounts.register_app(&r.client_name, redirects.clone(), at) {
        Ok(id) => HttpResponse::Created().insert_header((header::CACHE_CONTROL, "no-store")).json(json!({
            "client_id": id,
            "client_id_issued_at": at,
            "client_name": r.client_name,
            "redirect_uris": redirects,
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

/// Whether the person is offered practice bots. An app that names no permission of ours (some
/// send a word of their own, such as `mcp`) leaves the choice to the person.
fn wants_bots(a: &Ask) -> bool {
    let asked: Vec<&str> = a.scope.as_deref().unwrap_or_default().split_whitespace().collect();
    asked.contains(&BOTS) || !asked.contains(&STRATEGIES)
}

/// What the consent page shows.
async fn asked(auth: web::Data<Arc<Auth>>, req: HttpRequest, a: web::Json<Ask>) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    match check(&auth, &req, &a) {
        Ok((client, back)) => HttpResponse::Ok().json(json!({
            "app": client.name,
            "site": back.host_str(),
            "this_computer": this_computer(&back),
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

#[cfg(test)]
mod tests {
    use super::super::{gate, COOKIE};
    use super::*;
    use crate::accounts::Accounts;
    use crate::server;
    use crate::workspace::{self, Shared};
    use actix_web::cookie::Cookie;
    use actix_web::{middleware::from_fn, test as atest, App};
    use openssl::sha::sha256;
    use std::path::{Path, PathBuf};

    const HOST: &str = "127.0.0.1:8787";
    const BACK: &str = "https://app.example/callback";
    const VERIFIER: &str = "a-verifier-that-is-long-enough-to-be-one-0123456789";

    fn shared() -> Shared {
        Shared {
            checker: Arc::new(ezt_agent::compiler::Checker::new(PathBuf::from("none"), PathBuf::from("none"))),
            stdlib: String::new(),
            allowed_hosts: vec![],
            settings_writable: true,
            settings_token: None,
            no_ai: true,
            cluster: crate::cluster::Cluster::new(None),
            db: None,
        }
    }

    fn challenge() -> String {
        crate::passkeys::encode(&sha256(VERIFIER.as_bytes()))
    }

    fn query(url: &str) -> std::collections::HashMap<String, String> {
        Url::parse(url).unwrap().query_pairs().into_owned().collect()
    }

    /// The text of a tool's answer, and whether it failed.
    fn said(v: &Value) -> (String, bool) {
        (v["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{v}")).to_owned(), v["result"]["isError"] == json!(true))
    }

    #[actix_web::test]
    async fn an_app_signs_in_and_does_only_what_the_person_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let (r, s) = (root.clone(), shared());
        let owner = web::Data::new(web::block(move || workspace::open("owner", &r, &s)).await.unwrap().unwrap());
        let auth = Auth::new(Accounts::open(&root).unwrap(), &root, owner.clone(), Box::new(move |n: &str, d: &Path| workspace::open(n, d, &shared())));
        let app = atest::init_service(App::new().wrap(from_fn(gate)).app_data(web::Data::new(auth.clone())).configure(super::super::routes).configure(|c| server::configure(c, owner.clone()))).await;

        // Sends a request; gives the status, the body and the headers.
        macro_rules! send {
            ($req:expr) => {{
                let res = atest::call_service(&app, $req.insert_header((header::HOST, HOST)).peer_addr("127.0.0.1:5000".parse().unwrap()).to_request()).await;
                let (status, headers) = (res.status(), res.headers().clone());
                let cookie = res.response().cookies().find(|c| c.name() == COOKIE).map(Cookie::into_owned);
                let bytes = atest::read_body(res).await;
                (status, serde_json::from_slice::<Value>(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())), headers, cookie)
            }};
        }
        macro_rules! post {
            ($path:expr, $cookie:expr, $body:expr) => {{
                let cookie: Option<&Cookie<'static>> = $cookie;
                let mut req = atest::TestRequest::post().uri($path).set_json($body);
                if let Some(c) = cookie {
                    req = req.cookie(c.clone());
                }
                send!(req)
            }};
        }
        macro_rules! rpc {
            ($token:expr, $method:expr, $params:expr) => {
                send!(atest::TestRequest::post().uri("/mcp").insert_header((header::AUTHORIZATION, format!("Bearer {}", $token))).set_json(json!({ "jsonrpc": "2.0", "id": 1, "method": $method, "params": $params })))
            };
        }
        macro_rules! tool {
            ($token:expr, $name:expr, $args:expr) => {
                said(&rpc!($token, "tools/call", json!({ "name": $name, "arguments": $args })).1)
            };
        }
        macro_rules! tokens {
            ($form:expr) => {
                send!(atest::TestRequest::post().uri("/connect/token").set_form($form))
            };
        }

        // Without a token the app is told where to look, and finds its way from there.
        let (status, _, headers, _) = post!("/mcp", None, json!({}));
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let how = headers.get(header::WWW_AUTHENTICATE).unwrap().to_str().unwrap();
        assert!(how.contains(&format!("resource_metadata=\"http://{HOST}/.well-known/oauth-protected-resource/mcp\"")), "{how}");
        let doc = send!(atest::TestRequest::get().uri("/.well-known/oauth-protected-resource/mcp")).1;
        assert_eq!((doc["resource"].as_str(), doc["authorization_servers"][0].as_str()), (Some("http://127.0.0.1:8787/mcp"), Some("http://127.0.0.1:8787")));
        let doc = send!(atest::TestRequest::get().uri("/.well-known/oauth-authorization-server")).1;
        assert_eq!(doc["code_challenge_methods_supported"], json!(["S256"]));

        // It registers. An address that would leak the code is refused.
        for bad in ["http://app.example/callback", "javascript:alert(1)", "https://a@app.example/", "myapp://x", "cursor://anysphere.cursor-mcp/other", "cursor://evil/oauth/callback"] {
            assert_eq!(post!("/connect/register", None, json!({ "client_name": "Bad", "redirect_uris": [bad] })).0, StatusCode::BAD_REQUEST, "{bad}");
        }
        let (status, client, ..) = post!("/connect/register", None, json!({ "client_name": "Helper", "redirect_uris": [BACK], "token_endpoint_auth_method": "none" }));
        assert_eq!(status, StatusCode::CREATED);
        let client = client["client_id"].as_str().unwrap().to_owned();
        let ask = json!({ "response_type": "code", "client_id": client, "redirect_uri": BACK, "code_challenge": challenge(), "code_challenge_method": "S256", "state": "s&1", "resource": "http://127.0.0.1:8787/mcp", "scope": "strategies practice-bots" });
        let changed = |key: &str, value: Value| {
            let mut a = ask.clone();
            a[key] = value;
            a
        };

        // Only a signed-in person can answer, and only for a request that adds up.
        assert_eq!(send!(atest::TestRequest::get().uri("/connect?client_id=x")).0, StatusCode::OK);
        assert_eq!(post!("/api/connect/ask", None, &ask).0, StatusCode::UNAUTHORIZED);
        assert_eq!(post!("/api/connect/answer", None, changed("allow", json!(true))).0, StatusCode::UNAUTHORIZED);
        let ann = post!("/api/auth/setup", None, json!({ "username": "ann", "password": "ann's password" })).3.unwrap();
        assert_eq!(post!("/api/auth/users", Some(&ann), json!({ "username": "bob", "password": "bob's password" })).0, StatusCode::OK);
        let bob = post!("/api/auth/login", None, json!({ "username": "bob", "password": "bob's password" })).3.unwrap();
        for (key, value) in [("client_id", "x"), ("redirect_uri", "https://evil.example/"), ("code_challenge_method", "plain"), ("code_challenge", ""), ("response_type", "token"), ("resource", "https://other.example/mcp")] {
            assert_eq!(post!("/api/connect/ask", Some(&bob), changed(key, json!(value))).0, StatusCode::BAD_REQUEST, "{key}");
        }
        let about = post!("/api/connect/ask", Some(&bob), &ask).1;
        assert_eq!(about, json!({ "app": "Helper", "site": "app.example", "this_computer": false, "account": "bob", "bots": true }));
        let no = post!("/api/connect/answer", Some(&bob), changed("allow", json!(false))).1;
        let no = query(no["go"].as_str().unwrap());
        assert_eq!((no["error"].as_str(), no["state"].as_str(), no["iss"].as_str()), ("access_denied", "s&1", "http://127.0.0.1:8787"));

        // Connects the app to an account; gives its tokens.
        macro_rules! connect {
            ($cookie:expr, $bots:expr) => {{
                let mut a = changed("allow", json!(true));
                a["bots"] = json!($bots);
                let go = post!("/api/connect/answer", Some($cookie), a).1;
                let go = go["go"].as_str().unwrap().to_owned();
                assert!(go.starts_with("https://app.example/callback?"), "{go}");
                let code = query(&go)["code"].clone();
                let form = |verifier: &str| json!({ "grant_type": "authorization_code", "code": code, "client_id": client, "redirect_uri": BACK, "code_verifier": verifier, "resource": "http://127.0.0.1:8787/mcp" });
                let (status, t, ..) = tokens!(form(VERIFIER));
                assert_eq!(status, StatusCode::OK, "{t}");
                t
            }};
        }
        let text = |t: &Value, key: &str| t[key].as_str().unwrap().to_owned();
        let t = connect!(&bob, true);
        assert_eq!((t["token_type"].as_str(), t["scope"].as_str()), (Some("Bearer"), Some("strategies practice-bots")));
        let token = text(&t, "access_token");

        // The app's token opens /mcp only; the browser's session does not open it.
        assert_eq!(rpc!(token, "ping", json!({})).0, StatusCode::OK);
        for path in ["/api/files", "/api/settings", "/api/connect/apps", "/api/auth/users"] {
            let req = atest::TestRequest::get().uri(path).insert_header((header::AUTHORIZATION, format!("Bearer {token}")));
            assert_eq!(send!(req).0, StatusCode::UNAUTHORIZED, "{path}");
        }
        assert_eq!(post!("/mcp", Some(&ann), json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" })).0, StatusCode::UNAUTHORIZED);
        let foreign = atest::TestRequest::post().uri("/mcp").insert_header((header::AUTHORIZATION, format!("Bearer {token}"))).insert_header((header::ORIGIN, "https://evil.example"));
        assert_eq!(send!(foreign.set_json(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))).0, StatusCode::FORBIDDEN);

        // It works in the account of the person who allowed it, and in no other.
        assert_eq!(send!(atest::TestRequest::put().uri("/api/files/anns.sm").cookie(ann.clone()).set_json(json!({ "content": "// private" }))).0, StatusCode::OK);
        let example = crate::builtins::BUILTINS[0].source;
        let (saved, failed) = tool!(token, "write_strategy", json!({ "name": "mine.sm", "content": example }));
        assert!(!failed && saved.contains("mine.sm"), "{saved}");
        let (list, _) = tool!(token, "list_strategies", json!({}));
        assert!(list.contains("mine.sm") && !list.contains("anns.sm"), "{list}");
        assert!(tool!(token, "read_strategy", json!({ "name": "anns.sm" })).1);
        assert!(tool!(token, "read_strategy", json!({ "name": "../../anns.sm" })).1);
        assert!(std::fs::read_to_string(root.join(".users/bob/mine.sm")).is_ok());

        // A person can allow less: then there is no tool to start or stop a bot.
        let less = connect!(&ann, false);
        assert_eq!(less["scope"], "strategies");
        let less_token = text(&less, "access_token");
        let names = |v: &Value| v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert!(names(&rpc!(token, "tools/list", json!({})).1).contains(&"start_bot".to_owned()));
        let few = names(&rpc!(less_token, "tools/list", json!({})).1);
        assert!(few.contains(&"backtest".to_owned()) && !few.contains(&"start_bot".to_owned()) && !few.contains(&"control_bot".to_owned()), "{few:?}");
        assert!(tool!(less_token, "start_bot", json!({ "name": "x", "source": example })).1);
        // The app cannot ask for more than it asked at the start.
        for (scope, bots) in [("strategies", false), ("strategies openid", false), ("mcp", true), ("", true)] {
            assert_eq!(post!("/api/connect/ask", Some(&ann), changed("scope", json!(scope))).1["bots"], json!(bots), "{scope}");
        }

        // Cursor lists every address it might use; one that is unusable is left out, not all.
        let cursor = ["cursor://anysphere.cursor-mcp/oauth/callback", "https://www.cursor.com/agents/mcp/oauth/callback", "http://localhost:8787/callback"];
        let mut listed = cursor.to_vec();
        listed.push("javascript:alert(1)");
        let (status, reg, ..) = post!("/connect/register", None, json!({ "client_name": "Cursor", "redirect_uris": listed, "token_endpoint_auth_method": "none" }));
        assert_eq!((status, &reg["redirect_uris"]), (StatusCode::CREATED, &json!(cursor)));
        for (back, here) in cursor.iter().zip([true, false, true]) {
            let mut a = changed("client_id", reg["client_id"].clone());
            a["redirect_uri"] = json!(back);
            assert_eq!(post!("/api/connect/ask", Some(&ann), &a).1["this_computer"], json!(here), "{back}");
            a["allow"] = json!(true);
            let go = post!("/api/connect/answer", Some(&ann), a).1;
            assert!(go["go"].as_str().unwrap().starts_with(&format!("{back}?code=")), "{go}");
        }
        assert_eq!(post!("/api/connect/ask", Some(&ann), json!({ "response_type": "code", "client_id": reg["client_id"], "redirect_uri": "javascript:alert(1)", "code_challenge": challenge(), "code_challenge_method": "S256" })).0, StatusCode::BAD_REQUEST);

        // Renewing gives new tokens; everyone sees and ends only their own connections.
        let renew = |token: String| json!({ "grant_type": "refresh_token", "refresh_token": token, "client_id": client });
        let (status, next, ..) = tokens!(renew(text(&t, "refresh_token")));
        assert_eq!(status, StatusCode::OK);
        let next_token = text(&next, "access_token");
        assert_ne!(next_token, token);
        assert_eq!(rpc!(next_token, "ping", json!({})).0, StatusCode::OK);
        assert_eq!(tokens!(json!({ "grant_type": "password" })).1["error"], "unsupported_grant_type");
        assert_eq!(tokens!(renew("ezr_nonsense".into())).1["error"], "invalid_grant");
        let bobs = send!(atest::TestRequest::get().uri("/api/connect/apps").cookie(bob.clone())).1;
        assert_eq!((bobs["address"].as_str(), bobs["apps"].as_array().unwrap().len(), bobs["apps"][0]["name"].as_str()), (Some("http://127.0.0.1:8787/mcp"), 1, Some("Helper")));
        let end = format!("/api/connect/apps/{}", bobs["apps"][0]["id"].as_str().unwrap());
        send!(atest::TestRequest::delete().uri(&end).cookie(ann.clone()));
        assert_eq!(rpc!(next_token, "ping", json!({})).0, StatusCode::OK);
        assert_eq!(send!(atest::TestRequest::delete().uri(&end).cookie(bob.clone())).0, StatusCode::OK);
        assert_eq!(rpc!(next_token, "ping", json!({})).0, StatusCode::UNAUTHORIZED);
        assert_eq!(tokens!(renew(text(&next, "refresh_token"))).1["error"], "invalid_grant");

        // Removing an account ends its connections.
        let again = text(&connect!(&bob, true), "access_token");
        assert_eq!(send!(atest::TestRequest::delete().uri("/api/auth/users/bob").cookie(ann.clone())).0, StatusCode::OK);
        assert_eq!(rpc!(again, "ping", json!({})).0, StatusCode::UNAUTHORIZED);
        assert_eq!(rpc!(less_token, "ping", json!({})).0, StatusCode::OK);
    }

    #[test]
    fn an_app_on_this_computer_may_change_its_port_only() {
        let client = Client { name: "Terminal".into(), redirects: vec!["http://localhost:1234/callback".into(), BACK.into()], created: 0 };
        assert!(registered(&client, "http://localhost:9999/callback") && registered(&client, BACK));
        for other in ["http://localhost:9999/other", "http://127.0.0.1:9999/callback", "https://app.example:444/callback", "https://app.example/callback?x=1", "http://localhost.evil.example/callback"] {
            assert!(!registered(&client, other), "{other}");
        }
    }
}
