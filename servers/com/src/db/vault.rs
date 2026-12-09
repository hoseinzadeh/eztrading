//! Secrets (API keys, account tokens, passwords) are kept in the database encrypted, so a copy of
//! the database alone gives nothing away.
//!
//! - Cipher: AES-256-GCM, a fresh random 96-bit nonce for every write, and the secret's name as
//!   associated data, so a sealed value can't be moved to another name.
//! - Master key: 32 bytes, never in the database or the repository. It comes from (first match):
//!   1. the environment variable named by `master_key_env` (default `EZTRADING_MASTER_KEY`),
//!   2. the file named by `master_key_file` (first line),
//!   3. the output of `master_key_command`, for a system keychain, for example
//!      `security find-generic-password -s eztrading -w` (macOS) or
//!      `secret-tool lookup service eztrading` (Linux).
//!
//!   The key is written as base64 or as 64 hex digits; `ezt-db master-key new` makes one.
//! - Each record keeps the id of the key that sealed it (a hash of the key, not the key), so keys
//!   can be rotated: load the old key as a previous key and run [`Vault::rotate`].
//!
//! Without a master key nothing can read or write secrets: those calls fail with an error that
//! says how to set one. Decrypted values are only returned by [`Vault::open`]; listing and
//! exporting never include them.

use std::fmt;

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use base64::Engine;
use rand::RngCore;
use sha2::{Digest, Sha256};

use super::{
    config::DbConfig,
    store::{DbResult, SealedSecret},
    Store,
};
use crate::{
    failed,
    status::{ErrorCode, Status},
};

/// The environment variable that holds the master key unless `master_key_env` names another.
pub const DEFAULT_MASTER_KEY_ENV: &str = "EZTRADING_MASTER_KEY";
/// Previous master keys (comma-separated), readable while secrets are rotated to a new key.
pub const PREVIOUS_MASTER_KEYS_ENV: &str = "EZTRADING_MASTER_KEY_PREVIOUS";

const AAD_PREFIX: &[u8] = b"eztrading-secret/v1/";

fn err(msg: impl ToString) -> Status {
    failed!(msg.to_string(), ErrorCode::Database)
}

/// A 256-bit master key. It is never printed.
#[derive(Clone)]
pub struct MasterKey {
    key: [u8; 32],
    id: String,
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MasterKey({})", self.id)
    }
}

impl MasterKey {
    pub fn from_bytes(key: [u8; 32]) -> Self {
        let mut h = Sha256::new();
        h.update(b"eztrading master key id/");
        h.update(key);
        let digest = h.finalize();
        let id = format!("k1-{}", digest[..8].iter().map(|b| format!("{b:02x}")).collect::<String>());
        Self { key, id }
    }

    /// Read a key written as 64 hex digits or as base64 of 32 bytes.
    pub fn parse(text: &str) -> DbResult<Self> {
        let t = text.trim();
        let bytes = if t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()) {
            (0..32).map(|i| u8::from_str_radix(&t[2 * i..2 * i + 2], 16).unwrap()).collect::<Vec<u8>>()
        } else {
            base64::engine::general_purpose::STANDARD
                .decode(t)
                .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(t))
                .map_err(|_| err("the master key must be 32 bytes written as base64 or 64 hex digits"))?
        };
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|_| err("the master key must be exactly 32 bytes (base64 or 64 hex digits)"))?;
        Ok(Self::from_bytes(key))
    }

    /// A new random key, written as base64.
    pub fn generate() -> String {
        let mut key = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut key);
        base64::engine::general_purpose::STANDARD.encode(key)
    }

    /// The key's id: a short hash, safe to store and print.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The master key a config points to, if one is set.
    pub fn load(cfg: &DbConfig) -> DbResult<Option<Self>> {
        let var = cfg.master_key_env.as_deref().unwrap_or(DEFAULT_MASTER_KEY_ENV);
        if let Ok(v) = std::env::var(var) {
            if !v.trim().is_empty() {
                return Self::parse(&v).map(Some).map_err(|e| err(format!("{var}: {}", what(&e))));
            }
        }
        if let Some(file) = &cfg.master_key_file {
            let file = super::config::expand_home(file);
            let text = std::fs::read_to_string(&file)
                .map_err(|e| err(format!("could not read the master key file {file}: {e}")))?;
            let line = text.lines().next().unwrap_or("");
            return Self::parse(line).map(Some).map_err(|e| err(format!("{file}: {}", what(&e))));
        }
        if let Some(cmd) = &cfg.master_key_command {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::inherit())
                .output()
                .map_err(|e| err(format!("could not run master_key_command: {e}")))?;
            if !out.status.success() {
                return Err(err(format!("master_key_command failed ({})", out.status)));
            }
            let text = String::from_utf8_lossy(&out.stdout);
            return Self::parse(text.lines().next().unwrap_or(""))
                .map(Some)
                .map_err(|e| err(format!("master_key_command: {}", what(&e))));
        }
        Ok(None)
    }

    /// Previous keys from `EZTRADING_MASTER_KEY_PREVIOUS` (comma-separated), for rotation.
    pub fn load_previous() -> DbResult<Vec<Self>> {
        match std::env::var(PREVIOUS_MASTER_KEYS_ENV) {
            Ok(v) => v.split(',').filter(|s| !s.trim().is_empty()).map(Self::parse).collect(),
            Err(_) => Ok(vec![]),
        }
    }
}

fn what(s: &Status) -> String {
    match s {
        Status::Failed(e) => e.what().to_owned(),
        other => other.to_string(),
    }
}

/// How to set a master key, for error messages.
pub fn no_key_help(cfg: &DbConfig) -> String {
    format!(
        "no master key is set, so secrets can't be read or saved. Set {} (or master_key_file or \
         master_key_command in [database]) to a 32-byte key; `ezt-db master-key new` makes one",
        cfg.master_key_env.as_deref().unwrap_or(DEFAULT_MASTER_KEY_ENV)
    )
}

/// Seals and opens secrets with the current master key; previous keys can still open.
#[derive(Clone, Debug)]
pub struct Vault {
    current: MasterKey,
    previous: Vec<MasterKey>,
}

impl Vault {
    pub fn new(current: MasterKey) -> Self {
        Self { current, previous: vec![] }
    }

    /// Also open secrets sealed with these keys (for rotation).
    pub fn with_previous(mut self, keys: Vec<MasterKey>) -> Self {
        self.previous.extend(keys.into_iter().filter(|k| k.id != self.current.id));
        self
    }

    /// The vault a config points to: its master key and any previous keys. Fails with a clear
    /// message when no master key is set.
    pub fn for_config(cfg: &DbConfig) -> DbResult<Self> {
        let key = MasterKey::load(cfg)?.ok_or_else(|| err(no_key_help(cfg)))?;
        Ok(Self::new(key).with_previous(MasterKey::load_previous()?))
    }

    pub fn key_id(&self) -> &str {
        self.current.id()
    }

    fn aad(name: &str) -> Vec<u8> {
        [AAD_PREFIX, name.as_bytes()].concat()
    }

    /// Encrypt a value for the secret called `name`.
    pub fn seal(&self, name: &str, value: &str) -> DbResult<SealedSecret> {
        let cipher = Aes256Gcm::new_from_slice(&self.current.key).map_err(|_| err("invalid master key"))?;
        let mut nonce = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let aad = Self::aad(name);
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: value.as_bytes(), aad: &aad })
            .map_err(|_| err("could not encrypt the secret"))?;
        Ok(SealedSecret {
            name: name.to_owned(),
            key_id: self.current.id.clone(),
            nonce: nonce.to_vec(),
            ciphertext,
            version: 0,
            created_at: None,
            updated_at: None,
        })
    }

    /// Decrypt a stored secret.
    pub fn open(&self, s: &SealedSecret) -> DbResult<String> {
        let key = std::iter::once(&self.current)
            .chain(self.previous.iter())
            .find(|k| k.id == s.key_id)
            .ok_or_else(|| {
                err(format!(
                    "secret '{}' was sealed with master key {}, but the key set now is {}; load the old key in {} to read it",
                    s.name, s.key_id, self.current.id, PREVIOUS_MASTER_KEYS_ENV
                ))
            })?;
        if s.nonce.len() != 12 {
            return Err(err(format!("secret '{}' is damaged (bad nonce)", s.name)));
        }
        let cipher = Aes256Gcm::new_from_slice(&key.key).map_err(|_| err("invalid master key"))?;
        let aad = Self::aad(&s.name);
        let plain = cipher
            .decrypt(Nonce::from_slice(&s.nonce), Payload { msg: &s.ciphertext, aad: &aad })
            .map_err(|_| err(format!("secret '{}' could not be decrypted: wrong key or damaged data", s.name)))?;
        String::from_utf8(plain).map_err(|_| err(format!("secret '{}' is not text", s.name)))
    }

    /// Save a secret, sealed with the current key; returns its new version.
    pub fn put(&self, store: &mut dyn Store, name: &str, value: &str) -> DbResult<i64> {
        super::configs::check_secret_name(name)?;
        store.secret_put(&self.seal(name, value)?)
    }

    /// Read and decrypt a secret.
    pub fn get(&self, store: &mut dyn Store, name: &str) -> DbResult<Option<String>> {
        store.secret_get(name)?.map(|s| self.open(&s)).transpose()
    }

    /// Re-seal every secret that isn't sealed with the current key; returns their names.
    pub fn rotate(&self, store: &mut dyn Store) -> DbResult<Vec<String>> {
        super::store::transaction(store, |store| {
            let mut done = vec![];
            for info in store.secret_list()? {
                if info.key_id == self.current.id {
                    continue;
                }
                let Some(sealed) = store.secret_get(&info.name)? else { continue };
                let value = self.open(&sealed)?;
                store.secret_put(&self.seal(&info.name, &value)?)?;
                done.push(info.name);
            }
            Ok::<_, Status>(done)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(b: u8) -> MasterKey {
        MasterKey::from_bytes([b; 32])
    }

    #[test]
    fn seal_and_open() {
        let v = Vault::new(key(1));
        let s = v.seal("tradier.token", "abc123").unwrap();
        assert_eq!(s.key_id, key(1).id());
        assert!(!s.ciphertext.windows(6).any(|w| w == b"abc123"));
        assert_eq!(v.open(&s).unwrap(), "abc123");
        // A fresh nonce every time.
        assert_ne!(v.seal("tradier.token", "abc123").unwrap().nonce, s.nonce);
    }

    #[test]
    fn bound_to_name_and_key() {
        let v = Vault::new(key(1));
        let mut s = v.seal("a", "secret").unwrap();
        s.name = "b".into();
        assert!(v.open(&s).is_err(), "a sealed value can't move to another name");
        let s = v.seal("a", "secret").unwrap();
        let other = Vault::new(key(2));
        assert!(other.open(&s).unwrap_err().to_string().contains("sealed with master key"));
        let rotated = Vault::new(key(2)).with_previous(vec![key(1)]);
        assert_eq!(rotated.open(&s).unwrap(), "secret");
        let mut bad = s.clone();
        bad.ciphertext[0] ^= 1;
        assert!(v.open(&bad).is_err());
    }

    #[test]
    fn key_formats() {
        let b64 = MasterKey::generate();
        let k = MasterKey::parse(&b64).unwrap();
        let hex: String = k.key.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(MasterKey::parse(&hex).unwrap().id(), k.id());
        assert!(MasterKey::parse("short").is_err());
        assert!(!format!("{k:?}").contains(&b64));
    }

    #[test]
    fn master_key_sources() {
        let dir = std::env::temp_dir().join(format!("ezt-vault-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("key");
        let k = MasterKey::generate();
        std::fs::write(&file, format!("{k}\n")).unwrap();
        let cfg = DbConfig {
            master_key_env: Some("EZT_TEST_NO_SUCH_KEY_VAR".into()),
            master_key_file: Some(file.display().to_string()),
            ..Default::default()
        };
        assert_eq!(MasterKey::load(&cfg).unwrap().unwrap().id(), MasterKey::parse(&k).unwrap().id());
        let cfg = DbConfig {
            master_key_env: Some("EZT_TEST_NO_SUCH_KEY_VAR".into()),
            master_key_command: Some(format!("echo {k}")),
            ..Default::default()
        };
        assert_eq!(MasterKey::load(&cfg).unwrap().unwrap().id(), MasterKey::parse(&k).unwrap().id());
        let none = DbConfig { master_key_env: Some("EZT_TEST_NO_SUCH_KEY_VAR".into()), ..Default::default() };
        assert!(MasterKey::load(&none).unwrap().is_none());
        assert!(Vault::for_config(&none).unwrap_err().to_string().contains("no master key"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
