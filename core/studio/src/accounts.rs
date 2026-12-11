//! Accounts and sign-in sessions, kept in `<workspace>/.auth/` (owner-only files).
//!
//! Passwords are stored as salted scrypt hashes. A session is a random token in the
//! browser's cookie; only its SHA-256 is stored, so the files cannot be used to sign in.
//! Times are Unix seconds, passed in so that expiry can be tested.

use crate::passkeys::{self, Site};
use openssl::{memcmp, pkcs5, rand::rand_bytes, sha::sha256};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// A session ends this long after signing in, however much it is used.
pub const SESSION_MAX_SECS: u64 = 30 * 86_400;
/// ... or after this long without a request.
pub const SESSION_IDLE_SECS: u64 = 7 * 86_400;
const MIN_PASSWORD: usize = 8;
const MAX_PASSWORD: usize = 200;
/// Wrong passwords in a row before an account has to wait.
const MAX_FAILURES: u32 = 5;
const LOCK_SECS: u64 = 60;
/// `last_seen` is written to disk at most this often.
const TOUCH_SECS: u64 = 300;
/// How long a passkey request may take, and how many may be under way.
const CHALLENGE_SECS: u64 = 300;
const MAX_CHALLENGES: usize = 500;
const MAX_PASSKEYS: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct User {
    salt: String,
    hash: String,
    owner: bool,
    created: u64,
    #[serde(default)]
    passkeys: Vec<Passkey>,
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
}

pub struct Accounts {
    dir: PathBuf,
    inner: Mutex<Inner>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random(n: usize) -> Result<String, String> {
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

fn check_password(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD {
        return Err(format!("the password needs at least {MIN_PASSWORD} characters"));
    }
    if password.len() > MAX_PASSWORD {
        return Err("the password is too long".into());
    }
    Ok(())
}

fn read<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn write<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).map_err(fail)?;
    file.write_all(&serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?).map_err(fail)?;
    file.sync_all().map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(fail)
}

impl Accounts {
    pub fn open(workspace: &Path) -> Result<Self, String> {
        let dir = workspace.join(".auth");
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let _ = std::fs::write(dir.join(".gitignore"), "# Accounts and sessions: never commit these.\n*\n");
        let inner = Inner { users: read(&dir.join("users.json"))?, sessions: read(&dir.join("sessions.json"))?, ..Inner::default() };
        Ok(Self { dir, inner: Mutex::new(inner) })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn save_users(&self, i: &Inner) -> Result<(), String> {
        write(&self.dir.join("users.json"), &i.users)
    }

    fn save_sessions(&self, i: &Inner) -> Result<(), String> {
        write(&self.dir.join("sessions.json"), &i.sessions)
    }

    pub fn is_empty(&self) -> bool {
        self.lock().users.is_empty()
    }

    pub fn users(&self) -> Vec<UserInfo> {
        self.lock().users.iter().map(|(n, u)| UserInfo { name: n.clone(), owner: u.owner, created: u.created }).collect()
    }

    /// Adds an account. The first one is the owner.
    pub fn create(&self, name: &str, password: &str, now: u64) -> Result<(), String> {
        if !valid_name(name) {
            return Err("a username is 1 to 32 lowercase letters, digits, - or _".into());
        }
        check_password(password)?;
        let salt = random(16)?;
        let hash = hash_password(password, &salt)?;
        let mut i = self.lock();
        if i.users.contains_key(name) {
            return Err(format!("there is already an account called {name}"));
        }
        let owner = i.users.is_empty();
        i.users.insert(name.to_owned(), User { salt, hash, owner, created: now, passkeys: vec![] });
        self.save_users(&i).inspect_err(|_| {
            i.users.remove(name);
        })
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
        self.save_users(&i)?;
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
        let owner = i.users.get(&session.user)?.owner;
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

    /// Changes the password and signs out the user's other sessions.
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
}
