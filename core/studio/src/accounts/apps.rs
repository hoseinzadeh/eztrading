//! AI apps (Claude, ChatGPT and others) that an account let use this Studio over MCP.
//!
//! It is the storage half of an OAuth 2.1 server for public clients. An app registers itself
//! and gets an id, the person allows it on the consent page, the app swaps the one-time code
//! (with its PKCE proof) for tokens, and renews them. Like a session, a token is kept only as
//! its SHA-256. The pages and routes are in `auth/connect.rs`.
//!
//! A connection ends when the person disconnects it, changes or resets the password, or loses
//! the account; when it is not used for [`APP_IDLE_SECS`]; and when a code or a renewal token
//! is used a second time, because then someone else may hold a copy.

use super::{hex, last_hour, public_id, random, token_key, Accounts, Inner};
use crate::account_store::Part;
use crate::passkeys::encode;
use openssl::{memcmp, sha::sha256};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// A code from the consent page works this long, once.
pub const CODE_SECS: u64 = 300;
/// An access token works this long; the app renews it by itself.
pub const ACCESS_SECS: u64 = 3600;
/// An app that has not been used for this long has to be allowed again.
pub const APP_IDLE_SECS: u64 = 60 * 86_400;
/// After a renewal the old token still renews for this long, in case the answer got lost.
const RENEW_GRACE_SECS: u64 = 60;
/// Renewal tokens remembered per connection, the used ones included.
const MAX_TOKENS: usize = 20;
/// Registered apps: in an hour, and at once. The oldest one nobody uses makes room.
const REGISTRATIONS_PER_HOUR: usize = 120;
const MAX_CLIENTS: usize = 500;
const MAX_REDIRECTS: usize = 10;
/// Connections one account can have.
const MAX_APPS: usize = 30;
/// Codes waiting to be used, for everyone.
const MAX_CODES: usize = 500;
/// `last_used` is saved at most this often.
const TOUCH_SECS: u64 = 300;

/// An app that registered itself. It has not been let into any account by this.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Client {
    /// What it calls itself. Nobody checked it.
    pub name: String,
    pub redirects: Vec<String>,
    pub created: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Token {
    hash: String,
    until: u64,
}

/// One app allowed into one account.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Grant {
    user: String,
    client: String,
    name: String,
    /// Where the person was sent after allowing it, which says more than the name.
    site: String,
    /// Whether it may start and stop practice bots.
    bots: bool,
    /// Whether it asked for lasting access by that name (`offline_access`), so it is told so.
    #[serde(default)]
    lasting: bool,
    created: u64,
    last_used: u64,
    access: Vec<Token>,
    renew: Vec<Token>,
}

impl Grant {
    fn alive(&self, now: u64) -> bool {
        now < self.last_used + APP_IDLE_SECS
    }
}

/// What the person allowed, waiting for the app to pick it up.
pub(super) struct Code {
    user: String,
    client: String,
    name: String,
    site: String,
    redirect: String,
    challenge: String,
    bots: bool,
    lasting: bool,
    until: u64,
    /// The connection made with it, once it has been used.
    used: Option<String>,
}

#[derive(Default)]
pub(super) struct Apps {
    pub clients: BTreeMap<String, Client>,
    /// By connection id, which is also the start of its tokens.
    pub grants: BTreeMap<String, Grant>,
    /// By the SHA-256 of the code.
    pub codes: HashMap<String, Code>,
    pub registered: Vec<u64>,
}

impl Apps {
    /// Disconnects every app of an account.
    pub fn forget(&mut self, user: &str) {
        self.grants.retain(|_, g| g.user != user);
        self.codes.retain(|_, c| c.user != user);
    }
}

/// What an app's request may do, and for whom.
#[derive(Debug, Clone, PartialEq)]
pub struct AppAccess {
    pub user: String,
    pub owner: bool,
    /// What the app calls itself.
    pub app: String,
    pub bots: bool,
}

/// What the consent page allows.
pub struct Allowed<'a> {
    pub client: &'a str,
    pub redirect: &'a str,
    /// The host the person is sent back to.
    pub site: &'a str,
    /// The app's PKCE challenge (S256).
    pub challenge: &'a str,
    pub bots: bool,
    pub lasting: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tokens {
    pub access: String,
    pub renew: String,
    pub bots: bool,
    pub lasting: bool,
}

/// Why no tokens were given, as OAuth names it.
#[derive(Debug, Clone, PartialEq)]
pub enum Refused {
    /// The app is not registered here (any more).
    Client,
    /// The code or renewal token is wrong, used or too old.
    Grant(&'static str),
    Failed(String),
}

#[derive(Debug, Serialize)]
pub struct AppInfo {
    pub id: String,
    pub name: String,
    pub site: String,
    pub bots: bool,
    pub created: u64,
    pub last_used: u64,
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && memcmp::eq(a.as_bytes(), b.as_bytes())
}

/// The connection a token belongs to (its start), if it looks like one of ours.
fn grant_of<'a>(token: &'a str, kind: &str) -> Option<&'a str> {
    let rest = token.strip_prefix(kind)?;
    (rest.len() == 96 && rest.bytes().all(|b| b.is_ascii_hexdigit())).then(|| &rest[..32])
}

const ACCESS: &str = "eza_";
const RENEW: &str = "ezr_";

fn new_token(kind: &str, grant: &str) -> Result<String, String> {
    Ok(format!("{kind}{grant}{}", random(32)?))
}

/// Gives a connection a fresh pair of tokens.
fn issue(id: &str, g: &mut Grant, now: u64) -> Result<Tokens, String> {
    let (access, renew) = (new_token(ACCESS, id)?, new_token(RENEW, id)?);
    g.last_used = now;
    g.access.retain(|t| now < t.until);
    g.access.push(Token { hash: token_key(&access), until: now + ACCESS_SECS });
    g.renew.push(Token { hash: token_key(&renew), until: now + 3650 * 86_400 });
    for list in [&mut g.access, &mut g.renew] {
        let extra = list.len().saturating_sub(MAX_TOKENS);
        list.drain(..extra);
    }
    Ok(Tokens { access, renew, bots: g.bots, lasting: g.lasting })
}

impl Accounts {
    fn save_clients(&self, i: &Inner) -> Result<(), String> {
        super::write(self.store.as_ref(), Part::AppClients, &i.apps.clients)
    }

    pub(super) fn save_apps(&self, i: &Inner) -> Result<(), String> {
        super::write(self.store.as_ref(), Part::Apps, &i.apps.grants)
    }

    /// An app introduces itself; returns its id. The redirect addresses have been checked.
    pub fn register_app(&self, name: &str, redirects: Vec<String>, now: u64) -> Result<String, String> {
        if redirects.is_empty() || redirects.len() > MAX_REDIRECTS || redirects.iter().any(|r| r.len() > 500) {
            return Err(format!("give 1 to {MAX_REDIRECTS} redirect addresses of at most 500 characters"));
        }
        let name: String = name.chars().filter(|c| !c.is_control()).take(60).collect::<String>().trim().to_owned();
        let name = if name.is_empty() { "An app".to_owned() } else { name };
        let id = random(16)?;
        let mut i = self.lock();
        last_hour(&mut i.apps.registered, now);
        if i.apps.registered.len() >= REGISTRATIONS_PER_HOUR {
            return Err("too many apps registered in the last hour; try again later".into());
        }
        while i.apps.clients.len() >= MAX_CLIENTS {
            let unused = i.apps.clients.iter().filter(|(id, _)| !i.apps.grants.values().any(|g| &g.client == *id)).min_by_key(|(_, c)| c.created).map(|(id, _)| id.clone());
            let Some(old) = unused else { return Err("too many apps are registered".into()) };
            i.apps.clients.remove(&old);
        }
        i.apps.registered.push(now);
        i.apps.clients.insert(id.clone(), Client { name, redirects, created: now });
        self.save_clients(&i)?;
        Ok(id)
    }

    pub fn app_client(&self, id: &str) -> Option<Client> {
        self.lock().apps.clients.get(id).cloned()
    }

    /// The signed-in person allows an app; returns the one-time code to send it.
    pub fn allow_app(&self, user: &str, a: &Allowed, now: u64) -> Result<String, String> {
        let code = random(32)?;
        let mut i = self.lock();
        let name = i.apps.clients.get(a.client).ok_or("this app is not registered here")?.name.clone();
        // A used code is remembered until it would have ended, to notice a second use.
        i.apps.codes.retain(|_, c| now < c.until);
        if i.apps.codes.len() >= MAX_CODES {
            return Err("too many apps are connecting at once; try again in a few minutes".into());
        }
        if i.apps.grants.values().filter(|g| g.user == user && g.alive(now)).count() >= MAX_APPS {
            return Err("that is enough connected apps; disconnect one in Settings first".into());
        }
        i.apps.codes.insert(
            token_key(&code),
            Code { user: user.into(), client: a.client.into(), name, site: a.site.into(), redirect: a.redirect.into(), challenge: a.challenge.into(), bots: a.bots, lasting: a.lasting, until: now + CODE_SECS, used: None },
        );
        Ok(code)
    }

    /// Swaps the code from the consent page for tokens.
    pub fn app_tokens(&self, code: &str, client: &str, redirect: &str, verifier: &str, now: u64) -> Result<Tokens, Refused> {
        const WRONG: Refused = Refused::Grant("the code is wrong, used or too old");
        let mut i = self.lock();
        if !i.apps.clients.contains_key(client) {
            return Err(Refused::Client);
        }
        let Some(c) = i.apps.codes.get_mut(&token_key(code)).filter(|c| now < c.until) else { return Err(WRONG) };
        if let Some(id) = c.used.clone() {
            // Two parties hold this code: end what it started.
            i.apps.grants.remove(&id);
            self.save_apps(&i).map_err(Refused::Failed)?;
            return Err(WRONG);
        }
        let id = random(16).map_err(Refused::Failed)?;
        let proof = encode(&sha256(verifier.as_bytes()));
        let ok = c.client == client && c.redirect == redirect && (43..=128).contains(&verifier.len()) && same(&proof, &c.challenge);
        // Right or wrong, it was the only try.
        c.used = Some(id.clone());
        if !ok {
            return Err(WRONG);
        }
        let mut grant = Grant { user: c.user.clone(), client: client.into(), name: c.name.clone(), site: c.site.clone(), bots: c.bots, lasting: c.lasting, created: now, last_used: now, access: vec![], renew: vec![] };
        let tokens = issue(&id, &mut grant, now).map_err(Refused::Failed)?;
        i.apps.grants.retain(|_, g| g.alive(now));
        i.apps.grants.insert(id, grant);
        self.save_apps(&i).map_err(Refused::Failed)?;
        Ok(tokens)
    }

    /// Swaps a renewal token for new tokens. Each works once.
    pub fn renew_app(&self, token: &str, client: &str, now: u64) -> Result<Tokens, Refused> {
        const WRONG: Refused = Refused::Grant("the connection has ended; connect again");
        let mut i = self.lock();
        if !i.apps.clients.contains_key(client) {
            return Err(Refused::Client);
        }
        let Some(id) = grant_of(token, RENEW) else { return Err(WRONG) };
        let hash = token_key(token);
        let Some(g) = i.apps.grants.get_mut(id).filter(|g| g.client == client) else { return Err(WRONG) };
        let live = g.alive(now);
        let Some(t) = g.renew.iter_mut().find(|t| same(&t.hash, &hash)) else { return Err(WRONG) };
        if !live || now >= t.until {
            // Too old, or used a second time: a copy may be about.
            i.apps.grants.remove(id);
            self.save_apps(&i).map_err(Refused::Failed)?;
            return Err(WRONG);
        }
        t.until = t.until.min(now + RENEW_GRACE_SECS);
        let tokens = issue(id, g, now).map_err(Refused::Failed)?;
        self.save_apps(&i).map_err(Refused::Failed)?;
        Ok(tokens)
    }

    /// Whose account an access token opens and what it may do there, if it is still good.
    pub fn app_access(&self, token: &str, now: u64) -> Option<AppAccess> {
        let id = grant_of(token, ACCESS)?;
        let hash = token_key(token);
        let mut i = self.lock();
        let g = i.apps.grants.get(id)?;
        if !g.alive(now) || !g.access.iter().any(|t| now < t.until && same(&t.hash, &hash)) {
            return None;
        }
        let user = i.users.get(&g.user).filter(|u| !u.pending)?;
        let access = AppAccess { user: g.user.clone(), owner: user.owner, app: g.name.clone(), bots: g.bots };
        if now >= g.last_used + TOUCH_SECS {
            i.apps.grants.get_mut(id)?.last_used = now;
            let _ = self.save_apps(&i);
        }
        Some(access)
    }

    /// The apps connected to an account, the newest first.
    pub fn apps(&self, user: &str, now: u64) -> Vec<AppInfo> {
        let mut out: Vec<AppInfo> = self
            .lock()
            .apps
            .grants
            .iter()
            .filter(|(_, g)| g.user == user && g.alive(now))
            .map(|(id, g)| AppInfo { id: public_id(&hex(&sha256(id.as_bytes()))), name: g.name.clone(), site: g.site.clone(), bots: g.bots, created: g.created, last_used: g.last_used })
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.created));
        out
    }

    /// Disconnects one of the account's apps, by the id in [`Self::apps`].
    pub fn disconnect_app(&self, user: &str, id: &str) -> Result<(), String> {
        let mut i = self.lock();
        i.apps.grants.retain(|k, g| !(g.user == user && public_id(&hex(&sha256(k.as_bytes()))) == id));
        self.save_apps(&i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;
    const BACK: &str = "https://app.example/callback";
    const VERIFIER: &str = "a-long-enough-verifier-0123456789-0123456789-abc";

    fn studio() -> (tempfile::TempDir, Accounts, String) {
        let dir = tempfile::tempdir().unwrap();
        let a = Accounts::open(dir.path()).unwrap();
        a.create_first("ann", "correct horse", NOW).unwrap();
        a.create("bob", "bob's password", NOW).unwrap();
        let client = a.register_app("Some\u{7} app", vec![BACK.into()], NOW).unwrap();
        (dir, a, client)
    }

    fn code(a: &Accounts, user: &str, client: &str, bots: bool) -> String {
        a.allow_app(user, &Allowed { client, redirect: BACK, site: "app.example", challenge: &encode(&sha256(VERIFIER.as_bytes())), bots, lasting: false }, NOW).unwrap()
    }

    fn connect(a: &Accounts, user: &str, client: &str) -> Tokens {
        a.app_tokens(&code(a, user, client, true), client, BACK, VERIFIER, NOW).unwrap()
    }

    #[test]
    fn a_code_works_once_with_its_proof() {
        let (dir, a, client) = studio();
        let c = code(&a, "bob", &client, false);
        let t = a.app_tokens(&c, &client, BACK, VERIFIER, NOW).unwrap();
        assert!(!t.bots);
        assert_eq!(a.app_access(&t.access, NOW).unwrap(), AppAccess { user: "bob".into(), owner: false, app: "Some app".into(), bots: false });
        assert!(a.app_access(&t.renew, NOW).is_none());
        // Tokens are not in the files, and a restart keeps the connection.
        let files = std::fs::read_to_string(dir.path().join(".auth/apps.json")).unwrap();
        assert!(!files.contains(&t.access) && !files.contains(&t.renew) && !files.contains(&c));
        assert!(Accounts::open(dir.path()).unwrap().app_access(&t.access, NOW).is_some());
        // A second use ends the connection the first one made.
        assert!(matches!(a.app_tokens(&c, &client, BACK, VERIFIER, NOW), Err(Refused::Grant(_))));
        assert!(a.app_access(&t.access, NOW).is_none());

        let wrong = "another-long-enough-verifier-0123456789-01234567";
        for (client, back, verifier, at) in [(client.as_str(), BACK, wrong, NOW), (&client, "https://app.example/other", VERIFIER, NOW), (&client, BACK, VERIFIER, NOW + CODE_SECS)] {
            let c = code(&a, "bob", client, false);
            assert!(matches!(a.app_tokens(&c, client, back, verifier, at), Err(Refused::Grant(_))));
            // a wrong try uses the code up
            assert!(a.app_tokens(&c, client, BACK, VERIFIER, at).is_err());
        }
        assert_eq!(a.app_tokens(&code(&a, "bob", &client, false), "nobody", BACK, VERIFIER, NOW), Err(Refused::Client));
        // One app cannot use another's code.
        let other = a.register_app("Other", vec![BACK.into()], NOW).unwrap();
        assert!(a.app_tokens(&code(&a, "bob", &client, false), &other, BACK, VERIFIER, NOW).is_err());
    }

    #[test]
    fn tokens_are_renewed_once_and_end_when_copied() {
        let (_dir, a, client) = studio();
        let first = connect(&a, "ann", &client);
        assert!(a.app_access(&first.access, NOW + ACCESS_SECS).is_none());
        let later = NOW + ACCESS_SECS;
        let second = a.renew_app(&first.renew, &client, later).unwrap();
        assert!(a.app_access(&second.access, later).unwrap().owner);
        // The answer got lost: asking again right away works, and both answers do.
        let third = a.renew_app(&first.renew, &client, later + 10).unwrap();
        assert!(a.renew_app(&second.renew, &client, later + 20).is_ok());
        assert!(a.app_access(&third.access, later + 20).is_some());
        let other = a.register_app("Other", vec![BACK.into()], NOW).unwrap();
        assert!(a.renew_app(&third.renew, &other, later + 20).is_err());
        // Much later it means that someone kept a copy: the connection ends for both.
        assert!(a.renew_app(&first.renew, &client, later + 600).is_err());
        assert!(a.app_access(&third.access, later + 600).is_none());
        assert!(a.renew_app(&third.renew, &client, later + 600).is_err());
    }

    #[test]
    fn an_unused_connection_ends() {
        let (_dir, a, client) = studio();
        let t = connect(&a, "ann", &client);
        assert_eq!(a.apps("ann", NOW + APP_IDLE_SECS - 1).len(), 1);
        assert!(a.apps("ann", NOW + APP_IDLE_SECS).is_empty());
        assert!(a.renew_app(&t.renew, &client, NOW + APP_IDLE_SECS).is_err());
    }

    #[test]
    fn a_new_password_and_a_removed_account_disconnect_apps() {
        let (_dir, a, client) = studio();
        let (ann, bob) = (connect(&a, "ann", &client), connect(&a, "bob", &client));
        let waiting = code(&a, "bob", &client, true);
        let session = a.sign_in("ann", "correct horse", "t", NOW).unwrap();
        a.change_password(&a.check(&session, NOW).unwrap(), "correct horse", "new password").unwrap();
        assert!(a.app_access(&ann.access, NOW).is_none());
        assert!(a.app_access(&bob.access, NOW).is_some());
        a.remove("bob").unwrap();
        assert!(a.app_access(&bob.access, NOW).is_none());
        a.create("bob", "another bob", NOW).unwrap();
        assert!(a.app_access(&bob.access, NOW).is_none() && a.renew_app(&bob.renew, &client, NOW).is_err());
        assert!(a.app_tokens(&waiting, &client, BACK, VERIFIER, NOW).is_err());
    }

    #[test]
    fn people_disconnect_only_their_own_apps() {
        let (_dir, a, client) = studio();
        let (ann, bob) = (connect(&a, "ann", &client), connect(&a, "bob", &client));
        let id = a.apps("bob", NOW)[0].id.clone();
        a.disconnect_app("ann", &id).unwrap();
        assert!(a.app_access(&bob.access, NOW).is_some());
        a.disconnect_app("bob", &id).unwrap();
        assert!(a.app_access(&bob.access, NOW).is_none());
        assert!(a.app_access(&ann.access, NOW).is_some());
    }

    #[test]
    fn registrations_are_limited_and_used_apps_stay() {
        let (_dir, a, client) = studio();
        let t = connect(&a, "ann", &client);
        let mut at = NOW;
        for n in 0..MAX_CLIENTS + 5 {
            if n % (REGISTRATIONS_PER_HOUR - 1) == 0 {
                at += super::super::HOUR;
            }
            a.register_app("x", vec![BACK.into()], at).unwrap();
        }
        assert_eq!(a.lock().apps.clients.len(), MAX_CLIENTS);
        assert!(a.renew_app(&t.renew, &client, NOW).is_ok());
        while a.register_app("x", vec![BACK.into()], at).is_ok() {}
        assert!(a.register_app("x", vec![BACK.into()], at).unwrap_err().contains("hour"));
        assert!(a.register_app("x", vec![], at + 7200).is_err());
    }
}
