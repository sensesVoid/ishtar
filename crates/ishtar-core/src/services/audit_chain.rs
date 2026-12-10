//! Audit hash chain primitives and secret scrubbing (EXT-06).
//!
//! Chain definition (migration `0021_audit_chain` added the columns):
//!
//! ```text
//! hash_n = sha256(hash_{n-1} || canonical_json(row_n))   (hex)
//! ```
//!
//! where `hash_{n-1}` is the previous chained row's hex hash, or the
//! empty string for the first chained row (whose stored `prev_hash`
//! is `NULL`). `row_n` is exactly the stored content:
//! `id` (lowercase UUID), `actor_type`, `actor_id`, `action`,
//! `target_type`, `target_id`, `payload`, `created_at` (RFC 3339,
//! microsecond precision, `Z`). Rows written before the chain existed
//! keep `hash = prev_hash = NULL` and form a tolerated legacy prefix.
//!
//! Verification recomputes from the *stored* payload verbatim —
//! scrubbing happens once, at append time, before hashing — so a
//! tampered row that re-introduces secret keys still breaks the hash.
//!
//! [`scrub_sensitive_text`] masks secret-shaped free text (bearer
//! tokens, `key=value` pairs, URL passwords, …) for logs and audit
//! payloads. It is a safety net, not a parser: ambiguous prose is
//! masked rather than risk leaking a value.

use chrono::SecondsFormat;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::config_version_service::{is_secret_config_key, normalize_secret_key};
use crate::ports::{AuditLogRow, AuditMismatch, AuditVerifyReport};

/// Keys dropped from audit payloads in addition to the secret-key
/// predicate in `config_version_service` (ciphertext/nonce material
/// and master-key references must never enter an audit row), in
/// normalized form (see `normalize_secret_key`): `master_key`,
/// `master-key`, and `masterKey` all normalize to `masterkey`.
const EXTRA_SECRET_KEYS: &[&str] = &[
    "ciphertext",
    "nonce",
    "masterkey",
    "ishtarmasterkey",
    "passphrase",
];

/// Serialize a JSON value canonically: object keys sorted
/// recursively, no whitespace, strings/numbers via `serde_json`
/// (unicode emitted raw, numbers in their stored form). Array order
/// is preserved.
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            out.push_str(&serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned()));
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned()));
                out.push(':');
                write_canonical(&map[*key], out);
            }
            out.push('}');
        }
    }
}

/// Canonical JSON of one audit row's hashed content (see module docs).
pub fn canonical_row_json(row: &AuditLogRow) -> String {
    let mut map = Map::new();
    map.insert("id".to_owned(), json!(row.id.to_string()));
    map.insert("actor_type".to_owned(), json!(row.actor_type));
    map.insert(
        "actor_id".to_owned(),
        row.actor_id.as_ref().map_or(Value::Null, |v| json!(v)),
    );
    map.insert("action".to_owned(), json!(row.action));
    map.insert("target_type".to_owned(), json!(row.target_type));
    map.insert(
        "target_id".to_owned(),
        row.target_id.as_ref().map_or(Value::Null, |v| json!(v)),
    );
    map.insert("payload".to_owned(), row.payload.clone());
    map.insert(
        "created_at".to_owned(),
        json!(row.created_at.to_rfc3339_opts(SecondsFormat::Micros, true)),
    );
    canonical_json(&Value::Object(map))
}

/// `sha256(prev_hash || canonical_json(row))` as lowercase hex.
/// `prev` is the empty string for the first chained row.
pub fn compute_hash(prev_hash: &str, row: &AuditLogRow) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev_hash.as_bytes());
    hasher.update(canonical_row_json(row).as_bytes());
    format!("{:x}", hasher.finalize())
}

fn is_audit_secret_key(key: &str) -> bool {
    let normalized = normalize_secret_key(key);
    is_secret_config_key(key) || EXTRA_SECRET_KEYS.contains(&normalized.as_str())
}

/// Scrub a value before it is stored as an audit payload: drop
/// secret-valued keys recursively, then mask secret-shaped text in
/// every remaining string. Normal values pass through unchanged.
pub fn scrub_audit_payload(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| !is_audit_secret_key(key))
                .map(|(key, entry)| (key.clone(), scrub_audit_payload(entry)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(scrub_audit_payload).collect()),
        Value::String(text) => Value::String(scrub_sensitive_text(text)),
        other => other.clone(),
    }
}

/// Recompute the chain over `rows` (already ordered by
/// `(created_at, id)`) and report the first mismatch.
pub fn verify_chain(rows: &[AuditLogRow]) -> AuditVerifyReport {
    let chained_count = rows.iter().filter(|r| r.hash.is_some()).count() as u64;
    let total = rows.len() as u64;
    let mut legacy_prefix_count = 0u64;
    let mut checked = 0u64;
    let mut chain_started = false;
    let mut expected_prev = String::new();

    for row in rows {
        if !chain_started && row.hash.is_none() && row.prev_hash.is_none() {
            legacy_prefix_count += 1;
            continue;
        }
        chain_started = true;
        checked += 1;

        let actual_prev = row.prev_hash.clone().unwrap_or_default();
        let expected_hash = compute_hash(&expected_prev, row);

        let mismatch = if row.hash.is_none() {
            Some(AuditMismatch {
                id: row.id.to_string(),
                expected_hash: Some(expected_hash),
                actual_hash: None,
                expected_prev_hash: Some(expected_prev.clone()),
                actual_prev_hash: row.prev_hash.clone(),
                reason: "missing hash for chained audit row".to_owned(),
            })
        } else if actual_prev != expected_prev {
            Some(AuditMismatch {
                id: row.id.to_string(),
                expected_hash: Some(expected_hash),
                actual_hash: row.hash.clone(),
                expected_prev_hash: Some(expected_prev.clone()),
                actual_prev_hash: row.prev_hash.clone(),
                reason: "prev_hash mismatch".to_owned(),
            })
        } else if row.hash.as_deref() != Some(expected_hash.as_str()) {
            Some(AuditMismatch {
                id: row.id.to_string(),
                expected_hash: Some(expected_hash),
                actual_hash: row.hash.clone(),
                expected_prev_hash: Some(expected_prev.clone()),
                actual_prev_hash: row.prev_hash.clone(),
                reason: "hash mismatch".to_owned(),
            })
        } else {
            None
        };

        if let Some(first_mismatch) = mismatch {
            return AuditVerifyReport {
                ok: false,
                checked,
                legacy_prefix_count,
                chained_count,
                total,
                first_mismatch: Some(first_mismatch),
            };
        }
        expected_prev = row.hash.clone().unwrap_or_default();
    }

    AuditVerifyReport {
        ok: true,
        checked,
        legacy_prefix_count,
        chained_count,
        total,
        first_mismatch: None,
    }
}

// ---------------------------------------------------------------------------
// Free-text scrubbing
// ---------------------------------------------------------------------------

/// Word-ish secret markers searched case-insensitively. Longest
/// markers win ties at the same position. Hyphenated, spaced, and
/// concatenated (camelCase-flattened) spellings are listed alongside
/// snake_case (EXT-06 re-review finding 1), so `x-api-key`,
/// `api key`, `accessToken`, `masterKey`, and `passphrase` mask
/// exactly like their snake_case forms.
const SECRET_MARKERS: &[&str] = &[
    "_execution_token",
    "execution_token",
    "executiontoken",
    "ishtar_master_key",
    "x-api-key",
    "x_api_key",
    "api-key",
    "api key",
    "bearer_token",
    "bearertoken",
    "access_token",
    "accesstoken",
    "refresh_token",
    "refreshtoken",
    "client_secret",
    "clientsecret",
    "private_key",
    "private-key",
    "privatekey",
    "connection_string",
    "connectionstring",
    "database_url",
    "databaseurl",
    "master_key",
    "master-key",
    "masterkey",
    "auth_token",
    "authtoken",
    "idtoken",
    "authorization",
    "credential",
    "password",
    "passphrase",
    "api_key",
    "apikey",
    "bearer",
    "secret",
    "passwd",
    "token",
    "db_url",
];

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Mask the password in `scheme://user:password@host` URLs.
fn scrub_url_passwords(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(rel) = text[i..].find("://") {
            let scheme_end = i + rel + 3;
            let rest = &text[scheme_end..];
            if let Some(at) = rest.find('@') {
                let authority = &rest[..at];
                if let Some(colon) = authority.find(':') {
                    out.push_str(&text[i..scheme_end + colon + 1]);
                    out.push_str("[redacted]");
                    i = scheme_end + at;
                    continue;
                }
            }
            out.push_str(&text[i..scheme_end]);
            i = scheme_end;
        } else {
            out.push_str(&text[i..]);
            break;
        }
    }
    out
}

/// Mask the value token starting at `start` (after a key/separator).
/// Returns the index just past the masked value. Quoted values keep
/// their quotes.
fn mask_value(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    if start >= bytes.len() {
        return start;
    }
    if bytes[start] == b'"' || bytes[start] == b'\'' {
        let quote = bytes[start];
        let mut end = start + 1;
        while end < bytes.len() && bytes[end] != quote {
            end += 1;
        }
        end.min(bytes.len())
    } else {
        let mut end = start;
        while end < bytes.len()
            && !matches!(
                bytes[end],
                b' ' | b'\t'
                    | b'\n'
                    | b'\r'
                    | b'"'
                    | b'\''
                    | b','
                    | b';'
                    | b'&'
                    | b')'
                    | b']'
                    | b'}'
            )
        {
            end += 1;
        }
        end
    }
}

/// Replace secret values in free text with `[redacted]`.
///
/// Handles `Bearer <token>`, `Authorization: Bearer <token>`,
/// `key=value` / `key: value` / `"key": "value"` shapes for the
/// known secret keys, `key <value>` for bare keywords, and URL
/// passwords. Longest-identifier lookalikes such as `token_count`
/// or `max_tokens` are left alone.
pub fn scrub_sensitive_text(text: &str) -> String {
    let with_urls_masked = scrub_url_passwords(text);
    let lower = with_urls_masked.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(with_urls_masked.len());
    let mut i = 0usize;
    while i < bytes.len() {
        // Earliest marker occurrence at a word boundary.
        let mut best: Option<(usize, &'static str)> = None;
        for marker in SECRET_MARKERS {
            let mut from = i;
            while let Some(rel) = lower[from..].find(marker) {
                let at = from + rel;
                // `_` counts as a boundary so `my_execution_token=…`
                // is still masked; `token_count`-style lookalikes are
                // protected by the full-identifier check below.
                let boundary = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
                if boundary {
                    let better = match best {
                        None => true,
                        Some((best_at, best_marker)) => {
                            at < best_at || (at == best_at && marker.len() > best_marker.len())
                        }
                    };
                    if better {
                        best = Some((at, marker));
                    }
                    break;
                }
                from = at + 1;
            }
        }
        let Some((at, marker)) = best else {
            out.push_str(&with_urls_masked[i..]);
            break;
        };
        out.push_str(&with_urls_masked[i..at]);

        // Extend over the full identifier (e.g. `token_count`,
        // `secrets`) so lookalikes are not half-masked.
        let mut ident_end = at + marker.len();
        while ident_end < bytes.len() && is_ident_byte(bytes[ident_end]) {
            ident_end += 1;
        }
        let ident_is_exact = ident_end == at + marker.len();

        // Skip spaces / quotes between identifier and separator.
        let mut after = ident_end;
        while after < bytes.len() && matches!(bytes[after], b' ' | b'\t' | b'"' | b'\'') {
            after += 1;
        }
        let has_separator = after < bytes.len() && matches!(bytes[after], b':' | b'=');
        let ident_lower = &lower[at..ident_end];
        let bare_bearer = ident_lower == "bearer" && after > ident_end;
        let bare_keyword =
            ident_is_exact && after > ident_end && !has_separator && ident_lower != "bearer";

        if has_separator || bare_bearer || bare_keyword {
            let value_start_raw = if has_separator { after + 1 } else { ident_end };
            let mut value_start = value_start_raw;
            while value_start < bytes.len()
                && matches!(bytes[value_start], b' ' | b'\t' | b'"' | b'\'')
            {
                value_start += 1;
            }
            // Preserve everything up to the value (identifier,
            // separators, whitespace, opening quote).
            out.push_str(&with_urls_masked[at..value_start]);
            let quoted =
                value_start > value_start_raw && matches!(bytes[value_start - 1], b'"' | b'\'');
            let value_end = mask_value(&with_urls_masked, value_start);
            // `Authorization: Bearer <token>`: mask the scheme token
            // is not enough — also mask the credential after it.
            let first_token = &lower[value_start..value_end.min(lower.len())];
            let auth_scheme = ident_lower == "authorization"
                && (first_token == "bearer" || first_token == "basic");
            if quoted {
                out.push_str("[redacted]");
                if value_end < bytes.len() {
                    let quote = bytes[value_end];
                    out.push(quote as char);
                }
                i = (value_end + 1).min(bytes.len());
            } else if auth_scheme {
                out.push_str(&with_urls_masked[value_start..value_end]);
                let mut second = value_end;
                while second < bytes.len() && matches!(bytes[second], b' ' | b'\t') {
                    second += 1;
                }
                out.push_str(&with_urls_masked[value_end..second]);
                let second_end = mask_value(&with_urls_masked, second);
                out.push_str("[redacted]");
                i = second_end;
            } else {
                out.push_str("[redacted]");
                i = value_end;
            }
            if i <= at {
                i = at + marker.len();
            }
        } else {
            // Lookalike identifier (token_count, …): keep verbatim.
            out.push_str(&with_urls_masked[at..ident_end]);
            i = ident_end;
        }
    }
    out
}
