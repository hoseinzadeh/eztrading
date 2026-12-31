//! Sign-in for Studio: a gate in front of every request, the `/api/auth/*` routes, and
//! one workspace per account.
//!
//! The first account (the owner) uses the workspace Studio was started with. Every other
//! account gets its own under `<workspace>/.users/<name>/`: strategies, settings, keys and
//! deployments of its own. Those workspaces cannot read the server's environment variables
//! and cannot trade real money.
//!
//! This separates people who trust each other. It is not a sandbox against a hostile user:
//! some settings can name files on the server.
//!
//! The owner's Settings (section [`config::ACCOUNTS`]) decide whether people may ask for an
//! account on the sign-in page (and whether it waits for approval), and which of the owner's
//! email notification channels sends password-reset links.
//!
//! AI apps sign in to `/mcp` with tokens of their own: see [`connect`].

mod connect;

use crate::accounts::{Accounts, NewPasskey, PasskeyReply, Who};
use crate::config;
use crate::passkeys::Site;
use crate::server::{self, AppState};
use actix_web::body::{BoxBody, EitherBody, MessageBody};
use actix_web::cookie::{time, Cookie, SameSite};
use actix_web::dev::{Extensions, ServiceRequest, ServiceResponse};
use actix_web::http::header;
use actix_web::middleware::Next;
use actix_web::{web, HttpMessage, HttpRequest, HttpResponse};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};

const COOKIE: &str = "ezt_session";
const LOGIN_HTML: &str = include_str!("../assets/login.html");
const LOGIN_JS: &str = include_str!("../assets/login.js");
const ACCOUNT_JS: &str = include_str!("../assets/account.js");

/// Builds the state of an account's own workspace. It may block (it restores deployments).
pub type Builder = Box<dyn Fn(&str, &Path) -> Result<AppState, String> + Send + Sync>;

pub struct Auth {
    pub accounts: Accounts,
    root: PathBuf,
    allowed_hosts: Vec<String>,
    owner: web::Data<AppState>,
    members: Mutex<HashMap<String, web::Data<AppState>>>,
    build: Builder,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Auth {
    pub fn new(accounts: Accounts, root: &Path, owner: web::Data<AppState>, build: Builder) -> Arc<Self> {
        config::register_accounts(&owner.settings);
        Arc::new(Self { accounts, root: root.to_owned(), allowed_hosts: owner.allowed_hosts.clone(), owner, members: Mutex::new(HashMap::new()), build })
    }

    fn members(&self) -> MutexGuard<'_, HashMap<String, web::Data<AppState>>> {
        self.members.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn workspace_of(&self, name: &str) -> PathBuf {
        self.root.join(".users").join(name)
    }

    /// Opens a member's workspace if it is not open yet. Blocks.
    pub fn open_workspace(&self, name: &str) -> Result<(), String> {
        let mut members = self.members();
        if !members.contains_key(name) {
            let state = (self.build)(name, &self.workspace_of(name)).map_err(|e| format!("cannot open the workspace of {name}: {e}"))?;
            members.insert(name.to_owned(), web::Data::new(state));
        }
        Ok(())
    }

    /// Opens every member's workspace, so their deployments resume at startup. Blocks.
    pub fn open_all(&self) -> Vec<String> {
        self.accounts.users().iter().filter(|u| !u.owner && !u.pending).filter_map(|u| self.open_workspace(&u.name).err()).collect()
    }

    /// The owner's workspace and every open one of the other accounts.
    pub fn workspaces(&self) -> Vec<web::Data<AppState>> {
        std::iter::once(self.owner.clone()).chain(self.members().values().cloned()).collect()
    }

    /// Stops the deployment threads of every member (their state is on disk).
    pub fn shutdown(&self) {
        for s in self.members().values() {
            s.live.shutdown();
        }
    }

    fn state_of(&self, name: &str, owner: bool) -> Option<web::Data<AppState>> {
        if owner {
            return Some(self.owner.clone());
        }
        self.members().get(name).cloned()
    }

    /// Stops a removed member's deployments and sets their files aside (nothing is deleted).
    fn close_workspace(&self, name: &str) {
        if let Some(s) = self.members().remove(name) {
            s.live.shutdown();
            // Records in the database stay with the account's database user, so a later account
            // with the same name would get them: remove them (files are set aside below).
            let reg = s.live.inference();
            if reg.in_database() {
                if let Err(e) = reg.clear() {
                    eprintln!("warning: could not remove the AI connections of {name}: {e}");
                }
            }
        }
        let dir = self.workspace_of(name);
        if dir.exists() {
            let _ = std::fs::rename(&dir, self.root.join(".users").join(format!(".removed-{name}-{}", now())));
        }
    }

    fn who(&self, req: &HttpRequest) -> Option<Who> {
        self.accounts.check(req.cookie(COOKIE)?.value(), now())
    }

    /// `off`, `approval` or `open`, from the owner's Settings.
    pub fn sign_up_policy(&self) -> &'static str {
        match self.owner.settings.str(config::ACCOUNTS, "sign_up").as_str() {
            "off" => "off",
            "open" => "open",
            _ => "approval",
        }
    }

    /// The owner's email channel that sends account emails, if one is set. `terminal` prints the
    /// emails in Studio's output instead, for trying Studio on your own computer: it works only
    /// for requests to `localhost`, so that a public Studio set this way offers no reset.
    fn email_channel(&self, req: &HttpRequest) -> Option<String> {
        let c = self.owner.settings.str(config::ACCOUNTS, "email_channel").trim().to_owned();
        if c.is_empty() || (c == config::TERMINAL && !local_request(req)) {
            return None;
        }
        Some(c)
    }

    /// Where links in emails point: the address in Settings, or the one this request came to
    /// (its host has passed the gate's check).
    fn site_url(&self, req: &HttpRequest) -> String {
        let set = self.owner.settings.str(config::ACCOUNTS, "site_url");
        if !set.trim().is_empty() {
            return set.trim().trim_end_matches('/').to_owned();
        }
        address_of(req)
    }

    /// Sends an account email in the background, so that the reply takes as long whoever it is
    /// for. Problems go to the server's log.
    fn mail(self: &Arc<Self>, req: &HttpRequest, to: String, title: String, message: String) {
        let Some(channel) = self.email_channel(req) else { return };
        if channel == config::TERMINAL {
            println!("--- account email (Settings > Accounts sends them to this terminal) ---\nTo: {to}\nSubject: {title}\n\n{message}---");
            return;
        }
        let notifier = self.owner.live.notifier().clone();
        let _ = std::thread::Builder::new().name("account-mail".into()).spawn(move || {
            if let Err(e) = notifier.send_email(&channel, &to, &title, &message) {
                eprintln!("warning: account email through the channel {channel} failed: {e}");
            }
        });
    }
}

/// The address of this Studio as the browser used it for `req`.
pub(crate) fn address_of(req: &HttpRequest) -> String {
    // The Host header, which was checked before any handler runs, and not X-Forwarded-Host, which a
    // client can set to send someone a link to another site.
    let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("localhost");
    let scheme = if req.connection_info().scheme() == "https" { "https" } else { "http" };
    format!("{scheme}://{host}")
}

/// Whether a request was made to this computer by its own name (`localhost`, 127.0.0.1 or ::1).
fn local_request(req: &HttpRequest) -> bool {
    let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let name = if let Some(rest) = host.strip_prefix('[') { rest.split(']').next().unwrap_or("") } else { host.split(':').next().unwrap_or("") };
    matches!(name, "localhost" | "127.0.0.1" | "::1")
}

fn refuse(status: actix_web::http::StatusCode, message: &str) -> HttpResponse<BoxBody> {
    HttpResponse::build(status).json(json!({ "error": message }))
}

fn asset(content_type: &'static str, body: &'static str) -> HttpResponse {
    HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, content_type))
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .insert_header(("X-Content-Type-Options", "nosniff"))
        .insert_header(("X-Frame-Options", "DENY"))
        .body(body)
}

/// What may be fetched without being signed in: the sign-in page and what it needs.
fn public(path: &str) -> bool {
    connect::public(path) || matches!(
        path,
        "/app.css"
            | "/login.js"
            | "/favicon.ico"
            | "/reset"
            // A brokerage's sign-in page sends the browser here, without the session cookie: the
            // page holds nothing, and what it asks for next does need the session.
            | "/broker-sign-in"
            | "/broker-sign-in.js"
            | "/api/auth/status"
            | "/api/auth/login"
            | "/api/auth/setup"
            | "/api/auth/signup"
            | "/api/auth/forgot"
            | "/api/auth/reset"
            | "/api/auth/passkey/start"
            | "/api/auth/passkey/finish"
    )
}

/// Runs before every request: lets only signed-in users (and, to `/mcp`, the apps they connected)
/// through, and hands the request the workspace of whoever sent it.
pub async fn gate<B: MessageBody + 'static>(auth: web::Data<Arc<Auth>>, mut req: ServiceRequest, next: Next<B>) -> Result<ServiceResponse<EitherBody<B, BoxBody>>, actix_web::Error> {
    use actix_web::http::StatusCode;
    let header_of = |name| req.headers().get(name).and_then(|v: &header::HeaderValue| v.to_str().ok());
    if !server::host_allowed(header_of(header::HOST), &auth.allowed_hosts) || !server::origin_allowed(header_of(header::ORIGIN), &auth.allowed_hosts) {
        connect::log_foreign(req.path(), header_of(header::ORIGIN));
        // MCP asks for this status; elsewhere nothing says that a Studio is here.
        let status = if req.path() == connect::MCP { StatusCode::FORBIDDEN } else { StatusCode::NOT_FOUND };
        return Ok(req.into_response(refuse(status, "not found")).map_into_right_body());
    }
    if req.path() == connect::MCP {
        // Only an app's own token opens this, and it opens nothing else.
        let Some(app) = connect::bearer(req.request()).and_then(|t| auth.accounts.app_access(t, now())) else {
            let reply = connect::ask_to_sign_in(req.request());
            return Ok(req.into_response(reply).map_into_right_body());
        };
        let Some(state) = auth.state_of(&app.user, app.owner) else {
            return Ok(req.into_response(refuse(StatusCode::SERVICE_UNAVAILABLE, "your workspace could not be opened; see the server's log")).map_into_right_body());
        };
        let mut data = Extensions::new();
        data.insert(state);
        req.add_data_container(Rc::new(data));
        req.extensions_mut().insert(app);
    } else if !public(req.path()) {
        let Some(who) = auth.who(req.request()) else {
            let reply = if req.path() == "/" { asset("text/html; charset=utf-8", LOGIN_HTML).map_into_boxed_body() } else { refuse(StatusCode::UNAUTHORIZED, "sign in first") };
            return Ok(req.into_response(reply).map_into_right_body());
        };
        let Some(state) = auth.state_of(&who.name, who.owner) else {
            return Ok(req.into_response(refuse(StatusCode::SERVICE_UNAVAILABLE, "your workspace could not be opened; see the server's log")).map_into_right_body());
        };
        let mut data = Extensions::new();
        data.insert(state);
        req.add_data_container(Rc::new(data));
        req.extensions_mut().insert(who);
    }
    next.call(req).await.map(ServiceResponse::map_into_left_body)
}

#[derive(Deserialize)]
struct Credentials {
    username: String,
    password: String,
    /// Optional when the owner adds someone.
    #[serde(default)]
    email: String,
}

#[derive(Deserialize)]
struct SignUp {
    username: String,
    email: String,
    password: String,
}

#[derive(Deserialize)]
struct Forgot {
    /// A username or an email address.
    account: String,
}

#[derive(Deserialize)]
struct ResetBody {
    token: String,
    password: String,
}

#[derive(Deserialize)]
struct EmailBody {
    password: String,
    email: String,
}

#[derive(Deserialize)]
struct NewPassword {
    current: String,
    new: String,
}

fn signed_in(req: &HttpRequest) -> Option<Who> {
    req.extensions().get::<Who>().cloned()
}

fn bad(message: String) -> HttpResponse {
    HttpResponse::BadRequest().json(json!({ "error": message }))
}

fn done() -> HttpResponse {
    HttpResponse::Ok().json(json!({ "ok": true }))
}

fn session_cookie(req: &HttpRequest, value: String, max_age: i64) -> Cookie<'static> {
    // Secure only behind HTTPS: a browser would drop it on plain http://127.0.0.1.
    let https = req.connection_info().scheme() == "https";
    Cookie::build(COOKIE, value).path("/").http_only(true).same_site(SameSite::Strict).secure(https).max_age(time::Duration::seconds(max_age)).finish()
}

/// Password hashing takes a moment, so it runs off the request thread.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    web::block(f).await.map_err(|e| e.to_string())?
}

fn agent_of(req: &HttpRequest) -> String {
    req.headers().get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned()
}

/// Answers a sign-in: the session cookie and who it is for, or why not.
fn signed_in_reply(auth: &Auth, req: &HttpRequest, result: Result<String, String>) -> HttpResponse {
    match result {
        Ok(token) => {
            let user = auth.accounts.check(&token, now()).map(|w| w.name);
            HttpResponse::Ok().cookie(session_cookie(req, token, crate::accounts::SESSION_MAX_SECS as i64)).json(json!({ "ok": true, "user": user }))
        }
        Err(e) => HttpResponse::Unauthorized().json(json!({ "error": e })),
    }
}

async fn start_session(auth: Arc<Auth>, req: &HttpRequest, c: Credentials) -> HttpResponse {
    let agent = agent_of(req);
    let a = auth.clone();
    let result = blocking(move || a.accounts.sign_in(&c.username, &c.password, &agent, now())).await;
    signed_in_reply(&auth, req, result)
}

/// The web site this request came from, which a passkey is tied to.
fn site_of(req: &HttpRequest) -> Result<Site, String> {
    Site::from_origin(req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()).ok_or("passkeys need a web page")?)
}

async fn passkey_start(auth: web::Data<Arc<Auth>>, req: HttpRequest) -> HttpResponse {
    match site_of(&req).and_then(|s| Ok((s, auth.accounts.challenge(None, now())?))) {
        Ok((site, challenge)) => HttpResponse::Ok().json(json!({ "challenge": challenge, "rpId": site.id })),
        Err(e) => bad(e),
    }
}

async fn passkey_finish(auth: web::Data<Arc<Auth>>, req: HttpRequest, body: web::Json<PasskeyReply>) -> HttpResponse {
    let result = site_of(&req).and_then(|site| auth.accounts.sign_in_with_passkey(&body, &site, &agent_of(&req), now()));
    signed_in_reply(&auth, &req, result)
}

async fn list_passkeys(auth: web::Data<Arc<Auth>>, req: HttpRequest) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    let list: Vec<_> = auth.accounts.passkeys(&who.name).into_iter().map(|p| json!({ "id": p.id, "name": p.name, "site": p.site, "created": p.created, "last_used": p.last_used })).collect();
    HttpResponse::Ok().json(json!({ "passkeys": list }))
}

async fn new_passkey_start(auth: web::Data<Arc<Auth>>, req: HttpRequest) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    match site_of(&req).and_then(|s| Ok((s, auth.accounts.challenge(Some(&who.name), now())?))) {
        Ok((site, challenge)) => HttpResponse::Ok().json(json!({
            "challenge": challenge,
            "rpId": site.id,
            "userId": crate::passkeys::encode(who.name.as_bytes()),
            "userName": who.name,
            "existing": auth.accounts.passkeys(&who.name).into_iter().map(|p| p.id).collect::<Vec<_>>(),
        })),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
struct AddPasskey {
    password: String,
    #[serde(flatten)]
    passkey: NewPasskey,
}

async fn add_passkey(auth: web::Data<Arc<Auth>>, req: HttpRequest, body: web::Json<AddPasskey>) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    let site = match site_of(&req) {
        Ok(s) => s,
        Err(e) => return bad(e),
    };
    let auth = auth.get_ref().clone();
    let b = body.into_inner();
    match blocking(move || auth.accounts.add_passkey(&who, &b.password, &b.passkey, &site, now())).await {
        Ok(()) => done(),
        Err(e) => bad(e),
    }
}

async fn remove_passkey(auth: web::Data<Arc<Auth>>, req: HttpRequest, id: web::Path<String>) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    auth.accounts.remove_passkey(&who.name, &id).map_or_else(bad, |()| done())
}

async fn status(auth: web::Data<Arc<Auth>>, req: HttpRequest) -> HttpResponse {
    let who = auth.who(&req);
    HttpResponse::Ok().json(json!({
        "setup": auth.accounts.is_empty(),
        "user": who.as_ref().map(|w| &w.name),
        "owner": who.as_ref().map(|w| w.owner),
        "email": who.as_ref().and_then(|w| auth.accounts.email_of(&w.name)),
        "sign_up": auth.sign_up_policy(),
        "reset": auth.email_channel(&req).is_some(),
    }))
}

/// Someone asks for an account on the sign-in page. With sign-up `open` they are signed in at
/// once; with `approval` the account waits for the owner, who is told by email if possible.
async fn sign_up(auth: web::Data<Arc<Auth>>, req: HttpRequest, body: web::Json<SignUp>) -> HttpResponse {
    let policy = auth.sign_up_policy();
    if policy == "off" {
        return HttpResponse::Forbidden().json(json!({ "error": "this Studio does not take sign-ups; ask its owner for an account" }));
    }
    let auth = auth.get_ref().clone();
    let b = body.into_inner();
    let pending = policy == "approval";
    let (a, name, email, password) = (auth.clone(), b.username.trim().to_lowercase(), b.email.trim().to_owned(), b.password.clone());
    let made = blocking(move || {
        a.accounts.sign_up(&name, &email, &password, pending, now())?;
        if !pending {
            a.open_workspace(&name).inspect_err(|_| {
                let _ = a.accounts.remove(&name);
            })?;
        }
        Ok(name)
    })
    .await;
    let name = match made {
        Ok(n) => n,
        Err(e) => return bad(e),
    };
    if pending {
        if let Some((_, owner_email)) = auth.accounts.owner_email() {
            let site = auth.site_url(&req);
            auth.mail(
                &req,
                owner_email,
                format!("eztrading: {name} asks for an account"),
                format!("{name} ({}) asked for an account on {site}.\n\nApprove or remove it under the account button: {site}/\n", b.email.trim()),
            );
        }
        return HttpResponse::Ok().json(json!({ "ok": true, "pending": true }));
    }
    start_session(auth, &req, Credentials { username: name, password: b.password, email: String::new() }).await
}

/// Emails a link to choose a new password. Answers the same whether or not the account exists.
async fn forgot(auth: web::Data<Arc<Auth>>, req: HttpRequest, body: web::Json<Forgot>) -> HttpResponse {
    if auth.email_channel(&req).is_none() {
        return bad("this Studio cannot send email yet; ask its owner to set a new password for you".into());
    }
    match auth.accounts.request_reset(&body.account, now()) {
        Ok(Some(m)) => {
            let site = auth.site_url(&req);
            let hours = crate::accounts::RESET_SECS / 3600;
            auth.mail(
                &req,
                m.email,
                "Choose a new eztrading password".into(),
                format!(
                    "Someone asked to reset the password of the eztrading account {} at {site}.\n\nChoose a new password here. The link works once, for {hours} hour(s):\n{site}/reset#{}\n\nIf it wasn't you, ignore this email: your password stays as it is.\n",
                    m.user, m.token
                ),
            );
        }
        Ok(None) => {}
        Err(e) => eprintln!("warning: password reset: {e}"),
    }
    HttpResponse::Ok().json(json!({ "ok": true, "message": "If that account has an email address, a link to choose a new password is on its way. It works for an hour." }))
}

/// Sets a new password with the token of a reset link, and signs in.
async fn reset(auth: web::Data<Arc<Auth>>, req: HttpRequest, body: web::Json<ResetBody>) -> HttpResponse {
    let a = auth.get_ref().clone();
    let agent = agent_of(&req);
    let b = body.into_inner();
    match blocking(move || a.accounts.reset_password(&b.token, &b.password, &agent, now())).await {
        Ok(token) => signed_in_reply(&auth, &req, Ok(token)),
        Err(e) => bad(e),
    }
}

/// Sets or clears the signed-in account's email address (needs its password).
async fn set_email(auth: web::Data<Arc<Auth>>, req: HttpRequest, body: web::Json<EmailBody>) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    let auth = auth.get_ref().clone();
    let b = body.into_inner();
    match blocking(move || auth.accounts.set_email(&who, &b.password, &b.email)).await {
        Ok(()) => done(),
        Err(e) => bad(e),
    }
}

/// Creates the first account. Only from this computer, and only while there is none.
async fn setup(auth: web::Data<Arc<Auth>>, req: HttpRequest, body: web::Json<Credentials>) -> HttpResponse {
    if !req.peer_addr().is_some_and(|a| a.ip().is_loopback()) {
        return HttpResponse::Forbidden().json(json!({ "error": "create the first account from the computer Studio runs on" }));
    }
    let auth = auth.get_ref().clone();
    let c = body.into_inner();
    let (a, name, password) = (auth.clone(), c.username.clone(), c.password.clone());
    if let Err(e) = blocking(move || a.accounts.create_first(&name, &password, now())).await {
        return bad(e);
    }
    start_session(auth, &req, c).await
}

async fn login(auth: web::Data<Arc<Auth>>, req: HttpRequest, body: web::Json<Credentials>) -> HttpResponse {
    start_session(auth.get_ref().clone(), &req, body.into_inner()).await
}

async fn logout(auth: web::Data<Arc<Auth>>, req: HttpRequest) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return done() };
    if let Err(e) = auth.accounts.end_session(&who.name, &who.session) {
        return bad(e);
    }
    HttpResponse::Ok().cookie(session_cookie(&req, String::new(), 0)).json(json!({ "ok": true }))
}

async fn change_password(auth: web::Data<Arc<Auth>>, req: HttpRequest, body: web::Json<NewPassword>) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    let auth = auth.get_ref().clone();
    let b = body.into_inner();
    match blocking(move || auth.accounts.change_password(&who, &b.current, &b.new)).await {
        Ok(()) => done(),
        Err(e) => bad(e),
    }
}

async fn sessions(auth: web::Data<Arc<Auth>>, req: HttpRequest) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    HttpResponse::Ok().json(json!({ "sessions": auth.accounts.sessions(&who, now()) }))
}

async fn end_session(auth: web::Data<Arc<Auth>>, req: HttpRequest, id: web::Path<String>) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    auth.accounts.end_session(&who.name, &id).map_or_else(bad, |()| done())
}

async fn end_others(auth: web::Data<Arc<Auth>>, req: HttpRequest) -> HttpResponse {
    let Some(who) = signed_in(&req) else { return HttpResponse::Unauthorized().finish() };
    auth.accounts.end_other_sessions(&who.name, &who.session).map_or_else(bad, |()| done())
}

fn owner_only(req: &HttpRequest) -> Result<(), HttpResponse> {
    match signed_in(req) {
        Some(w) if w.owner => Ok(()),
        _ => Err(HttpResponse::Forbidden().json(json!({ "error": "only the owner can manage accounts" }))),
    }
}

async fn users(auth: web::Data<Arc<Auth>>, req: HttpRequest) -> HttpResponse {
    if let Err(r) = owner_only(&req) {
        return r;
    }
    HttpResponse::Ok().json(json!({ "users": auth.accounts.users() }))
}

async fn add_user(auth: web::Data<Arc<Auth>>, req: HttpRequest, body: web::Json<Credentials>) -> HttpResponse {
    if let Err(r) = owner_only(&req) {
        return r;
    }
    let auth = auth.get_ref().clone();
    let c = body.into_inner();
    let result = blocking(move || {
        auth.accounts.create_with_email(&c.username, &c.password, Some(c.email.as_str()), now())?;
        auth.open_workspace(&c.username).inspect_err(|_| {
            let _ = auth.accounts.remove(&c.username);
        })
    })
    .await;
    result.map_or_else(bad, |()| done())
}

/// Lets in an account that waits for approval, and tells its owner by email if possible.
async fn approve_user(auth: web::Data<Arc<Auth>>, req: HttpRequest, name: web::Path<String>) -> HttpResponse {
    if let Err(r) = owner_only(&req) {
        return r;
    }
    let a = auth.get_ref().clone();
    let name = name.into_inner();
    let n = name.clone();
    let result = blocking(move || {
        if !a.accounts.users().iter().any(|u| u.name == n && u.pending) {
            return Err(format!("{n} is not waiting for approval"));
        }
        // The workspace first: an approved account must have one to sign in to.
        a.open_workspace(&n)?;
        a.accounts.approve(&n)
    })
    .await;
    if let Err(e) = result {
        return bad(e);
    }
    if let Some(email) = auth.accounts.email_of(&name) {
        let site = auth.site_url(&req);
        auth.get_ref().mail(&req, email, "Your eztrading account is ready".into(), format!("The owner approved your account {name}. Sign in at {site}/\n"));
    }
    done()
}

async fn remove_user(auth: web::Data<Arc<Auth>>, req: HttpRequest, name: web::Path<String>) -> HttpResponse {
    if let Err(r) = owner_only(&req) {
        return r;
    }
    let auth = auth.get_ref().clone();
    let name = name.into_inner();
    let result = blocking(move || {
        auth.accounts.remove(&name)?;
        auth.close_workspace(&name);
        if auth.owner.cluster.configured() {
            if let Err(e) = auth.owner.cluster.stop_account_bots(&name) {
                eprintln!("warning: could not stop the cluster bots of {name}: {e}");
            }
        }
        Ok(())
    })
    .await;
    result.map_or_else(bad, |()| done())
}

/// The sign-in routes. Register them before [`server::configure`], and wrap the app in [`gate`].
pub fn routes(cfg: &mut web::ServiceConfig) {
    cfg.configure(connect::routes)
        .route("/login.js", web::get().to(|| async { asset("text/javascript; charset=utf-8", LOGIN_JS) }))
        .route("/account.js", web::get().to(|| async { asset("text/javascript; charset=utf-8", ACCOUNT_JS) }))
        .route("/reset", web::get().to(|| async { asset("text/html; charset=utf-8", LOGIN_HTML) }))
        .route("/api/auth/status", web::get().to(status))
        .route("/api/auth/signup", web::post().to(sign_up))
        .route("/api/auth/forgot", web::post().to(forgot))
        .route("/api/auth/reset", web::post().to(reset))
        .route("/api/auth/email", web::post().to(set_email))
        .route("/api/auth/setup", web::post().to(setup))
        .route("/api/auth/login", web::post().to(login))
        .route("/api/auth/logout", web::post().to(logout))
        .route("/api/auth/password", web::post().to(change_password))
        .route("/api/auth/passkey/start", web::post().to(passkey_start))
        .route("/api/auth/passkey/finish", web::post().to(passkey_finish))
        .route("/api/auth/passkeys", web::get().to(list_passkeys))
        .route("/api/auth/passkeys", web::post().to(add_passkey))
        .route("/api/auth/passkeys/start", web::post().to(new_passkey_start))
        .route("/api/auth/passkeys/{id}", web::delete().to(remove_passkey))
        .route("/api/auth/sessions", web::get().to(sessions))
        .route("/api/auth/sessions", web::delete().to(end_others))
        .route("/api/auth/sessions/{id}", web::delete().to(end_session))
        .route("/api/auth/users", web::get().to(users))
        .route("/api/auth/users", web::post().to(add_user))
        .route("/api/auth/users/{name}", web::delete().to(remove_user))
        .route("/api/auth/users/{name}/approve", web::post().to(approve_user));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{self, Shared};
    use actix_web::http::StatusCode;
    use actix_web::{middleware::from_fn, test as atest, App};
    use serde_json::Value;

    #[actix_web::test]
    async fn each_account_signs_in_and_sees_only_its_own_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let shared = Shared {
            checker: Arc::new(ezt_agent::compiler::Checker::new(PathBuf::from("none"), PathBuf::from("none"))),
            stdlib: String::new(),
            allowed_hosts: vec![],
            settings_writable: true,
            settings_token: None,
            no_ai: true,
            cluster: crate::cluster::Cluster::new(None),
            db: None,
        };
        let root = dir.path().to_owned();
        let (r, s) = (root.clone(), shared.clone());
        let owner = web::Data::new(web::block(move || workspace::open("owner", &r, &s)).await.unwrap().unwrap());
        let auth = Auth::new(Accounts::open(&root).unwrap(), &root, owner.clone(), Box::new(move |n: &str, d: &Path| workspace::open(n, d, &shared)));
        let app = atest::init_service(App::new().wrap(from_fn(gate)).app_data(web::Data::new(auth.clone())).configure(routes).configure(|c| server::configure(c, owner.clone()))).await;

        // One request; gives the status, the JSON body and the session cookie it set.
        macro_rules! call {
            ($method:ident, $path:expr, $cookie:expr, $body:expr) => {{
                let mut req = atest::TestRequest::$method().uri($path).insert_header((header::HOST, "127.0.0.1:8787")).peer_addr("127.0.0.1:5000".parse().unwrap());
                let cookie: Option<&Cookie<'static>> = $cookie;
                if let Some(c) = cookie {
                    req = req.cookie(c.clone());
                }
                let body: Option<Value> = $body;
                if let Some(b) = body {
                    req = req.set_json(b);
                }
                let res = atest::call_service(&app, req.to_request()).await;
                let status = res.status();
                let set = res.response().cookies().find(|c| c.name() == COOKIE).map(|c| c.into_owned());
                let bytes = atest::read_body(res).await;
                (status, serde_json::from_slice::<Value>(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())), set)
            }};
        }

        // Signed out: the page is the sign-in form and the API is closed.
        assert!(call!(get, "/", None, None).1.as_str().unwrap().contains("login-form"));
        for path in ["/api/files", "/api/settings", "/api/live", "/api/auth/users", "/app.js"] {
            assert_eq!(call!(get, path, None, None).0, StatusCode::UNAUTHORIZED, "{path}");
        }

        let (status, _, cookie) = call!(post, "/api/auth/setup", None, Some(json!({ "username": "ann", "password": "ann's password" })));
        assert_eq!(status, StatusCode::OK);
        let ann = cookie.unwrap();
        assert!(ann.http_only().unwrap_or(false) && ann.same_site() == Some(SameSite::Strict));
        assert_eq!(call!(post, "/api/auth/setup", None, Some(json!({ "username": "eve", "password": "eve's password" }))).0, StatusCode::BAD_REQUEST);
        assert_eq!(call!(put, "/api/files/anns.sm", Some(&ann), Some(json!({ "content": "// private" }))).0, StatusCode::OK);

        assert_eq!(call!(post, "/api/auth/users", Some(&ann), Some(json!({ "username": "bob", "password": "bob's password" }))).0, StatusCode::OK);
        assert_eq!(call!(post, "/api/auth/login", None, Some(json!({ "username": "bob", "password": "wrong password" }))).0, StatusCode::UNAUTHORIZED);
        let bob = call!(post, "/api/auth/login", None, Some(json!({ "username": "bob", "password": "bob's password" }))).2.unwrap();

        let (status, files, _) = call!(get, "/api/files", Some(&bob), None);
        assert_eq!(status, StatusCode::OK);
        assert!(!files.to_string().contains("anns.sm"), "{files}");
        assert_eq!(call!(get, "/api/files/anns.sm", Some(&bob), None).0, StatusCode::NOT_FOUND);
        assert!(call!(get, "/api/files", Some(&ann), None).1.to_string().contains("anns.sm"));
        assert!(call!(get, "/api/settings", Some(&bob), None).1.to_string().contains(".users/bob"));
        // The Database section is the owner's: another account can't see, save or test one.
        let database = json!({ "name": "mine", "type": "sqlite", "values": { "path": ":memory:" } });
        assert!(!call!(get, "/api/settings", Some(&bob), None).1["schema"].as_array().unwrap().iter().any(|s| s["id"] == crate::db_settings::DATABASE));
        assert_eq!(call!(post, "/api/settings/database/test", Some(&bob), Some(database.clone())).0, StatusCode::NOT_FOUND);
        assert_eq!(call!(post, "/api/settings/database/connections", Some(&bob), Some(database.clone())).0, StatusCode::NOT_FOUND);
        let (_, r, _) = call!(post, "/api/settings/import", Some(&bob), Some(json!({ "sections": { "database": { "connections": [database] } } })));
        assert_eq!(r["skipped"], json!(["database"]), "{r}");
        assert_eq!(call!(get, "/api/auth/users", Some(&bob), None).0, StatusCode::FORBIDDEN);
        assert_eq!(call!(delete, "/api/auth/users/ann", Some(&bob), None).0, StatusCode::FORBIDDEN);

        // The page a brokerage sends the browser back to opens without a session (the cookie does
        // not come along from another site); finishing the sign-in needs one.
        assert!(call!(get, "/broker-sign-in?state=x&code=y", None, None).1.as_str().unwrap().contains("bs-title"));
        assert_eq!(call!(get, "/broker-sign-in.js", None, None).0, StatusCode::OK);
        assert_eq!(call!(post, "/api/brokers/sign-in", None, Some(json!({ "state": "x", "code": "y" }))).0, StatusCode::UNAUTHORIZED);
        assert_eq!(call!(post, "/api/brokers/connections/x/sign-in", None, Some(json!({}))).0, StatusCode::UNAUTHORIZED);
        assert_eq!(call!(post, "/api/brokers/sign-in", Some(&bob), Some(json!({ "state": "x", "code": "y" }))).0, StatusCode::BAD_REQUEST);

        // Signing out ends the session even if the cookie is kept.
        assert_eq!(call!(post, "/api/auth/logout", Some(&ann), None).0, StatusCode::OK);
        assert_eq!(call!(get, "/api/files", Some(&ann), None).0, StatusCode::UNAUTHORIZED);

        // Removing an account signs it out and sets its files aside.
        let ann = call!(post, "/api/auth/login", None, Some(json!({ "username": "ann", "password": "ann's password" }))).2.unwrap();
        assert_eq!(call!(delete, "/api/auth/users/bob", Some(&ann), None).0, StatusCode::OK);
        assert_eq!(call!(get, "/api/files", Some(&bob), None).0, StatusCode::UNAUTHORIZED);
        assert!(!root.join(".users/bob").exists());

        auth.shutdown();
        owner.live.shutdown();
    }

    /// A stand-in mail service: keeps the JSON body of each request.
    fn mail_service() -> (String, Arc<Mutex<Vec<Value>>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/send", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(vec![]));
        let keep = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                keep.lock().unwrap().push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                let _ = (&stream).write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        (url, seen)
    }

    /// Waits for the `n`th email (they are sent in the background).
    async fn nth_mail(seen: &Arc<Mutex<Vec<Value>>>, n: usize) -> Value {
        for _ in 0..200 {
            if let Some(m) = seen.lock().unwrap().get(n - 1) {
                return m.clone();
            }
            actix_web::rt::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("email {n} was not sent");
    }

    #[actix_web::test]
    async fn each_accounts_ai_connections_are_its_own_in_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        std::fs::write(root.join("master.key"), "07".repeat(32)).unwrap();
        let mut db = com::db::DbConfig::from_url(&format!("sqlite://{}/ez.db", root.display())).unwrap().normalized().unwrap();
        db.master_key_file = Some(root.join("master.key").display().to_string());
        let shared = Shared {
            checker: Arc::new(ezt_agent::compiler::Checker::new(PathBuf::from("none"), PathBuf::from("none"))),
            stdlib: String::new(),
            allowed_hosts: vec![],
            settings_writable: true,
            settings_token: None,
            no_ai: true,
            cluster: crate::cluster::Cluster::new(None),
            db: Some(db.clone()),
        };
        let deepseek: Value = serde_json::from_str(include_str!("../../../examples/deepseek-connection.json")).unwrap();
        // Bob kept a connection in files before the database (it moves in when he next signs in).
        let env: crate::settings::EnvFn = Arc::new(|_: &str| None);
        ezt_inference::Registry::in_workspace(&root.join(".users").join("bob"), env).import(&deepseek).unwrap();

        let (r, s) = (root.clone(), Shared { db: None, ..shared.clone() });
        let owner = web::Data::new(web::block(move || workspace::open("owner", &r, &s)).await.unwrap().unwrap());
        let auth = Auth::new(Accounts::open_in_database(&root, &db).unwrap().0, &root, owner.clone(), Box::new(move |n: &str, d: &Path| workspace::open(n, d, &shared)));
        let app = atest::init_service(App::new().wrap(from_fn(gate)).app_data(web::Data::new(auth.clone())).configure(routes).configure(|c| server::configure(c, owner.clone()))).await;
        macro_rules! call {
            ($method:ident, $path:expr, $cookie:expr, $body:expr) => {{
                let mut req = atest::TestRequest::$method().uri($path).insert_header((header::HOST, "127.0.0.1:8787")).peer_addr("127.0.0.1:5000".parse().unwrap());
                let cookie: &Cookie<'static> = $cookie;
                req = req.cookie(cookie.clone());
                let body: Option<Value> = $body;
                if let Some(b) = body {
                    req = req.set_json(b);
                }
                let res = atest::call_service(&app, req.to_request()).await;
                let status = res.status();
                let bytes = atest::read_body(res).await;
                (status, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
            }};
        }
        let sign_in = |user: &str, password: &str| {
            atest::TestRequest::post().uri("/api/auth/login").insert_header((header::HOST, "127.0.0.1:8787")).peer_addr("127.0.0.1:5000".parse().unwrap()).set_json(json!({ "username": user, "password": password })).to_request()
        };
        let setup = atest::TestRequest::post().uri("/api/auth/setup").insert_header((header::HOST, "127.0.0.1:8787")).peer_addr("127.0.0.1:5000".parse().unwrap()).set_json(json!({ "username": "ann", "password": "ann's password" })).to_request();
        let ann = atest::call_service(&app, setup).await.response().cookies().find(|c| c.name() == COOKIE).unwrap().into_owned();
        for who in ["bob", "cy"] {
            assert_eq!(call!(post, "/api/auth/users", &ann, Some(json!({ "username": who, "password": format!("{who}'s password") }))).0, StatusCode::OK);
        }
        macro_rules! cookie {
            ($res:expr) => {
                $res.response().cookies().find(|c| c.name() == COOKIE).unwrap().into_owned()
            };
        }
        let bob = cookie!(atest::call_service(&app, sign_in("bob", "bob's password")).await);
        let cy = cookie!(atest::call_service(&app, sign_in("cy", "cy's password")).await);

        // Bob's files moved into the database; his key is saved there, encrypted.
        let (_, list) = call!(get, "/api/inference/connections", &bob, None);
        assert!(list["storage"].as_str().unwrap().starts_with("the database"), "{list}");
        assert_eq!(list["connections"].as_array().unwrap().len(), 1, "{list}");
        assert!(root.join(".users/bob/.config-store/inference_connection.moved").is_dir());
        let mut conn = list["connections"][0]["config"].clone();
        conn["api_key"] = json!("bob-key");
        let (code, saved) = call!(put, "/api/inference/connections/DeepSeek", &bob, Some(conn));
        assert_eq!((code, saved["connection"]["key_source"].as_str()), (StatusCode::OK, Some("saved")), "{saved}");

        // Cy and the owner see none of it; Cy's own connection of the same name is separate.
        let (_, list) = call!(get, "/api/inference/connections", &cy, None);
        assert!(list["storage"].as_str().unwrap().starts_with("the database") && list["connections"].as_array().unwrap().is_empty(), "{list}");
        assert!(owner.live.inference().connections().is_empty());
        assert_eq!(call!(post, "/api/inference/import", &cy, Some(deepseek.clone())).0, StatusCode::OK);
        let (_, list) = call!(get, "/api/inference/connections", &cy, None);
        assert_eq!(list["connections"][0]["key_source"], "none", "{list}");

        // Removing Bob removes his connections and key, so a new Bob starts with none.
        assert_eq!(call!(delete, "/api/auth/users/bob", &ann, None).0, StatusCode::OK);
        assert_eq!(call!(post, "/api/auth/users", &ann, Some(json!({ "username": "bob", "password": "new bob's password" }))).0, StatusCode::OK);
        let bob = cookie!(atest::call_service(&app, sign_in("bob", "new bob's password")).await);
        let (_, list) = call!(get, "/api/inference/connections", &bob, None);
        assert!(list["connections"].as_array().unwrap().is_empty(), "{list}");
        let (_, list) = call!(get, "/api/inference/connections", &cy, None);
        assert_eq!(list["connections"].as_array().unwrap().len(), 1, "{list}");
    }

    #[actix_web::test]
    async fn people_sign_up_and_reset_a_forgotten_password_by_email() {
        let dir = tempfile::tempdir().unwrap();
        let shared = Shared {
            checker: Arc::new(ezt_agent::compiler::Checker::new(PathBuf::from("none"), PathBuf::from("none"))),
            stdlib: String::new(),
            allowed_hosts: vec![],
            settings_writable: true,
            settings_token: None,
            no_ai: true,
            cluster: crate::cluster::Cluster::new(None),
            db: None,
        };
        let root = dir.path().to_owned();
        let (r, s) = (root.clone(), shared.clone());
        let owner = web::Data::new(web::block(move || workspace::open("owner", &r, &s)).await.unwrap().unwrap());
        // Accounts in the platform database (SQLite here), as on a server.
        let db = com::db::DbConfig::from_url(&format!("sqlite://{}/ez.db", root.display())).unwrap().normalized().unwrap();
        let auth = Auth::new(Accounts::open_in_database(&root, &db).unwrap().0, &root, owner.clone(), Box::new(move |n: &str, d: &Path| workspace::open(n, d, &shared)));
        let app = atest::init_service(App::new().wrap(from_fn(gate)).app_data(web::Data::new(auth.clone())).configure(routes).configure(|c| server::configure(c, owner.clone()))).await;
        let set = |key: &str, value: &str| {
            let mut m = serde_json::Map::new();
            m.insert(key.into(), json!(value));
            owner.settings.update(config::ACCOUNTS, &m).unwrap();
        };

        macro_rules! call {
            ($method:ident, $path:expr, $cookie:expr, $body:expr) => {{
                let mut req = atest::TestRequest::$method().uri($path).insert_header((header::HOST, "127.0.0.1:8787")).peer_addr("127.0.0.1:5000".parse().unwrap());
                let cookie: Option<&Cookie<'static>> = $cookie;
                if let Some(c) = cookie {
                    req = req.cookie(c.clone());
                }
                let body: Option<Value> = $body;
                if let Some(b) = body {
                    req = req.set_json(b);
                }
                let res = atest::call_service(&app, req.to_request()).await;
                let status = res.status();
                let set = res.response().cookies().find(|c| c.name() == COOKIE).map(|c| c.into_owned());
                let bytes = atest::read_body(res).await;
                (status, serde_json::from_slice::<Value>(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())), set)
            }};
        }
        let ann = call!(post, "/api/auth/setup", None, Some(json!({ "username": "ann", "password": "ann's password" }))).2.unwrap();

        // By default people can ask for an account, and it waits for the owner.
        let status = call!(get, "/api/auth/status", None, None).1;
        assert_eq!((status["sign_up"].as_str(), status["reset"].as_bool()), (Some("approval"), Some(false)));
        let (code, reply, cookie) = call!(post, "/api/auth/signup", None, Some(json!({ "username": "Bob", "email": "bob@example.com", "password": "bob's password" })));
        assert_eq!((code, reply["pending"].as_bool(), cookie.is_none()), (StatusCode::OK, Some(true), true), "{reply}");
        let (code, reply, _) = call!(post, "/api/auth/login", None, Some(json!({ "username": "bob", "password": "bob's password" })));
        assert!(code == StatusCode::UNAUTHORIZED && reply.to_string().contains("approval"), "{reply}");
        assert!(call!(post, "/api/auth/signup", None, Some(json!({ "username": "eve", "email": "", "password": "eve's password" }))).0 == StatusCode::BAD_REQUEST);

        // With an email channel and the owner's address, the owner hears of the next one.
        let (url, mails) = mail_service();
        let ch: crate::notify::Channel = serde_json::from_value(json!({
            "title": "Mail", "channel": "email", "events": [],
            "fields": [{ "name": "from" }, { "name": "to" }],
            "values": { "from": "studio@example.com" },
            "request": { "url": url, "body": { "to": "{{to}}", "subject": "{{title}}", "text": "{{message}}" } }
        }))
        .unwrap();
        // The owner's channels may reach this computer (in Studio they are not restricted).
        owner.live.notifier().unrestrict();
        owner.live.notifier().save("mail", &ch, &Default::default()).unwrap();
        set("email_channel", "mail");
        assert_eq!(call!(post, "/api/auth/email", Some(&ann), Some(json!({ "password": "wrong", "email": "ann@example.com" }))).0, StatusCode::BAD_REQUEST);
        assert_eq!(call!(post, "/api/auth/email", Some(&ann), Some(json!({ "password": "ann's password", "email": "ann@example.com" }))).0, StatusCode::OK);
        assert_eq!(call!(get, "/api/auth/status", Some(&ann), None).1["email"], "ann@example.com");
        assert_eq!(call!(post, "/api/auth/signup", None, Some(json!({ "username": "carl", "email": "carl@example.com", "password": "carl's password" }))).0, StatusCode::OK);
        let to_owner = nth_mail(&mails, 1).await;
        assert!(to_owner["to"] == "ann@example.com" && to_owner["text"].as_str().unwrap().contains("carl (carl@example.com)"), "{to_owner}");

        // Only the owner approves; then bob signs in, to a workspace of his own, and is told.
        let users = call!(get, "/api/auth/users", Some(&ann), None).1;
        assert!(users.to_string().contains("\"pending\":true"), "{users}");
        assert_eq!(call!(post, "/api/auth/users/bob/approve", None, None).0, StatusCode::UNAUTHORIZED);
        assert_eq!(call!(post, "/api/auth/users/bob/approve", Some(&ann), None).0, StatusCode::OK);
        assert!(nth_mail(&mails, 2).await["to"] == "bob@example.com");
        let bob = call!(post, "/api/auth/login", None, Some(json!({ "username": "bob", "password": "bob's password" }))).2.unwrap();
        assert_eq!(call!(get, "/api/files", Some(&bob), None).0, StatusCode::OK);
        assert!(call!(get, "/api/settings", Some(&bob), None).1.to_string().contains(".users/bob"));
        assert_eq!(call!(post, "/api/auth/users/carl/approve", Some(&bob), None).0, StatusCode::FORBIDDEN);

        // Open sign-up signs in at once; off refuses.
        set("sign_up", "open");
        let (code, _, dan) = call!(post, "/api/auth/signup", None, Some(json!({ "username": "dan", "email": "dan@example.com", "password": "dan's password" })));
        assert_eq!(code, StatusCode::OK);
        assert_eq!(call!(get, "/api/files", Some(&dan.unwrap()), None).0, StatusCode::OK);
        set("sign_up", "off");
        assert_eq!(call!(post, "/api/auth/signup", None, Some(json!({ "username": "fay", "email": "fay@example.com", "password": "fay's password" }))).0, StatusCode::FORBIDDEN);

        // Forgot password: the same answer for anyone, and a link only to an account's own address.
        let asked = call!(post, "/api/auth/forgot", None, Some(json!({ "account": "zed" })));
        assert_eq!(asked.0, StatusCode::OK);
        let (code, reply, _) = call!(post, "/api/auth/forgot", None, Some(json!({ "account": "bob" })));
        assert_eq!((code, &reply), (StatusCode::OK, &asked.1));
        let mail = nth_mail(&mails, 3).await;
        assert_eq!(mail["to"], "bob@example.com");
        let text = mail["text"].as_str().unwrap();
        let link = text.split_whitespace().find(|w| w.contains("/reset#")).unwrap();
        assert!(link.starts_with("http://127.0.0.1:8787/reset#"), "{text}");
        let token = link.split('#').nth(1).unwrap();
        assert_eq!(mails.lock().unwrap().len(), 3, "no email for an unknown account");

        // The link opens the page; the token sets a new password once and signs in.
        assert!(call!(get, "/reset", None, None).1.as_str().unwrap().contains("login-form"));
        assert_eq!(call!(post, "/api/auth/reset", None, Some(json!({ "token": "made-up", "password": "bob's new password" }))).0, StatusCode::BAD_REQUEST);
        let (code, reply, fresh) = call!(post, "/api/auth/reset", None, Some(json!({ "token": token, "password": "bob's new password" })));
        assert_eq!((code, reply["user"].as_str()), (StatusCode::OK, Some("bob")), "{reply}");
        assert_eq!(call!(get, "/api/files", Some(&fresh.unwrap()), None).0, StatusCode::OK);
        assert_eq!(call!(get, "/api/files", Some(&bob), None).0, StatusCode::UNAUTHORIZED, "old sessions end");
        assert_eq!(call!(post, "/api/auth/login", None, Some(json!({ "username": "bob", "password": "bob's password" }))).0, StatusCode::UNAUTHORIZED);
        assert_eq!(call!(post, "/api/auth/login", None, Some(json!({ "username": "bob", "password": "bob's new password" }))).0, StatusCode::OK);
        let again = call!(post, "/api/auth/reset", None, Some(json!({ "token": token, "password": "a third password" })));
        assert!(again.0 == StatusCode::BAD_REQUEST && again.1.to_string().contains("already used"), "{:?}", again.1);

        // `terminal` prints the emails instead of sending them, on localhost.
        set("email_channel", "terminal");
        assert_eq!(call!(get, "/api/auth/status", None, None).1["reset"], true);
        assert_eq!(call!(post, "/api/auth/forgot", None, Some(json!({ "account": "bob" }))).0, StatusCode::OK);
        assert_eq!(mails.lock().unwrap().len(), 3, "nothing sent through the email channel");

        // Without an email channel there is no reset by email.
        set("email_channel", "");
        assert_eq!(call!(get, "/api/auth/status", None, None).1["reset"], false);
        assert_eq!(call!(post, "/api/auth/forgot", None, Some(json!({ "account": "bob" }))).0, StatusCode::BAD_REQUEST);

        // Everything is in the database: another Studio on it signs bob in, and no files were made.
        let again = Accounts::open_in_database(&root, &db).unwrap().0;
        assert!(again.sign_in("bob", "bob's new password", "t", now()).is_ok());
        assert!(again.users().iter().any(|u| u.name == "bob" && !u.pending) && again.users().iter().any(|u| u.name == "carl" && u.pending));
        assert!(!root.join(".auth/users.json").exists());

        auth.shutdown();
        owner.live.shutdown();
    }

    #[test]
    fn only_requests_to_this_computer_count_as_local() {
        let req = |host: &str| atest::TestRequest::get().insert_header((header::HOST, host)).to_http_request();
        for host in ["localhost", "localhost:8787", "127.0.0.1:8787", "[::1]:8787"] {
            assert!(local_request(&req(host)), "{host}");
        }
        for host in ["eztrading.cc", "localhost.example.com", "127.0.0.1.example.com:80", "[::2]"] {
            assert!(!local_request(&req(host)), "{host}");
        }
    }
}
