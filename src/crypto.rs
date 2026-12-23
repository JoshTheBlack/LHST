//! Encryption at rest, random tokens and hashing.
//!
//! AES-256-GCM is used because a quantum computer only halves the effective strength of a
//! symmetric key, which still leaves 128 bits. Connections get their quantum resistance from
//! rustls, which offers the X25519MLKEM768 key exchange by default.

use aws_lc_rs::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    digest, hmac as mac, rand,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};

pub struct Vault(LessSafeKey);

impl Vault {
    pub fn new(secret: &str) -> Self {
        // The secret is already high-entropy, so it only needs shaping to 32 bytes, not stretching.
        let key = digest::digest(&digest::SHA256, format!("showtracker/vault/v1\0{secret}").as_bytes());
        Self(LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key.as_ref()).expect("SHA-256 output is 32 bytes")))
    }

    /// `purpose` is authenticated, so a value sealed for one use cannot be moved to another.
    pub fn seal(&self, purpose: &str, plain: &str) -> String {
        let nonce: [u8; 12] = random();
        let mut data = plain.as_bytes().to_vec();
        self.0.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(purpose), &mut data).expect("values are far below the AES-GCM size limit");
        B64.encode([&nonce[..], &data].concat())
    }

    pub fn open(&self, purpose: &str, sealed: &str) -> Option<String> {
        let raw = B64.decode(sealed).ok()?;
        let (nonce, data) = raw.split_at_checked(12)?;
        let mut data = data.to_vec();
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let plain = self.0.open_in_place(nonce, Aad::from(purpose), &mut data).ok()?;
        String::from_utf8(plain.to_vec()).ok()
    }
}

fn random<const N: usize>() -> [u8; N] {
    let mut out = [0; N];
    rand::fill(&mut out).expect("the operating system provides randomness");
    out
}

/// 256 bits of randomness, safe in URLs and cookies.
pub fn token() -> String {
    B64.encode(random::<32>())
}

/// Short random identifier for database rows. Not a secret.
pub fn id() -> String {
    hex(&random::<12>())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Tokens are stored only as hashes, so a leaked database cannot be used to sign in.
/// A fast hash is fine because the inputs are random, not human-chosen.
pub fn hash(value: &str) -> String {
    hex(digest::digest(&digest::SHA256, value.as_bytes()).as_ref())
}

pub fn hash_bytes(value: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, value).as_ref())
}

pub fn hmac(key: &[u8], text: &str) -> Vec<u8> {
    mac::sign(&mac::Key::new(mac::HMAC_SHA256, key), text.as_bytes()).as_ref().to_vec()
}

pub fn pkce_challenge(verifier: &str) -> String {
    B64.encode(digest::digest(&digest::SHA256, verifier.as_bytes()))
}

pub fn same(a: &str, b: &str) -> bool {
    aws_lc_rs::constant_time::verify_slices_are_equal(a.as_bytes(), b.as_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_values_round_trip_and_reject_tampering() {
        let v = Vault::new("0123456789abcdef0123456789abcdef");
        let s = v.seal("a", "secret");
        assert_eq!(v.open("a", &s).as_deref(), Some("secret"));
        assert_eq!(v.open("b", &s), None, "wrong purpose");
        assert_eq!(Vault::new("another-key-another-key-another-").open("a", &s), None);
        let mut raw = B64.decode(&s).unwrap();
        *raw.last_mut().unwrap() ^= 1;
        assert_eq!(v.open("a", &B64.encode(raw)), None);
        assert_eq!(v.open("a", ""), None);
        assert_ne!(s, v.seal("a", "secret"), "nonces must differ");
    }
}
