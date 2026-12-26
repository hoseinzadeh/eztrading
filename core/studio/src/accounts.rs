//! Accounts and sign-in sessions, kept in the platform database when Studio has one, or else in
//! `<workspace>/.auth/` (owner-only files); see [`crate::account_store`].
//!
//! Passwords are stored as salted scrypt hashes. A session is a random token in the
//! browser's cookie; only its SHA-256 is stored, so what is stored cannot be used to sign in.
//! Times are Unix seconds, passed in so that expiry can be tested.
//!
//! People can also ask for an account themselves (sign-up), which may wait for the owner's
//! approval, and choose a new password with a link sent to their email (password reset). A
//! reset link works once, for an hour; like a session, only its SHA-256 is stored.
//!
//! AI apps a person connected to the account are in [`apps`].

pub mod apps;

use crate::account_store::{AccountStore, DbAccounts, FileAccounts, Part, Records};
use crate::passkeys::{self, Site};
use openssl::{memcmp, pkcs5, rand::rand_bytes, sha::sha256};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// A session ends this long after signing in, however much it is used.
pub const SESSION_MAX_SECS: u64 = 30 * 86_400;
/// ... or after this long without a request.
pub const SESSION_IDLE_SECS: u64 = 7 * 86_400;
const MIN_PASSWORD: usize = 8;
const MAX_PASSWORD: usize = 200;
/// Why an account made by sign-up cannot sign in yet.
pub const PENDING: &str = "your account is waiting for the owner's approval";
/// Wrong passwords in a row before an account has to wait.
const MAX_FAILURES: u32 = 5;
const LOCK_SECS: u64 = 60;
/// `last_seen` is saved at most this often.
const TOUCH_SECS: u64 = 300;
/// How long a passkey request may take, and how many may be under way.
const CHALLENGE_SECS: u64 = 300;
const MAX_CHALLENGES: usize = 500;
const MAX_PASSKEYS: usize = 20;
/// A password-reset link works this long, once.
pub const RESET_SECS: u64 = 3600;
/// Reset emails to one account: at least this far apart, and at most so many an hour.
const RESET_GAP_SECS: u64 = 60;
const RESETS_PER_ACCOUNT_HOUR: usize = 5;
/// Reset emails to everyone together in an hour, so the page can't be used to send mail in bulk.
const RESETS_PER_HOUR: usize = 100;
/// Accounts made by sign-up in an hour, and accounts waiting for approval at once.
const SIGN_UPS_PER_HOUR: usize = 20;
const MAX_PENDING: usize = 50;
const HOUR: u64 = 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct User {
    salt: String,
    hash: String,
    owner: bool,
    created: u64,
    #[serde(default)]
    passkeys: Vec<Passkey>,
    /// Where password-reset links are sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    /// Made by sign-up and not approved by the owner yet: it cannot sign in.
    #[serde(default, skip_serializing_if = "is_false")]
    pending: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A password-reset link that has not been used yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Reset {
    user: String,
    until: u64,
}

/// A reset link to email: whose, where to, and the secret part of the link.
#[derive(Debug, Clone, PartialEq)]
pub struct ResetMail {
    pub user: String,
    pub email: String,
    pub token: String,
}

/// A passkey's public half. The private half never leaves the person's device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Passkey {
    pub id: String,
    pub key: String,
    pub alg: i32,
    pub name: String,
    /// The host name it works on.
    pub site: String,
    pub created: u64,
    pub last_used: Option<u64>,
}

/// What the browser sends to create a passkey, base64 encoded.
#[derive(Debug, Deserialize)]
pub struct NewPasskey {
    pub name: String,
    pub id: String,
    #[serde(rename = "clientData")]
    pub client_data: String,
    #[serde(rename = "authenticatorData")]
    pub authenticator_data: String,
    #[serde(rename = "publicKey")]
    pub public_key: String,
    pub alg: i32,
}

/// What the browser sends to sign in with one, base64 encoded.
#[derive(Debug, Deserialize)]
pub struct PasskeyReply {
    pub id: String,
    #[serde(rename = "clientData")]
    pub client_data: String,
    #[serde(rename = "authenticatorData")]
    pub authenticator_data: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Session {
    user: String,
    created: u64,
    last_seen: u64,
    agent: String,
}

impl Session {
    fn alive(&self, now: u64) -> bool {
        now < self.created + SESSION_MAX_SECS && now < self.last_seen + SESSION_IDLE_SECS
    }
}

/// Who a request comes from.
#[derive(Debug, Clone, PartialEq)]
pub struct Who {
    pub name: String,
    /// The first account: it manages the others.
    pub owner: bool,
    /// Public id of this session (not the token).
    pub session: String,
}

#[derive(Debug, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub created: u64,
    pub last_seen: u64,
    pub agent: String,
    pub current: bool,
}

#[derive(Debug, Serialize)]
pub struct UserInfo {
    pub name: String,
    pub owner: bool,
    pub created: u64,
    pub email: Option<String>,
    /// Waiting for the owner's approval.
    pub pending: bool,
}

#[derive(Default)]
struct Inner {
    users: BTreeMap<String, User>,
    /// Keyed by the hex SHA-256 of the token.
    sessions: BTreeMap<String, Session>,
    /// Wrong passwords in a row, and when the last one was.
    failures: HashMap<String, (u32, u64)>,
    /// One-time passkey challenges: whose (none: for signing in) and until when.
    challenges: HashMap<String, (Option<String>, u64)>,
    /// Unused reset links, keyed by the hex SHA-256 of the token.
    resets: BTreeMap<String, Reset>,
    /// When reset emails were made, per account and for everyone.
    resets_sent: HashMap<String, Vec<u64>>,
    all_resets_sent: Vec<u64>,
    /// When accounts were made by sign-up.
    sign_ups: Vec<u64>,
    /// AI apps connected to accounts.
    apps: apps::Apps,
}

pub struct Accounts {
    store: Box<dyn AccountStore>,
    inner: Mutex<Inner>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn random(n: usize) -> Result<String, String> {
    let mut b = vec![0; n];
    rand_bytes(&mut b).map_err(|e| format!("no random numbers: {e}"))?;
    Ok(hex(&b))
}

fn hash_password(password: &str, salt: &str) -> Result<String, String> {
    let mut out = [0u8; 32];
    pkcs5::scrypt(password.as_bytes(), salt.as_bytes(), 1 << 15, 8, 1, 64 * 1024 * 1024, &mut out).map_err(|e| format!("cannot hash the password: {e}"))?;
    Ok(hex(&out))
}

fn token_key(token: &str) -> String {
    hex(&sha256(token.as_bytes()))
}

fn public_id(key: &str) -> String {
    key[..16.min(key.len())].to_owned()
}

/// Names are also folder names, so only a few characters are allowed.
pub fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len()) && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// A plain address: `name@host.domain`, nothing that could be read as two addresses or a header.
pub fn valid_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else { return false };
    (3..=254).contains(&email.len())
        && !local.is_empty()
        && local.len() <= 64
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('@')
        && email.chars().all(|c| c.is_ascii_graphic() && !matches!(c, '<' | '>' | '"' | ',' | ';' | '(' | ')' | '[' | ']' | '\\'))
}

/// Keeps the times within the last hour.
fn last_hour(times: &mut Vec<u64>, now: u64) {
    times.retain(|t| now < t + HOUR);
}

fn check_password(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD {
        return Err(format!("the password needs at least {MIN_PASSWORD} characters"));
    }
    if password.len() > MAX_PASSWORD {
        return Err("the password is too long".into());
    }
    Ok(())
}

fn read<T: for<'de> Deserialize<'de>>(store: &dyn AccountStore, part: Part) -> Result<BTreeMap<String, T>, String> {
    store
        .load(part)?
        .into_iter()
        .map(|(k, v)| serde_json::from_value(v).map(|t| (k.clone(), t)).map_err(|e| format!("{} {k} in {}: {e}", part.kind(), store.describe())))
        .collect()
}

fn write<T: Serialize>(store: &dyn AccountStore, part: Part, map: &BTreeMap<String, T>) -> Result<(), String> {
    let records: Records = map.iter().map(|(k, v)| serde_json::to_value(v).map(|v| (k.clone(), v))).collect::<Result<_, _>>().map_err(|e| e.to_string())?;
    store.save(part, &records)
}

impl Accounts {
    /// Accounts in `<workspace>/.auth/`.
    pub fn open(workspace: &Path) -> Result<Self, String> {
        Self::with_store(Box::new(FileAccounts::in_workspace(workspace)?))
    }

    /// Accounts in the platform database. The first time, the accounts in `<workspace>/.auth/`
    /// move into it; returns how many moved.
    pub fn open_in_database(workspace: &Path, cfg: &com::db::DbConfig) -> Result<(Self, usize), String> {
        let db = DbAccounts::open(cfg)?;
        let moved = db.import_files(workspace)?;
        Ok((Self::with_store(Box::new(db))?, moved))
    }

    pub fn with_store(store: Box<dyn AccountStore>) -> Result<Self, String> {
        let apps = apps::Apps { grants: read(store.as_ref(), Part::Apps)?, clients: read(store.as_ref(), Part::AppClients)?, ..Default::default() };
        let inner = Inner { users: read(store.as_ref(), Part::Users)?, sessions: read(store.as_ref(), Part::Sessions)?, resets: read(store.as_ref(), Part::Resets)?, apps, ..Inner::default() };
        Ok(Self { store, inner: Mutex::new(inner) })
    }

    /// Where the accounts are kept, in words.
    pub fn storage(&self) -> String {
        self.store.describe()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn save_users(&self, i: &Inner) -> Result<(), String> {
        write(self.store.as_ref(), Part::Users, &i.users)
    }

    fn save_sessions(&self, i: &Inner) -> Result<(), String> {
        write(self.store.as_ref(), Part::Sessions, &i.sessions)
    }

    fn save_resets(&self, i: &Inner) -> Result<(), String> {
        write(self.store.as_ref(), Part::Resets, &i.resets)
    }

    pub fn is_empty(&self) -> bool {
        self.lock().users.is_empty()
    }

    pub fn users(&self) -> Vec<UserInfo> {
        self.lock().users.iter().map(|(n, u)| UserInfo { name: n.clone(), owner: u.owner, created: u.created, email: u.email.clone(), pending: u.pending }).collect()
    }

    /// The account's email address, if it has one.
    pub fn email_of(&self, name: &str) -> Option<String> {
        self.lock().users.get(name).and_then(|u| u.email.clone())
    }

    /// The owner's name and email address, if the owner has given one.
    pub fn owner_email(&self) -> Option<(String, String)> {
        self.lock().users.iter().find(|(_, u)| u.owner).and_then(|(n, u)| Some((n.clone(), u.email.clone()?)))
    }

    /// Adds an account. The first one is the owner.
    pub fn create(&self, name: &str, password: &str, now: u64) -> Result<(), String> {
        self.insert(name, password, None, false, now, |_| Ok(()))
    }

    /// Adds an account with an email address (the owner adding someone).
    pub fn create_with_email(&self, name: &str, password: &str, email: Option<&str>, now: u64) -> Result<(), String> {
        self.insert(name, password, email, false, now, |_| Ok(()))
    }

    /// Someone asks for an account on the sign-in page. With `pending` it cannot sign in until
    /// the owner approves it. Only once there is an owner, and only so many an hour.
    pub fn sign_up(&self, name: &str, email: &str, password: &str, pending: bool, now: u64) -> Result<(), String> {
        // Needed: it is how a forgotten password is replaced.
        if !valid_email(email.trim()) {
            return Err("enter your email address".into());
        }
        let limits = |i: &mut Inner| {
            if i.users.is_empty() {
                return Err("this Studio has no owner yet".to_owned());
            }
            last_hour(&mut i.sign_ups, now);
            if i.sign_ups.len() >= SIGN_UPS_PER_HOUR {
                return Err("too many new accounts in the last hour; try again later".into());
            }
            if pending && i.users.values().filter(|u| u.pending).count() >= MAX_PENDING {
                return Err("too many accounts are waiting for approval; try again later".into());
            }
            Ok(())
        };
        self.insert(name, password, Some(email), pending, now, limits)?;
        self.lock().sign_ups.push(now);
        Ok(())
    }

    fn insert(&self, name: &str, password: &str, email: Option<&str>, pending: bool, now: u64, limits: impl FnOnce(&mut Inner) -> Result<(), String>) -> Result<(), String> {
        if !valid_name(name) {
            return Err("a username is 1 to 32 lowercase letters, digits, - or _".into());
        }
        let email = email.map(str::trim).filter(|e| !e.is_empty());
        if email.is_some_and(|e| !valid_email(e)) {
            return Err("that is not an email address".into());
        }
        check_password(password)?;
        let salt = random(16)?;
        let hash = hash_password(password, &salt)?;
        let mut i = self.lock();
        limits(&mut i)?;
        if i.users.contains_key(name) {
            return Err(format!("there is already an account called {name}"));
        }
        if let Some(e) = email {
            if i.users.values().any(|u| u.email.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(e))) {
                return Err("there is already an account with this email address".into());
            }
        }
        let owner = i.users.is_empty();
        i.users.insert(name.to_owned(), User { salt, hash, owner, created: now, passkeys: vec![], email: email.map(str::to_owned), pending: pending && !owner });
        self.save_users(&i).inspect_err(|_| {
            i.users.remove(name);
        })
    }

    /// The owner lets an account made by sign-up in.
    pub fn approve(&self, name: &str) -> Result<(), String> {
        let mut i = self.lock();
        let u = i.users.get_mut(name).ok_or_else(|| format!("there is no account called {name}"))?;
        if !u.pending {
            return Err(format!("{name} is not waiting for approval"));
        }
        u.pending = false;
        self.save_users(&i).inspect_err(|_| {
            if let Some(u) = i.users.get_mut(name) {
                u.pending = true;
            }
        })
    }

    /// Sets or clears (with an empty address) the account's email address. Needs the password,
    /// because the address can be used to choose a new one.
    pub fn set_email(&self, who: &Who, password: &str, email: &str) -> Result<(), String> {
        let email = email.trim();
        if !email.is_empty() && !valid_email(email) {
            return Err("that is not an email address".into());
        }
        let user = self.lock().users.get(&who.name).cloned().ok_or("no such account")?;
        if !Self::password_matches(&user, password) {
            return Err("the current password is wrong".into());
        }
        let mut i = self.lock();
        if !email.is_empty() && i.users.iter().any(|(n, u)| n != &who.name && u.email.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(email))) {
            return Err("another account has this email address".into());
        }
        let u = i.users.get_mut(&who.name).ok_or("no such account")?;
        u.email = Some(email.to_owned()).filter(|e| !e.is_empty());
        self.save_users(&i)
    }

    /// Makes a reset link for the account with this name or email address. `None` when there is
    /// no such account, it has no email address, or it was sent one very recently: the page
    /// answers the same either way, so it does not tell who has an account.
    pub fn request_reset(&self, account: &str, now: u64) -> Result<Option<ResetMail>, String> {
        let account = account.trim();
        if account.is_empty() || account.len() > 254 {
            return Ok(None);
        }
        let mut i = self.lock();
        let found = i
            .users
            .iter()
            .find(|(n, u)| n.as_str() == account.to_lowercase() || u.email.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(account)))
            .and_then(|(n, u)| Some((n.clone(), u.email.clone()?, u.pending)));
        let Some((user, email, false)) = found else { return Ok(None) };
        last_hour(&mut i.all_resets_sent, now);
        if i.all_resets_sent.len() >= RESETS_PER_HOUR {
            return Ok(None);
        }
        if i.resets_sent.len() > 1000 {
            i.resets_sent.retain(|_, t| t.iter().any(|t| now < t + HOUR));
        }
        let sent = i.resets_sent.entry(user.clone()).or_default();
        last_hour(sent, now);
        if sent.len() >= RESETS_PER_ACCOUNT_HOUR || sent.last().is_some_and(|t| now < t + RESET_GAP_SECS) {
            return Ok(None);
        }
        sent.push(now);
        i.all_resets_sent.push(now);
        let token = random(32)?;
        // Only the newest link works.
        i.resets.retain(|_, r| r.user != user && now < r.until);
        i.resets.insert(token_key(&token), Reset { user: user.clone(), until: now + RESET_SECS });
        self.save_resets(&i)?;
        Ok(Some(ResetMail { user, email, token }))
    }

    /// Sets a new password with a reset link's token, signs out every session of the account,
    /// disconnects its AI apps and starts a new one; returns its token. The link cannot be used again.
    pub fn reset_password(&self, token: &str, new: &str, agent: &str, now: u64) -> Result<String, String> {
        const USED: &str = "this link has expired or was already used; ask for a new one";
        check_password(new)?;
        if token.is_empty() || token.len() > 200 {
            return Err(USED.into());
        }
        let user = {
            let mut i = self.lock();
            let reset = i.resets.remove(&token_key(token));
            i.resets.retain(|_, r| now < r.until);
            self.save_resets(&i)?;
            match reset {
                Some(r) if now < r.until && i.users.get(&r.user).is_some_and(|u| !u.pending) => r.user,
                _ => return Err(USED.into()),
            }
        };
        let salt = random(16)?;
        let hash = hash_password(new, &salt)?;
        let mut i = self.lock();
        let u = i.users.get_mut(&user).ok_or("this account was removed")?;
        u.salt = salt;
        u.hash = hash;
        self.save_users(&i)?;
        i.resets.retain(|_, r| r.user != user);
        self.save_resets(&i)?;
        i.failures.remove(&user);
        i.sessions.retain(|_, s| s.user != user);
        i.apps.forget(&user);
        self.save_apps(&i)?;
        self.new_session(&mut i, &user, agent, now)
    }

    /// Creates the owner, only while there is no account at all.
    pub fn create_first(&self, name: &str, password: &str, now: u64) -> Result<(), String> {
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
        if !self.is_empty() {
            return Err("an account already exists; sign in".into());
        }
        self.create(name, password, now)
    }

    /// Removes an account and signs it out. The owner cannot be removed.
    pub fn remove(&self, name: &str) -> Result<(), String> {
        let mut i = self.lock();
        match i.users.get(name) {
            None => return Err(format!("there is no account called {name}")),
            Some(u) if u.owner => return Err("the owner's account cannot be removed".into()),
            Some(_) => {}
        }
        i.users.remove(name);
        i.sessions.retain(|_, s| s.user != name);
        i.resets.retain(|_, r| r.user != name);
        i.apps.forget(name);
        self.save_users(&i)?;
        self.save_resets(&i)?;
        self.save_apps(&i)?;
        self.save_sessions(&i)
    }

    fn password_matches(user: &User, password: &str) -> bool {
        hash_password(password, &user.salt).is_ok_and(|h| h.len() == user.hash.len() && memcmp::eq(h.as_bytes(), user.hash.as_bytes()))
    }

    /// Checks the password and starts a session; returns the token for the cookie.
    pub fn sign_in(&self, name: &str, password: &str, agent: &str, now: u64) -> Result<String, String> {
        const WRONG: &str = "wrong username or password";
        if password.len() > MAX_PASSWORD {
            return Err(WRONG.into());
        }
        let user = {
            let mut i = self.lock();
            if let Some((n, at)) = i.failures.get(name).copied() {
                if n >= MAX_FAILURES && now < at + LOCK_SECS {
                    return Err("too many wrong passwords; wait a minute and try again".into());
                }
            }
            // Bounded, so that made-up names cannot fill the memory.
            if i.failures.len() > 1000 {
                i.failures.retain(|_, (_, at)| now < *at + LOCK_SECS);
            }
            i.users.get(name).cloned()
        };
        // Hash even for an unknown name, so the reply takes as long either way.
        let ok = match &user {
            Some(u) => Self::password_matches(u, password),
            None => {
                let _ = hash_password(password, "no-such-user");
                false
            }
        };
        let mut i = self.lock();
        if !ok {
            let entry = i.failures.entry(name.to_owned()).or_insert((0, now));
            *entry = (entry.0 + 1, now);
            return Err(WRONG.into());
        }
        i.failures.remove(name);
        if user.is_some_and(|u| u.pending) {
            return Err(PENDING.into());
        }
        self.new_session(&mut i, name, agent, now)
    }

    fn new_session(&self, i: &mut Inner, name: &str, agent: &str, now: u64) -> Result<String, String> {
        let token = random(32)?;
        i.sessions.retain(|_, s| s.alive(now));
        i.sessions.insert(token_key(&token), Session { user: name.to_owned(), created: now, last_seen: now, agent: agent.chars().take(200).collect() });
        self.save_sessions(i)?;
        Ok(token)
    }

    /// A fresh one-time value for a passkey request, for `user` (none: signing in).
    pub fn challenge(&self, user: Option<&str>, now: u64) -> Result<String, String> {
        let mut bytes = [0u8; 32];
        rand_bytes(&mut bytes).map_err(|e| format!("no random numbers: {e}"))?;
        let challenge = passkeys::encode(&bytes);
        let mut i = self.lock();
        i.challenges.retain(|_, (_, until)| now < *until);
        if i.challenges.len() >= MAX_CHALLENGES {
            return Err("too many sign-ins at once; try again in a few minutes".into());
        }
        i.challenges.insert(challenge.clone(), (user.map(str::to_owned), now + CHALLENGE_SECS));
        Ok(challenge)
    }

    /// Uses up the challenge in the browser's reply; each works once.
    fn take_challenge(&self, client_data: &[u8], user: Option<&str>, now: u64) -> Result<String, String> {
        let challenge = passkeys::challenge_of(client_data)?;
        match self.lock().challenges.remove(&challenge) {
            Some((owner, until)) if owner.as_deref() == user && now < until => Ok(challenge),
            _ => Err("that took too long; try again".into()),
        }
    }

    pub fn passkeys(&self, user: &str) -> Vec<Passkey> {
        self.lock().users.get(user).map(|u| u.passkeys.clone()).unwrap_or_default()
    }

    /// Saves a new passkey. Needs the password too, so that someone who finds a
    /// browser left signed in cannot add a way back in.
    pub fn add_passkey(&self, who: &Who, password: &str, new: &NewPasskey, site: &Site, now: u64) -> Result<(), String> {
        let user = self.lock().users.get(&who.name).cloned().ok_or("no such account")?;
        if !Self::password_matches(&user, password) {
            return Err("the current password is wrong".into());
        }
        let client = passkeys::decode(&new.client_data)?;
        let challenge = self.take_challenge(&client, Some(&who.name), now)?;
        let key = passkeys::decode(&new.public_key)?;
        passkeys::verify_new(&client, &passkeys::decode(&new.authenticator_data)?, &key, new.alg, &challenge, site)?;
        if new.id.is_empty() || new.id.len() > 1400 || passkeys::decode(&new.id).is_err() {
            return Err("the passkey's id is not usable".into());
        }
        let mut i = self.lock();
        if i.users.values().any(|u| u.passkeys.iter().any(|p| p.id == new.id)) {
            return Err("this passkey is already saved".into());
        }
        let u = i.users.get_mut(&who.name).ok_or("no such account")?;
        if u.passkeys.len() >= MAX_PASSKEYS {
            return Err("that is enough passkeys; remove one first".into());
        }
        let name = new.name.trim().chars().take(60).collect::<String>();
        u.passkeys.push(Passkey { id: new.id.clone(), key: passkeys::encode(&key), alg: new.alg, name: if name.is_empty() { "Passkey".into() } else { name }, site: site.id.clone(), created: now, last_used: None });
        self.save_users(&i)
    }

    pub fn remove_passkey(&self, user: &str, id: &str) -> Result<(), String> {
        let mut i = self.lock();
        i.users.get_mut(user).ok_or("no such account")?.passkeys.retain(|p| p.id != id);
        self.save_users(&i)
    }

    /// Signs in whoever owns the passkey that signed the challenge.
    pub fn sign_in_with_passkey(&self, reply: &PasskeyReply, site: &Site, agent: &str, now: u64) -> Result<String, String> {
        let client = passkeys::decode(&reply.client_data)?;
        let challenge = self.take_challenge(&client, None, now)?;
        let found = self.lock().users.iter().find_map(|(n, u)| u.passkeys.iter().find(|p| p.id == reply.id).map(|p| (n.clone(), p.clone())));
        let (name, passkey) = found.ok_or("this passkey is not saved here; sign in with your password")?;
        passkeys::verify_use(&client, &passkeys::decode(&reply.authenticator_data)?, &passkeys::decode(&reply.signature)?, &passkeys::decode(&passkey.key)?, passkey.alg, &challenge, site)?;
        let mut i = self.lock();
        // It may have been removed while the signature was being checked.
        let p = i.users.get_mut(&name).and_then(|u| u.passkeys.iter_mut().find(|p| p.id == reply.id)).ok_or("this passkey was removed")?;
        p.last_used = Some(now);
        self.save_users(&i)?;
        self.new_session(&mut i, &name, agent, now)
    }

    /// Who the token belongs to, if its session is still good.
    pub fn check(&self, token: &str, now: u64) -> Option<Who> {
        let key = token_key(token);
        let mut i = self.lock();
        let session = i.sessions.get(&key)?.clone();
        if !session.alive(now) {
            i.sessions.remove(&key);
            let _ = self.save_sessions(&i);
            return None;
        }
        let user = i.users.get(&session.user)?;
        if user.pending {
            return None;
        }
        let owner = user.owner;
        if now >= session.last_seen + TOUCH_SECS {
            i.sessions.get_mut(&key)?.last_seen = now;
            let _ = self.save_sessions(&i);
        }
        Some(Who { name: session.user, owner, session: public_id(&key) })
    }

    pub fn sessions(&self, who: &Who, now: u64) -> Vec<SessionInfo> {
        let mut out: Vec<SessionInfo> = self
            .lock()
            .sessions
            .iter()
            .filter(|(_, s)| s.user == who.name && s.alive(now))
            .map(|(k, s)| SessionInfo { id: public_id(k), created: s.created, last_seen: s.last_seen, agent: s.agent.clone(), current: public_id(k) == who.session })
            .collect();
        out.sort_by_key(|s| std::cmp::Reverse(s.last_seen));
        out
    }

    /// Ends one of the user's sessions.
    pub fn end_session(&self, user: &str, id: &str) -> Result<(), String> {
        let mut i = self.lock();
        i.sessions.retain(|k, s| !(s.user == user && public_id(k) == id));
        self.save_sessions(&i)
    }

    /// Ends every session of the user except `keep`.
    pub fn end_other_sessions(&self, user: &str, keep: &str) -> Result<(), String> {
        let mut i = self.lock();
        i.sessions.retain(|k, s| s.user != user || public_id(k) == keep);
        self.save_sessions(&i)
    }

    /// Changes the password, signs out the user's other sessions and disconnects their AI apps.
    pub fn change_password(&self, who: &Who, current: &str, new: &str) -> Result<(), String> {
        check_password(new)?;
        let user = self.lock().users.get(&who.name).cloned().ok_or("no such account")?;
        if !Self::password_matches(&user, current) {
            return Err("the current password is wrong".into());
        }
        let salt = random(16)?;
        let hash = hash_password(new, &salt)?;
        {
            let mut i = self.lock();
            let u = i.users.get_mut(&who.name).ok_or("no such account")?;
            u.salt = salt;
            u.hash = hash;
            self.save_users(&i)?;
            i.apps.forget(&who.name);
            self.save_apps(&i)?;
        }
        self.end_other_sessions(&who.name, &who.session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn with_owner() -> (tempfile::TempDir, Accounts) {
        let dir = tempfile::tempdir().unwrap();
        let a = Accounts::open(dir.path()).unwrap();
        a.create_first("ann", "correct horse", NOW).unwrap();
        (dir, a)
    }

    #[test]
    fn signing_in_needs_the_right_password() {
        let (dir, a) = with_owner();
        assert!(a.sign_in("ann", "wrong horse", "t", NOW).is_err());
        assert!(a.sign_in("bob", "correct horse", "t", NOW).is_err());
        let token = a.sign_in("ann", "correct horse", "t", NOW).unwrap();
        let who = a.check(&token, NOW).unwrap();
        assert!(who.owner && who.name == "ann");
        assert!(a.check("made-up", NOW).is_none());
        // Neither the password nor the token is in the files, and a restart keeps the session.
        let files = std::fs::read_to_string(dir.path().join(".auth/users.json")).unwrap() + &std::fs::read_to_string(dir.path().join(".auth/sessions.json")).unwrap();
        assert!(!files.contains("correct horse") && !files.contains(&token));
        assert!(Accounts::open(dir.path()).unwrap().check(&token, NOW).is_some());
    }

    #[test]
    fn sessions_expire_when_idle_or_old() {
        let (_dir, a) = with_owner();
        let token = a.sign_in("ann", "correct horse", "t", NOW).unwrap();
        assert!(a.check(&token, NOW + SESSION_IDLE_SECS - 1).is_some());
        // Using it keeps it alive, but not past the maximum age.
        let mut t = NOW + SESSION_IDLE_SECS - 1;
        while t + 86_400 < NOW + SESSION_MAX_SECS {
            t += 86_400;
            assert!(a.check(&token, t).is_some());
        }
        assert!(a.check(&token, NOW + SESSION_MAX_SECS).is_none());
        let idle = a.sign_in("ann", "correct horse", "t", NOW).unwrap();
        assert!(a.check(&idle, NOW + SESSION_IDLE_SECS).is_none());
    }

    #[test]
    fn repeated_wrong_passwords_have_to_wait() {
        let (_dir, a) = with_owner();
        for _ in 0..MAX_FAILURES {
            assert!(a.sign_in("ann", "nope nope", "t", NOW).is_err());
        }
        assert!(a.sign_in("ann", "correct horse", "t", NOW + 1).unwrap_err().contains("wait"));
        assert!(a.sign_in("ann", "correct horse", "t", NOW + LOCK_SECS + 1).is_ok());
    }

    #[test]
    fn changing_the_password_and_removing_accounts_end_sessions() {
        let (_dir, a) = with_owner();
        let here = a.sign_in("ann", "correct horse", "here", NOW).unwrap();
        let there = a.sign_in("ann", "correct horse", "there", NOW).unwrap();
        let who = a.check(&here, NOW).unwrap();
        assert_eq!(a.sessions(&who, NOW).len(), 2);
        assert!(a.change_password(&who, "bad guess!", "new password").is_err());
        a.change_password(&who, "correct horse", "new password").unwrap();
        assert!(a.check(&here, NOW).is_some() && a.check(&there, NOW).is_none());

        a.create("bob", "bob's password", NOW).unwrap();
        let bob = a.sign_in("bob", "bob's password", "t", NOW).unwrap();
        assert!(!a.check(&bob, NOW).unwrap().owner);
        assert!(a.remove("ann").is_err());
        a.remove("bob").unwrap();
        assert!(a.check(&bob, NOW).is_none());
    }

    #[test]
    fn a_passkey_signs_in_once_per_challenge_until_removed() {
        use crate::passkeys::{encode, fake::Device, ES256};
        let (dir, a) = with_owner();
        let site = Site::from_origin("http://localhost:8787").unwrap();
        let device = Device::new();
        let token = a.sign_in("ann", "correct horse", "t", NOW).unwrap();
        let who = a.check(&token, NOW).unwrap();
        let new = |challenge: &str| NewPasskey {
            name: "Laptop".into(),
            id: encode(b"credential-1"),
            client_data: encode(&Device::client_data("webauthn.create", challenge, &site.origin)),
            authenticator_data: encode(&Device::authenticator_data("localhost", 0x45)),
            public_key: encode(&device.public()),
            alg: ES256,
        };
        // Adding one needs the password and a challenge made for this person.
        let c = a.challenge(Some("ann"), NOW).unwrap();
        assert!(a.add_passkey(&who, "wrong horse", &new(&c), &site, NOW).is_err());
        assert!(a.add_passkey(&who, "correct horse", &new("made-up"), &site, NOW).is_err());
        let anyones = a.challenge(None, NOW).unwrap();
        assert!(a.add_passkey(&who, "correct horse", &new(&anyones), &site, NOW).is_err());
        a.add_passkey(&who, "correct horse", &new(&c), &site, NOW).unwrap();

        let reply = |challenge: &str| {
            let client = Device::client_data("webauthn.get", challenge, &site.origin);
            let auth = Device::authenticator_data("localhost", 0x05);
            PasskeyReply { id: encode(b"credential-1"), signature: encode(&device.sign(&auth, &client)), client_data: encode(&client), authenticator_data: encode(&auth) }
        };
        // It survives a restart, signs in, and the same reply cannot be used twice.
        let a = Accounts::open(dir.path()).unwrap();
        let c = a.challenge(None, NOW).unwrap();
        let session = a.sign_in_with_passkey(&reply(&c), &site, "t", NOW).unwrap();
        assert_eq!(a.check(&session, NOW).unwrap().name, "ann");
        assert!(a.sign_in_with_passkey(&reply(&c), &site, "t", NOW).is_err());
        let late = a.challenge(None, NOW).unwrap();
        assert!(a.sign_in_with_passkey(&reply(&late), &site, "t", NOW + CHALLENGE_SECS).is_err());

        a.remove_passkey("ann", &encode(b"credential-1")).unwrap();
        let c = a.challenge(None, NOW).unwrap();
        assert!(a.sign_in_with_passkey(&reply(&c), &site, "t", NOW).is_err());
    }

    #[test]
    fn names_and_passwords_are_checked() {
        let (_dir, a) = with_owner();
        for bad in ["", "../x", "Ann", "a b", "a/b"] {
            assert!(a.create(bad, "long enough password", NOW).is_err(), "{bad}");
        }
        assert!(a.create("carl", "short", NOW).is_err());
        assert!(a.create_first("eve", "long enough password", NOW).is_err());
    }

    #[test]
    fn sign_up_waits_for_the_owners_approval_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let a = Accounts::open(dir.path()).unwrap();
        assert!(a.sign_up("bob", "bob@example.com", "bob's password", true, NOW).unwrap_err().contains("no owner"));
        a.create_first("ann", "correct horse", NOW).unwrap();

        a.sign_up("bob", "Bob@Example.com", "bob's password", true, NOW).unwrap();
        assert!(a.users().iter().any(|u| u.name == "bob" && u.pending && !u.owner));
        assert_eq!(a.sign_in("bob", "bob's password", "t", NOW).unwrap_err(), PENDING);
        assert!(a.sign_in("bob", "wrong password", "t", NOW).unwrap_err().contains("wrong"));
        // The same name or address (in any case) cannot be taken twice.
        assert!(a.sign_up("bob", "other@example.com", "long enough password", true, NOW).is_err());
        assert!(a.sign_up("bobby", "bob@EXAMPLE.com", "long enough password", true, NOW).is_err());
        for bad in ["", "bob", "a@b", "a b@example.com", "x@example.com\nBcc: y@z.com", "<x@example.com>", "a@@example.com"] {
            assert!(a.sign_up("carl", bad, "long enough password", true, NOW).is_err(), "{bad}");
        }

        a.approve("bob").unwrap();
        assert!(a.approve("bob").is_err() && a.approve("ann").is_err());
        let token = a.sign_in("bob", "bob's password", "t", NOW).unwrap();
        assert!(!a.check(&token, NOW).unwrap().owner);
        // Approval and the address survive a restart.
        let a = Accounts::open(dir.path()).unwrap();
        assert_eq!(a.email_of("bob").as_deref(), Some("Bob@Example.com"));
        assert!(a.check(&token, NOW).is_some());

        // Open sign-up: usable at once.
        a.sign_up("dan", "dan@example.com", "dan's password", false, NOW).unwrap();
        assert!(a.sign_in("dan", "dan's password", "t", NOW).is_ok());
    }

    #[test]
    fn sign_ups_are_limited_per_hour() {
        let (_dir, a) = with_owner();
        // Cheap passwords would not make this faster: scrypt runs for each. Keep the count low.
        a.lock().sign_ups = vec![NOW; SIGN_UPS_PER_HOUR - 1];
        a.sign_up("bob", "bob@example.com", "bob's password", true, NOW).unwrap();
        assert!(a.sign_up("carl", "carl@example.com", "carl's password", true, NOW).unwrap_err().contains("too many"));
        a.sign_up("carl", "carl@example.com", "carl's password", true, NOW + HOUR).unwrap();
    }

    #[test]
    fn the_email_address_can_be_changed_only_with_the_password() {
        let (_dir, a) = with_owner();
        let who = a.check(&a.sign_in("ann", "correct horse", "t", NOW).unwrap(), NOW).unwrap();
        assert!(a.owner_email().is_none());
        assert!(a.set_email(&who, "wrong horse", "ann@example.com").is_err());
        assert!(a.set_email(&who, "correct horse", "not an address").is_err());
        a.set_email(&who, "correct horse", "ann@example.com").unwrap();
        assert_eq!(a.owner_email(), Some(("ann".into(), "ann@example.com".into())));
        a.create_with_email("bob", "bob's password", Some("bob@example.com"), NOW).unwrap();
        assert!(a.set_email(&who, "correct horse", "BOB@example.com").is_err());
        a.set_email(&who, "correct horse", "").unwrap();
        assert!(a.email_of("ann").is_none());
    }

    #[test]
    fn a_reset_link_works_once_within_the_hour_and_signs_out_everywhere() {
        let (dir, a) = with_owner();
        a.create_with_email("bob", "bob's password", Some("bob@example.com"), NOW).unwrap();
        let old = a.sign_in("bob", "bob's password", "t", NOW).unwrap();

        // Nothing for an unknown account or one without an address.
        assert_eq!(a.request_reset("zed", NOW).unwrap(), None);
        assert_eq!(a.request_reset("ann", NOW).unwrap(), None);
        // By name or by address, in any case.
        let mail = a.request_reset("BOB@example.COM", NOW).unwrap().unwrap();
        assert_eq!((mail.user.as_str(), mail.email.as_str()), ("bob", "bob@example.com"));
        // Asking again at once sends nothing; a minute later, a new link replaces the first.
        assert_eq!(a.request_reset("bob", NOW + 1).unwrap(), None);
        let newer = a.request_reset("bob", NOW + RESET_GAP_SECS).unwrap().unwrap();
        assert!(a.reset_password(&mail.token, "new password!", "t", NOW + RESET_GAP_SECS).is_err());
        // The token is not in the files, and the link survives a restart.
        let files = std::fs::read_to_string(dir.path().join(".auth/resets.json")).unwrap();
        assert!(!files.contains(&newer.token));
        let a = Accounts::open(dir.path()).unwrap();

        assert!(a.reset_password(&newer.token, "short", "t", NOW + 100).is_err());
        let session = a.reset_password(&newer.token, "new password!", "t", NOW + 100).unwrap();
        assert_eq!(a.check(&session, NOW + 100).unwrap().name, "bob");
        assert!(a.check(&old, NOW + 100).is_none(), "other sessions are signed out");
        assert!(a.sign_in("bob", "bob's password", "t", NOW + 100).is_err());
        assert!(a.sign_in("bob", "new password!", "t", NOW + 100).is_ok());
        // Used once: not again.
        assert!(a.reset_password(&newer.token, "another password", "t", NOW + 101).unwrap_err().contains("expired or was already used"));

        // Too late.
        let late = a.request_reset("bob", NOW + 1000).unwrap().unwrap();
        assert!(a.reset_password(&late.token, "another password", "t", NOW + 1000 + RESET_SECS).is_err());
        assert!(a.reset_password("made-up", "another password", "t", NOW + 1000).is_err());
    }

    #[test]
    fn reset_emails_to_one_account_are_limited() {
        let (_dir, a) = with_owner();
        a.create_with_email("bob", "bob's password", Some("bob@example.com"), NOW).unwrap();
        let sent = (0..10).filter(|k| a.request_reset("bob", NOW + k * RESET_GAP_SECS).unwrap().is_some()).count();
        assert_eq!(sent, RESETS_PER_ACCOUNT_HOUR);
        assert!(a.request_reset("bob", NOW + HOUR + 10 * RESET_GAP_SECS).unwrap().is_some());
        // An account waiting for approval gets no link.
        a.sign_up("carl", "carl@example.com", "carl's password", true, NOW).unwrap();
        assert_eq!(a.request_reset("carl", NOW).unwrap(), None);
    }
}
