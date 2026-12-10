//! EXT-05 crypto/redaction unit tests (red first): ChaCha20-Poly1305
//! round trip, random nonces, wrong-key/tamper/truncation failures,
//! master-key decoding (base64/hex/raw), env + OS-keyring loading
//! (fails closed, never a plaintext fallback), and secret redaction.

use std::collections::BTreeMap;
use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ishtar_security::{
    CryptoError, KeyRing, KeyringStore, MasterKey, MemoryKeyringStore, SecretString,
    decode_master_key, redact_value, scrub_sentinels,
};
use serde_json::json;

const SENTINEL: &str = "SENTINEL-SECRET-VALUE-1234";

fn key(seed: u8) -> MasterKey {
    MasterKey::from_bytes([seed; 32])
}

fn b64(raw: &[u8]) -> String {
    STANDARD.encode(raw)
}

#[test]
fn encrypt_decrypt_round_trip_records_version_and_random_nonce() {
    let ring = KeyRing::single(key(1), 1).unwrap();
    let secret = SecretString::from(SENTINEL);
    let a = ring.encrypt(&secret).unwrap();
    let b = ring.encrypt(&secret).unwrap();
    assert_eq!(a.key_version, 1);
    assert_eq!(a.nonce.len(), 12);
    assert_ne!(a.ciphertext, SENTINEL.as_bytes());
    assert_ne!(a.nonce, b.nonce, "nonce must be random per encryption");
    assert_ne!(a.ciphertext, b.ciphertext);
    let opened = ring.decrypt(&a).unwrap();
    assert_eq!(opened.expose(), SENTINEL);
    // Debug renders never carry plaintext or key material.
    assert!(!format!("{secret:?}").contains(SENTINEL));
    assert!(!format!("{a:?}").contains(SENTINEL));
}

#[test]
fn wrong_key_tampered_truncated_and_unknown_version_fail_closed() {
    let ring = KeyRing::single(key(1), 1).unwrap();
    let other = KeyRing::single(key(2), 1).unwrap();
    let enc = ring.encrypt(&SecretString::from(SENTINEL)).unwrap();

    assert!(matches!(
        other.decrypt(&enc),
        Err(CryptoError::DecryptFailed)
    ));

    let mut tampered = enc.clone();
    tampered.ciphertext[0] ^= 0xff;
    assert!(matches!(
        ring.decrypt(&tampered),
        Err(CryptoError::DecryptFailed)
    ));

    let mut short_nonce = enc.clone();
    short_nonce.nonce.truncate(4);
    assert!(ring.decrypt(&short_nonce).is_err());

    let mut bad_version = enc.clone();
    bad_version.key_version = 99;
    assert!(ring.decrypt(&bad_version).is_err());

    let mut truncated = enc;
    truncated.ciphertext.truncate(4);
    assert!(ring.decrypt(&truncated).is_err());
}

#[test]
fn master_key_decode_accepts_base64_hex_and_raw_rejects_the_rest() {
    let raw = [7u8; 32];
    assert_eq!(
        decode_master_key(&b64(&raw)).unwrap(),
        MasterKey::from_bytes(raw)
    );
    assert_eq!(
        decode_master_key(&URL_SAFE_NO_PAD.encode(raw)).unwrap(),
        MasterKey::from_bytes(raw)
    );
    let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(decode_master_key(&hex).unwrap(), MasterKey::from_bytes(raw));
    let raw32 = "0123456789abcdef0123456789abcdef";
    assert_eq!(decode_master_key(raw32).unwrap().len(), 32);

    let bad = decode_master_key("SENTINEL-SHORT-KEY");
    assert!(bad.is_err());
    assert!(
        !bad.unwrap_err().to_string().contains("SENTINEL"),
        "decode errors must never echo key material"
    );
    assert!(decode_master_key(&b64(b"too short")).is_err());
}

#[test]
fn keyring_from_sources_reads_env_and_master_keys_json() {
    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("ISHTAR_MASTER_KEY".to_owned(), b64(&[1u8; 32]));
    env.insert("ISHTAR_MASTER_KEY_VERSION".to_owned(), "2".to_owned());
    env.insert(
        "ISHTAR_MASTER_KEYS".to_owned(),
        format!("{{\"1\": \"{}\"}}", b64(&[9u8; 32])),
    );
    let store = MemoryKeyringStore::default();
    let ring = KeyRing::from_sources(|name| env.get(name).cloned(), &store).unwrap();
    assert_eq!(ring.current_version(), 2);

    // v1 ciphertext (old key) still decrypts inside the window.
    let old_ring = KeyRing::single(key(9), 1).unwrap();
    let enc = old_ring.encrypt(&SecretString::from(SENTINEL)).unwrap();
    assert_eq!(enc.key_version, 1);
    assert_eq!(ring.decrypt(&enc).unwrap().expose(), SENTINEL);

    // New encryptions use the current (v2) key.
    let fresh = ring.encrypt(&SecretString::from(SENTINEL)).unwrap();
    assert_eq!(fresh.key_version, 2);
}

#[test]
fn keyring_falls_back_to_os_keyring_store_and_fails_closed_without_one() {
    // No env key: the injected OS-keyring store supplies the material.
    let store = MemoryKeyringStore::default();
    store.set("ishtar", "master-key", &b64(&[3u8; 32])).unwrap();
    let ring = KeyRing::from_sources(|_| None, &store).unwrap();
    assert_eq!(ring.current_version(), 1);
    let enc = ring.encrypt(&SecretString::from(SENTINEL)).unwrap();
    assert_eq!(ring.decrypt(&enc).unwrap().expose(), SENTINEL);

    // Neither env nor keyring: fails closed (no generated/plaintext key).
    let empty = MemoryKeyringStore::default();
    let err = KeyRing::from_sources(|_| None, &empty).unwrap_err();
    assert_eq!(err.code(), "master_key_unavailable");
    assert!(!err.to_string().contains(SENTINEL));

    // A ring cannot be built without its current key.
    let bad: BTreeMap<i32, MasterKey> = BTreeMap::new();
    assert!(KeyRing::new(1, bad).is_err());
}

#[test]
fn encrypt_with_arbitrary_key_supports_rotation_targets() {
    let enc = ishtar_security::encrypt_with_key(&key(5), 7, &SecretString::from(SENTINEL)).unwrap();
    assert_eq!(enc.key_version, 7);
    let ring = KeyRing::single(key(5), 7).unwrap();
    assert_eq!(ring.decrypt(&enc).unwrap().expose(), SENTINEL);
    let stale = KeyRing::single(key(6), 7).unwrap();
    assert!(stale.decrypt(&enc).is_err());
}

#[test]
fn redact_value_strips_secret_keys_recursively() {
    let input = json!({
        "name": "hook",
        "api_key": SENTINEL,
        "nested": {
            "password": SENTINEL,
            "_execution_token": SENTINEL,
            "execution_token": SENTINEL,
            "ciphertext": [1, 2, 3],
            "nonce": [4, 5],
            "Authorization": SENTINEL,
            "url": "https://example.com/hook"
        },
        "items": [{ "token": SENTINEL, "ok": 1 }]
    });
    let out = redact_value(&input);
    let text = out.to_string();
    assert!(!text.contains(SENTINEL), "redact leaked: {text}");
    assert!(!text.contains("ciphertext"), "redact leaked: {text}");
    assert!(!text.contains("nonce"), "redact leaked: {text}");
    assert_eq!(out["name"], "hook");
    assert_eq!(out["nested"]["url"], "https://example.com/hook");
    assert_eq!(out["items"][0]["ok"], 1);
}

#[test]
fn scrub_sentinels_replaces_known_secret_values_in_text() {
    let text = format!("failed with {SENTINEL} and again {SENTINEL}");
    let cleaned = scrub_sentinels(&text, &[SENTINEL]);
    assert!(!cleaned.contains(SENTINEL), "{cleaned}");
    assert!(cleaned.contains("[redacted]"));
}
