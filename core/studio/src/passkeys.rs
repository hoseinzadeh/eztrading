//! Checking passkeys (WebAuthn): what the browser sends when a passkey is created and
//! when it is used to sign in.
//!
//! The browser hands over the new public key in standard (SPKI) form, and no proof of
//! which device made it is asked for, so none of the CBOR in the standard is needed.
//! Every use must carry a signature by that key over our one-time challenge, for our
//! site, with the person verified by the device (fingerprint, face or PIN).

use openssl::{hash::MessageDigest, pkey::Id, pkey::PKey, sha::sha256, sign::Verifier};
use serde::Deserialize;

/// COSE numbers of the signature kinds accepted: ES256 (Apple, Android, security keys)
/// and RS256 (Windows).
pub const ES256: i32 = -7;
pub const RS256: i32 = -257;

const USER_PRESENT: u8 = 0x01;
const USER_VERIFIED: u8 = 0x04;
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// URL-safe base64 without padding, as WebAuthn uses.
pub fn encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    out
}

pub fn decode(text: &str) -> Result<Vec<u8>, String> {
    let (mut out, mut bits, mut have) = (vec![], 0u32, 0);
    for c in text.trim_end_matches('=').bytes() {
        let v = ALPHABET.iter().position(|a| *a == c).ok_or("not base64")?;
        bits = (bits << 6) | v as u32;
        have += 6;
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
        }
    }
    Ok(out)
}

/// The site a passkey belongs to: its host name, and the exact origin of the page.
#[derive(Debug, Clone)]
pub struct Site {
    pub id: String,
    pub origin: String,
}

impl Site {
    /// From the `Origin` header of a request. A passkey needs a name, not a number.
    pub fn from_origin(origin: &str) -> Result<Site, String> {
        let rest = origin.strip_prefix("https://").or_else(|| origin.strip_prefix("http://")).ok_or("passkeys need a web page")?;
        let host = if rest.starts_with('[') { rest } else { rest.split(':').next().unwrap_or("") };
        if host.is_empty() || host.starts_with('[') || host.parse::<std::net::IpAddr>().is_ok() {
            return Err("passkeys don't work on a numeric address: open Studio at http://localhost instead".into());
        }
        Ok(Site { id: host.to_lowercase(), origin: origin.to_owned() })
    }
}

#[derive(Deserialize)]
struct ClientData {
    #[serde(rename = "type")]
    kind: String,
    challenge: String,
    origin: String,
}

/// The challenge inside what the browser signed, to look it up before checking the rest.
pub fn challenge_of(client_data: &[u8]) -> Result<String, String> {
    serde_json::from_slice::<ClientData>(client_data).map(|c| c.challenge).map_err(|_| "the browser's reply is not readable".into())
}

fn check_common(client_data: &[u8], authenticator_data: &[u8], kind: &str, challenge: &str, site: &Site) -> Result<(), String> {
    let c: ClientData = serde_json::from_slice(client_data).map_err(|_| "the browser's reply is not readable")?;
    if c.kind != kind || c.challenge != challenge {
        return Err("this reply is not for this request".into());
    }
    if c.origin != site.origin {
        return Err("this reply is for another web site".into());
    }
    // 32 bytes of site hash, 1 byte of flags, 4 bytes of counter.
    if authenticator_data.len() < 37 || authenticator_data[..32] != sha256(site.id.as_bytes()) {
        return Err("this passkey is for another web site".into());
    }
    let flags = authenticator_data[32];
    if flags & USER_PRESENT == 0 || flags & USER_VERIFIED == 0 {
        return Err("your device did not confirm it was you".into());
    }
    Ok(())
}

fn public_key(der: &[u8], alg: i32) -> Result<PKey<openssl::pkey::Public>, String> {
    let key = PKey::public_key_from_der(der).map_err(|_| "the passkey's key is not readable")?;
    match (alg, key.id()) {
        (ES256, Id::EC) | (RS256, Id::RSA) => Ok(key),
        _ => Err("this kind of passkey is not supported".into()),
    }
}

/// Checks the reply to "create a passkey".
pub fn verify_new(client_data: &[u8], authenticator_data: &[u8], key: &[u8], alg: i32, challenge: &str, site: &Site) -> Result<(), String> {
    check_common(client_data, authenticator_data, "webauthn.create", challenge, site)?;
    public_key(key, alg).map(|_| ())
}

/// Checks the reply to "sign in with a passkey" against the key saved for it.
pub fn verify_use(client_data: &[u8], authenticator_data: &[u8], signature: &[u8], key: &[u8], alg: i32, challenge: &str, site: &Site) -> Result<(), String> {
    check_common(client_data, authenticator_data, "webauthn.get", challenge, site)?;
    let key = public_key(key, alg)?;
    let mut signed = authenticator_data.to_vec();
    signed.extend_from_slice(&sha256(client_data));
    let ok = Verifier::new(MessageDigest::sha256(), &key).and_then(|mut v| v.verify_oneshot(signature, &signed)).unwrap_or(false);
    ok.then_some(()).ok_or_else(|| "the signature is wrong".into())
}

/// A software passkey, for tests.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use openssl::{ec::EcGroup, ec::EcKey, nid::Nid, pkey::Private, sign::Signer};

    pub struct Device(PKey<Private>);

    impl Device {
        pub fn new() -> Self {
            let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
            Device(PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap())
        }
        pub fn public(&self) -> Vec<u8> {
            self.0.public_key_to_der().unwrap()
        }
        pub fn client_data(kind: &str, challenge: &str, origin: &str) -> Vec<u8> {
            serde_json::to_vec(&serde_json::json!({ "type": kind, "challenge": challenge, "origin": origin })).unwrap()
        }
        pub fn authenticator_data(site: &str, flags: u8) -> Vec<u8> {
            let mut d = sha256(site.as_bytes()).to_vec();
            d.push(flags);
            d.extend_from_slice(&[0; 4]);
            d
        }
        pub fn sign(&self, authenticator_data: &[u8], client_data: &[u8]) -> Vec<u8> {
            let mut signed = authenticator_data.to_vec();
            signed.extend_from_slice(&sha256(client_data));
            Signer::new(MessageDigest::sha256(), &self.0).unwrap().sign_oneshot_to_vec(&signed).unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::Device;
    use super::*;

    #[test]
    fn base64_goes_there_and_back() {
        for n in 0..40u8 {
            let bytes: Vec<u8> = (0..n).map(|i| i.wrapping_mul(37).wrapping_add(250)).collect();
            assert_eq!(decode(&encode(&bytes)).unwrap(), bytes);
        }
        assert_eq!(encode(b"hello?>"), "aGVsbG8_Pg");
    }

    #[test]
    fn numeric_addresses_cannot_have_passkeys() {
        assert!(Site::from_origin("http://127.0.0.1:8787").is_err());
        assert!(Site::from_origin("http://[::1]:8787").is_err());
        assert_eq!(Site::from_origin("http://localhost:8787").unwrap().id, "localhost");
    }

    #[test]
    fn only_the_right_signature_for_this_site_and_challenge_passes() {
        let device = Device::new();
        let site = Site::from_origin("http://localhost:8787").unwrap();
        let client = Device::client_data("webauthn.get", "abc", &site.origin);
        let auth = Device::authenticator_data("localhost", 0x05);
        let sig = device.sign(&auth, &client);
        let key = device.public();
        verify_use(&client, &auth, &sig, &key, ES256, "abc", &site).unwrap();

        assert!(verify_use(&client, &auth, &sig, &key, ES256, "other", &site).is_err(), "another challenge");
        assert!(verify_use(&client, &auth, &sig, &Device::new().public(), ES256, "abc", &site).is_err(), "another key");
        assert!(verify_use(&client, &auth, &sig, &key, RS256, "abc", &site).is_err(), "another kind");
        let elsewhere = Device::client_data("webauthn.get", "abc", "http://evil.example");
        assert!(verify_use(&elsewhere, &auth, &device.sign(&auth, &elsewhere), &key, ES256, "abc", &site).is_err(), "another page");
        let other_site = Device::authenticator_data("evil.example", 0x05);
        assert!(verify_use(&client, &other_site, &device.sign(&other_site, &client), &key, ES256, "abc", &site).is_err(), "another site");
        let unverified = Device::authenticator_data("localhost", 0x01);
        assert!(verify_use(&client, &unverified, &device.sign(&unverified, &client), &key, ES256, "abc", &site).is_err(), "no fingerprint or PIN");
        let wrong_kind = Device::client_data("webauthn.create", "abc", &site.origin);
        assert!(verify_use(&wrong_kind, &auth, &device.sign(&auth, &wrong_kind), &key, ES256, "abc", &site).is_err(), "creation reply");
    }
}
