// "Connect by ID" handshake crypto, wire-compatible with the web builds
// (src/renderer/rendezvous.js and the code helpers in rtc.js).
//
//   viewer ──req (to topic(ID), key from ID)──────────────▶ host   shows Accept / Reject
//   viewer ◀──offer code + host reply topic (session key)── host   on Accept
//   viewer ──answer code (session key)────────────────────▶ host   → P2P connection
//
// The ID only locates the host and wraps the first message; everything after it uses a
// random per-request key, and each side pins the other's signing key.
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::Mutex;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use rand::Rng;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub type Key = [u8; 32];

const CODE_PREFIX: &str = "MD1-";

pub fn normalize_id(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// "123456789" → "123 456 789"
pub fn format_id(id: &str) -> String {
    let d = normalize_id(id);
    d.as_bytes().chunks(3).map(|c| std::str::from_utf8(c).unwrap_or("")).collect::<Vec<_>>().join(" ")
}

pub fn random_id() -> String {
    (100_000_000 + rand::random::<u32>() % 900_000_000).to_string()
}

pub fn topic_for_id(id: &str) -> String {
    hex::encode(Sha256::digest(format!("manydesk-topic-v1:{}", normalize_id(id)).as_bytes()))
}

pub fn random_topic() -> String {
    let mut b = [0u8; 32];
    rand::rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// PBKDF2-SHA256 (200 000 rounds) of the ID — slow on purpose, so cached.
pub fn key_for_id(id: &str) -> Key {
    static CACHE: Mutex<Option<HashMap<String, Key>>> = Mutex::new(None);
    let id = normalize_id(id);
    let mut g = CACHE.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    if let Some(k) = map.get(&id) {
        return *k;
    }
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(id.as_bytes(), b"manydesk-rv-v1", 200_000, &mut key);
    map.insert(id, key);
    key
}

/// A fresh per-request key and its base64 form (sent inside the ID-wrapped request).
pub fn new_session_key() -> (Key, String) {
    let mut k = [0u8; 32];
    rand::rng().fill_bytes(&mut k);
    (k, STANDARD.encode(k))
}

/// A key of its own for each label (here: each pinged ID) from one secret, and its base64
/// form: whoever learns one cannot use it to speak for another.
pub fn derive_key(base: &Key, label: &str) -> (Key, String) {
    let mut h = Sha256::new();
    h.update(b"manydesk-derive-v1\0");
    h.update(base);
    h.update(label.as_bytes());
    let k: Key = h.finalize().into();
    (k, STANDARD.encode(k))
}

pub fn import_session_key(b64: &str) -> Option<Key> {
    STANDARD.decode(b64).ok()?.try_into().ok()
}

/// AES-256-GCM: base64(iv ‖ ciphertext) of the JSON.
pub fn seal(key: &Key, obj: &Value) -> String {
    let cipher = Aes256Gcm::new(key.into());
    let mut iv = [0u8; 12];
    rand::rng().fill_bytes(&mut iv);
    let ct = cipher.encrypt(&Nonce::from(iv), obj.to_string().as_bytes()).unwrap_or_default();
    let mut out = iv.to_vec();
    out.extend_from_slice(&ct);
    STANDARD.encode(out)
}

/// None if it is not for us (wrong key) or tampered.
pub fn open(key: &Key, text: &str) -> Option<Value> {
    let bytes = STANDARD.decode(text).ok()?;
    if bytes.len() < 13 {
        return None;
    }
    let pt = Aes256Gcm::new(key.into()).decrypt(&Nonce::try_from(&bytes[..12]).ok()?, &bytes[12..]).ok()?;
    let v: Value = serde_json::from_slice(&pt).ok()?;
    v["t"].is_string().then_some(v)
}

/// Invite / answer codes: "MD1-" + base64url(deflate-raw(JSON)).
pub fn encode_code(obj: &Value) -> String {
    let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    let _ = z.write_all(obj.to_string().as_bytes());
    format!("{CODE_PREFIX}{}", URL_SAFE_NO_PAD.encode(z.finish().unwrap_or_default()))
}

/// The largest inflated invite/offer/answer code accepted.
const MAX_CODE_JSON: u64 = 256 * 1024;

pub fn decode_code(code: &str) -> Option<Value> {
    let clean: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    let body = clean.strip_prefix(CODE_PREFIX)?;
    let packed = URL_SAFE_NO_PAD.decode(body.trim_end_matches('=')).ok()?;
    // Inflated size is capped (a real code is a few KiB): a small deflate bomb would
    // otherwise grow to many MB of JSON before any check.
    let mut json = String::new();
    flate2::read::DeflateDecoder::new(&packed[..]).take(MAX_CODE_JSON + 1).read_to_string(&mut json).ok()?;
    if json.len() as u64 > MAX_CODE_JSON {
        return None;
    }
    let v: Value = serde_json::from_str(&json).ok()?;
    (v["v"] == 1 && (v.get("sdp").is_some() || v.get("mdp").is_some())).then_some(v)
}

/// The six-digit security code with a ManyDesk before 0.31.7, which commits to nothing
/// (see `security_code_v2`): shown in amber, it proves little.
pub fn security_code(a: &str, b: &str) -> String {
    let mut parts = [a, b];
    parts.sort();
    let h = Sha256::digest(parts.join("|").as_bytes());
    let n = ((h[0] as u32) << 16 | (h[1] as u32) << 8 | h[2] as u32) % 1_000_000;
    let s = format!("{n:06}");
    format!("{} {}", &s[..3], &s[3..])
}

/// What a viewer says about its certificate in the request, before it has seen the host's:
/// only the hash, so the host can later check that the certificate was chosen by then.
pub fn commitment(fp: &str) -> String {
    hex::encode(Sha256::digest(format!("manydesk-commit-v1|{}", fp.to_lowercase()).as_bytes()))
}

/// The security code when the viewer committed to its certificate first (`commitment`).
/// Six digits are few: someone in the middle who sees both certificates could make up
/// ones of their own until both screens show the same number. With the commitment each of
/// theirs is fixed before they learn the one it is combined with: one guess per session.
pub fn security_code_v2(host: &str, viewer: &str) -> String {
    let h = Sha256::digest(format!("manydesk-sas-v2|{}|{}", host.to_lowercase(), viewer.to_lowercase()).as_bytes());
    let n = u64::from_be_bytes(h[..8].try_into().unwrap()) % 1_000_000;
    let s = format!("{n:06}");
    format!("{} {}", &s[..3], &s[3..])
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_keys_differ_per_label() {
        let (base, _) = new_session_key();
        let (a, a64) = derive_key(&base, "111111111");
        let (b, _) = derive_key(&base, "222222222");
        assert_ne!(a, b);
        assert_eq!(import_session_key(&a64), Some(a));
        assert_eq!(derive_key(&base, "111111111").0, a);
    }

    #[test]
    fn code_inflation_is_capped() {
        // a few KiB that inflate to megabytes are refused, not parsed
        let big = serde_json::json!({ "v": 1, "mdp": { "cands": vec![0; 2_000_000] } });
        let code = encode_code(&big);
        assert!(code.len() < 64 * 1024, "{}", code.len());
        assert!(decode_code(&code).is_none());
    }

    #[test]
    fn code_roundtrip() {
        let v = serde_json::json!({ "v": 1, "t": "offer", "mdp": { "cands": ["1.2.3.4:5"], "fp": "ab", "token": "cd" } });
        assert_eq!(decode_code(&encode_code(&v)).unwrap(), v);
    }

    #[test]
    fn seal_roundtrip() {
        let (k, b64) = new_session_key();
        assert_eq!(import_session_key(&b64).unwrap(), k);
        let v = serde_json::json!({ "t": "req", "x": 1 });
        assert_eq!(open(&k, &seal(&k, &v)).unwrap(), v);
    }

    #[test]
    fn security_code_needs_the_committed_certificate() {
        let (h, v, other) = ("aa".repeat(32), "bb".repeat(32), "cc".repeat(32));
        assert_eq!(commitment(&v), commitment(&v.to_uppercase()));
        assert_ne!(commitment(&v), commitment(&other));
        let c = security_code_v2(&h, &v);
        assert_eq!(c.len(), 7);
        assert_eq!(c, security_code_v2(&h, &v));
        // roles count, and it is not the older code
        assert_ne!(c, security_code_v2(&v, &h));
        assert_ne!(c, security_code(&h, &v));
    }

    #[test]
    fn ids() {
        assert_eq!(format_id("123456789"), "123 456 789");
        assert_eq!(topic_for_id("123 456 789").len(), 64);
    }
}

/// What ManyDesk built with the earlier crate versions (sha2/hmac/pbkdf2 0.12, aes-gcm 0.10,
/// k256 0.13) made of fixed inputs: the newer crates must still speak with older peers.
#[cfg(test)]
mod older_peers {
    #[test]
    fn hashes_keys_and_macs_are_unchanged() {
        let key = crate::auth::derive("correct horse", "00112233445566778899aabbccddeeff");
        assert_eq!(hex::encode(key), "39a70e71973faa4f62f39fa302888b1c0cc64549baae17b1e44670137e07257a");
        assert_eq!(crate::auth::proof(&key, "nonce1", "hostfp", "viewerfp", Some(123456)), "583537fd0e0a8d2840cdf2f9c6b566ae520fcaf8c623cfa192d8f20993b51b03");
        assert_eq!(crate::auth::trust_proof(&"ab".repeat(32), "nonce1", "hostfp", "viewerfp"), "c3344b99c961db14441d5125d1b2b97ec090cb222bda43ed4c0b9556c7efe354");
        // RFC 6238's SHA-1 vector at 1111111109: 07081804
        assert_eq!(crate::auth::totp_at(b"12345678901234567890", 1111111109), 81804);
        let k = crate::rv::key_for_id("487812643");
        assert_eq!(hex::encode(k), "a0aea2f9c98da8f435ddada5b852df70499903149a53633398c759c19d9f1aa4");
        assert_eq!(crate::rv::derive_key(&k, "label").1, "ULuimvVnPH/ciQv3/MOKlLRHvOvUI9GTv7yvHWOj60M=");
    }

    #[test]
    fn an_older_peers_sealed_message_opens() {
        let k = crate::rv::key_for_id("487812643");
        let v = crate::rv::open(&k, "IkMXpTEkKjg5/afJUzBtKRF9M51RZhNn8R22sS1LizowfbsnFEB51ujUuix1Gg==").unwrap();
        assert_eq!(v, serde_json::json!({"t": "ping", "x": 1}));
        let again = crate::rv::seal(&k, &v);
        assert_eq!(crate::rv::open(&k, &again), Some(v));
    }

    #[test]
    fn an_older_peers_signature_verifies() {
        let public = "4f355bdcb7cc0af728ef3cceb9615d90684bb5b2ca5f859ab0f0b704075871aa";
        let sig = "465152e4a335a53f568ed57e1e94340f13a148cb3e50ee0caa9ac203fafb8890c7039b7e64d5bfb80e71443fef54772405a66e0784b4daa6fb51e5441134ddfe";
        assert!(crate::ident::verify(public, "ctx", &["a", "b"], sig));
        assert!(!crate::ident::verify(public, "ctx", &["a", "c"], sig));
    }
}
