//! Redaction helpers (EXT-05): recursive secret scrubbing for
//! values headed to logs, events, prompts, or API responses.
//!
//! [`redact_value`] is stronger than
//! `ishtar_core::services::sanitize_config_value`: it also drops
//! ciphertext/nonce/master-key keys and `secret_ref` references
//! (events and health payloads must carry neither). Known secret
//! values can additionally be scrubbed out of free text with
//! [`scrub_sentinels`].

use ishtar_core::services::{is_secret_config_key, normalize_secret_key};
use serde_json::Value;

/// EXT-06: free-text secret masking (`Bearer …`, `key=value`, URL
/// passwords) shared with the log writer and audit payload scrubber.
/// Re-exported here so log/event call sites already using this
/// module's helpers get one masking implementation.
pub use ishtar_core::services::audit_chain::scrub_sensitive_text;

/// Normalized forms (see `normalize_secret_key`): `master_key`,
/// `master-key`, and `masterKey` all normalize to `masterkey`.
const EXTRA_SECRET_KEYS: &[&str] = &[
    "ciphertext",
    "nonce",
    "masterkey",
    "ishtarmasterkey",
    "passphrase",
];

fn is_secret_ref_key(normalized: &str) -> bool {
    normalized == "secretref"
        || normalized == "secretrefs"
        || normalized.ends_with("secretref")
        || normalized.ends_with("secretrefs")
}

fn is_redacted_key(key: &str) -> bool {
    let normalized = normalize_secret_key(key);
    is_secret_config_key(key)
        || EXTRA_SECRET_KEYS.contains(&normalized.as_str())
        || is_secret_ref_key(&normalized)
}

/// Recursively remove secret-valued keys (including ciphertext,
/// nonce, and secret references) from a JSON value.
pub fn redact_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| !is_redacted_key(key))
                .map(|(key, entry)| (key.clone(), redact_value(entry)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        other => other.clone(),
    }
}

/// Replace every occurrence of each known secret value in `text`
/// with `[redacted]` (sentinel scrubbing for logs/errors).
pub fn scrub_sentinels(text: &str, sentinels: &[&str]) -> String {
    let mut cleaned = text.to_owned();
    for sentinel in sentinels {
        if !sentinel.is_empty() {
            cleaned = cleaned.replace(sentinel, "[redacted]");
        }
    }
    cleaned
}

/// Sentinel-scrub then bound to at most `limit` characters.
pub fn bound_scrub(text: &str, sentinels: &[&str], limit: usize) -> String {
    scrub_sentinels(text, sentinels)
        .chars()
        .take(limit.max(1))
        .collect()
}
