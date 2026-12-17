//! Secrets at rest in the config file.
//!
//! A hash (SHA-512 or any other) cannot be used to log in — Elasticsearch needs the
//! actual password on every request — so "hashed in the file" is not an option. What
//! can be done is real encryption with a key nobody stores: the key is derived from a
//! master password with PBKDF2-HMAC-SHA512 (600 000 rounds, random salt) and the
//! password is sealed with AES-256-GCM (random nonce, authenticated). The file then
//! holds `enc:v1:pbkdf2-sha512:<rounds>:<salt>:<nonce>:<ciphertext>` and nothing that
//! helps without the master password. A wrong master password fails authentication
//! cleanly instead of yielding garbage.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use base64::Engine;
use rand::RngCore;
use sha2::Sha512;

pub const PREFIX: &str = "enc:v1:pbkdf2-sha512:";
const ROUNDS: u32 = 600_000;

pub fn is_sealed(v: &str) -> bool {
    v.starts_with("enc:v1:")
}

fn derive(master: &str, salt: &[u8], rounds: u32) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha512>(master.as_bytes(), salt, rounds, &mut key);
    key
}

pub fn seal(plain: &str, master: &str) -> Result<String, String> {
    if master.is_empty() {
        return Err("master password must not be empty".into());
    }
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut salt);
    rand::thread_rng().fill_bytes(&mut nonce);
    let key = derive(master, &salt, ROUNDS);
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
    let ct = cipher.encrypt(Nonce::from_slice(&nonce), plain.as_bytes()).map_err(|e| e.to_string())?;
    Ok(format!("{PREFIX}{ROUNDS}:{}:{}:{}", B64.encode(salt), B64.encode(nonce), B64.encode(ct)))
}

#[derive(Debug, PartialEq)]
pub enum OpenError {
    NotSealed,
    Malformed,
    WrongMaster,
}

pub fn open(value: &str, master: &str) -> Result<String, OpenError> {
    let rest = value.strip_prefix(PREFIX).ok_or(OpenError::NotSealed)?;
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() != 4 {
        return Err(OpenError::Malformed);
    }
    let rounds: u32 = parts[0].parse().map_err(|_| OpenError::Malformed)?;
    let salt = B64.decode(parts[1]).map_err(|_| OpenError::Malformed)?;
    let nonce = B64.decode(parts[2]).map_err(|_| OpenError::Malformed)?;
    let ct = B64.decode(parts[3]).map_err(|_| OpenError::Malformed)?;
    // Never more rounds than this project seals with: a sealed value is only ever ours, and a
    // round count typed into a file (a backup somebody edited) would otherwise set how long
    // every attempt to open it keeps a core busy.
    if nonce.len() != 12 || !(1000..=ROUNDS).contains(&rounds) {
        return Err(OpenError::Malformed);
    }
    let key = derive(master, &salt, rounds);
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| OpenError::Malformed)?;
    let pt = cipher.decrypt(Nonce::from_slice(&nonce), ct.as_ref()).map_err(|_| OpenError::WrongMaster)?;
    String::from_utf8(pt).map_err(|_| OpenError::Malformed)
}

/// Prefix of a value sealed under a raw 32-byte key (`seal_with_key`), not a master password.
pub const KEY_PREFIX: &str = "enc:v1:key:";

/// AES-256-GCM under a random 32-byte key the caller holds, with `aad` bound in — so a sealed
/// value moved under another name no longer opens. For secrets the core keeps for itself (the
/// cluster passwords the Zabbix module hands over), where there is no master password to
/// derive from: the key is a file or an environment value, never next to what it seals unless
/// nothing better was configured.
pub fn seal_with_key(plain: &str, key: &[u8; 32], aad: &str) -> Result<String, String> {
    use aes_gcm::aead::Payload;
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let ct = cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: plain.as_bytes(), aad: aad.as_bytes() }).map_err(|e| e.to_string())?;
    Ok(format!("{KEY_PREFIX}{}:{}", B64.encode(nonce), B64.encode(ct)))
}

/// Prefix of a value sealed under a raw key and naming that key (`seal_with_kid`, 0.3.113):
/// `enc:v1:kid:<key id>:<nonce>:<ciphertext>`. Still `enc:v1:`, so everything that recognises a
/// sealed value (`is_sealed`, the config redaction) recognises this one.
pub const KID_PREFIX: &str = "enc:v1:kid:";

/// A key's id: the first 8 hex characters of SHA-256 over a fixed label and the key. Names the
/// key a value was sealed with, so a key ring opens it with that key and a rotation knows what
/// still needs sealing again. Not secret, and says nothing usable about the key.
pub fn key_id(key: &[u8; 32]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"elasticpro-cluster-secret-key-id\0");
    h.update(key);
    hex::encode(h.finalize())[..8].to_string()
}

/// `seal_with_key`, the key's id written in front (`KID_PREFIX`).
pub fn seal_with_kid(plain: &str, key: &[u8; 32], aad: &str) -> Result<String, String> {
    let legacy = seal_with_key(plain, key, aad)?;
    let rest = legacy.strip_prefix(KEY_PREFIX).ok_or("sealing failed")?;
    Ok(format!("{KID_PREFIX}{}:{rest}", key_id(key)))
}

/// The key id a sealed value names; `None` for one sealed before key ids (`KEY_PREFIX`).
pub fn sealed_key_id(value: &str) -> Option<&str> {
    value.strip_prefix(KID_PREFIX)?.split(':').next()
}

/// Every value in `text` with the shape `seal_with_kid` or `seal_with_key` writes — the prefix,
/// for `KID_PREFIX` an 8-hex key id and `:`, a base64 nonce of 12 bytes, `:`, and base64
/// ciphertext of at least the 16-byte tag — as the key id it names (`None`: sealed before key
/// ids). Text that only begins like one (`enc:v1:key:` typed as a name) is not one.
pub fn sealed_values_in(text: &[u8]) -> Vec<Option<String>> {
    let b64 = |c: &u8| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/');
    let run = |from: usize| from + text[from.min(text.len())..].iter().take_while(|c| b64(c)).count();
    let mut out = vec![];
    let mut i = 0;
    while let Some(off) = text[i..].windows(6).position(|w| w == b"enc:v1") {
        let at = i + off;
        i = at + 1;
        let rest = &text[at..];
        let (kid, body) = if rest.starts_with(KID_PREFIX.as_bytes()) {
            let s = at + KID_PREFIX.len();
            let id = &text[s..(s + 8).min(text.len())];
            if id.len() != 8 || !id.iter().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) || text.get(s + 8) != Some(&b':') {
                continue;
            }
            (Some(String::from_utf8_lossy(id).into_owned()), s + 9)
        } else if rest.starts_with(KEY_PREFIX.as_bytes()) {
            (None, at + KEY_PREFIX.len())
        } else {
            continue;
        };
        let n_end = run(body);
        if text.get(n_end) != Some(&b':') || B64.decode(&text[body..n_end]).ok().map(|n| n.len()) != Some(12) {
            continue;
        }
        let c_end = run(n_end + 1);
        if B64.decode(&text[n_end + 1..c_end]).is_ok_and(|c| c.len() >= 16) {
            out.push(kid);
            i = c_end;
        }
    }
    out
}

/// The inverse of `seal_with_key` and `seal_with_kid`. `WrongMaster` means the key or the `aad`
/// is not the one it was sealed with.
pub fn open_with_key(value: &str, key: &[u8; 32], aad: &str) -> Result<String, OpenError> {
    use aes_gcm::aead::Payload;
    let rest = match value.strip_prefix(KID_PREFIX) {
        Some(r) => r.split_once(':').ok_or(OpenError::Malformed)?.1,
        None => value.strip_prefix(KEY_PREFIX).ok_or(OpenError::NotSealed)?,
    };
    let (n, c) = rest.split_once(':').ok_or(OpenError::Malformed)?;
    let nonce = B64.decode(n).map_err(|_| OpenError::Malformed)?;
    let ct = B64.decode(c).map_err(|_| OpenError::Malformed)?;
    if nonce.len() != 12 {
        return Err(OpenError::Malformed);
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| OpenError::Malformed)?;
    let pt = cipher.decrypt(Nonce::from_slice(&nonce), Payload { msg: ct.as_ref(), aad: aad.as_bytes() }).map_err(|_| OpenError::WrongMaster)?;
    String::from_utf8(pt).map_err(|_| OpenError::Malformed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_round_count_above_ours_is_refused_before_any_work() {
        let sealed = seal("hello", "correct-horse-battery").unwrap();
        let rest = sealed.strip_prefix(PREFIX).unwrap();
        let mut parts: Vec<&str> = rest.split(':').collect();
        let raised = (ROUNDS + 1).to_string();
        parts[0] = &raised;
        let edited = format!("{PREFIX}{}", parts.join(":"));
        assert_eq!(open(&edited, "correct-horse-battery").unwrap_err(), OpenError::Malformed);
        assert_eq!(open(&sealed, "correct-horse-battery").unwrap(), "hello");
    }
    #[test]
    fn roundtrip_and_wrong_master() {
        let s = seal("p@ss wörd", "master-1").unwrap();
        assert!(is_sealed(&s));
        assert_eq!(open(&s, "master-1").unwrap(), "p@ss wörd");
        assert_eq!(open(&s, "master-2"), Err(OpenError::WrongMaster));
        assert_eq!(open("plain", "x"), Err(OpenError::NotSealed));
        assert_eq!(open("enc:v1:pbkdf2-sha512:bad", "x"), Err(OpenError::Malformed));
        // two seals of the same value differ (random salt + nonce)
        assert_ne!(s, seal("p@ss wörd", "master-1").unwrap());
    }

    #[test]
    fn a_key_seal_opens_only_with_its_key_and_its_name() {
        let k = [7u8; 32];
        let s = seal_with_key("hunter2", &k, "prod-es").unwrap();
        assert!(s.starts_with(KEY_PREFIX) && !s.contains("hunter2"));
        assert_eq!(open_with_key(&s, &k, "prod-es").unwrap(), "hunter2");
        assert_eq!(open_with_key(&s, &[8u8; 32], "prod-es"), Err(OpenError::WrongMaster));
        assert_eq!(open_with_key(&s, &k, "other-es"), Err(OpenError::WrongMaster), "moved under another name, it does not open");
        assert_ne!(s, seal_with_key("hunter2", &k, "prod-es").unwrap());
    }

    #[test]
    fn a_kid_seal_names_its_key_and_opens_like_the_old_form() {
        let (k1, k2) = ([1u8; 32], [2u8; 32]);
        assert_ne!(key_id(&k1), key_id(&k2));
        assert_eq!(key_id(&k1).len(), 8);
        let s = seal_with_kid("pw", &k1, "a").unwrap();
        assert!(s.starts_with(KID_PREFIX) && is_sealed(&s));
        assert_eq!(sealed_key_id(&s), Some(key_id(&k1).as_str()));
        assert_eq!(open_with_key(&s, &k1, "a").unwrap(), "pw");
        assert_eq!(open_with_key(&s, &k2, "a"), Err(OpenError::WrongMaster));
        let old = seal_with_key("pw", &k1, "a").unwrap();
        assert_eq!(sealed_key_id(&old), None, "a value sealed before key ids names none");
        assert_eq!(open_with_key(&old, &k1, "a").unwrap(), "pw");
    }
}
