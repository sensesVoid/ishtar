//! EXT-06: canonical JSON, audit hash chain, and secret scrubbing
//! (pure core logic; DB-backed chain tests live in ishtar-database).

use chrono::{DateTime, Utc};
use ishtar_core::metrics::{MemoryMetrics, RequestMetricsSnapshot};
use ishtar_core::ports::AuditLogRow;
use ishtar_core::services::audit_chain::{
    canonical_json, canonical_row_json, compute_hash, scrub_audit_payload, scrub_sensitive_text,
    verify_chain,
};
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

fn row(n: u8) -> AuditLogRow {
    AuditLogRow {
        id: Uuid::from_u128(n as u128),
        actor_type: "user".to_owned(),
        actor_id: Some("local".to_owned()),
        action: "test.action".to_owned(),
        target_type: "session".to_owned(),
        target_id: Some("t-1".to_owned()),
        payload: json!({"b": 2, "a": [1, "héllo", null]}),
        created_at: DateTime::<Utc>::from_timestamp(1_700_000_000 + n as i64, 123_456_000)
            .expect("timestamp"),
        prev_hash: None,
        hash: None,
    }
}

fn chained(rows: &mut [AuditLogRow]) {
    let mut prev = String::new();
    for r in rows.iter_mut() {
        let hash = compute_hash(&prev, r);
        r.prev_hash = if prev.is_empty() {
            None
        } else {
            Some(prev.clone())
        };
        r.hash = Some(hash.clone());
        prev = hash;
    }
}

#[test]
fn canonical_json_sorts_keys_recursively_without_whitespace() {
    let value = json!({"z": {"b": 2, "a": 1}, "a": [{"d": 4, "c": 3}], "m": null});
    assert_eq!(
        canonical_json(&value),
        "{\"a\":[{\"c\":3,\"d\":4}],\"m\":null,\"z\":{\"a\":1,\"b\":2}}"
    );
}

#[test]
fn canonical_json_preserves_unicode_numbers_and_arrays() {
    let value = json!({"text": "héllo\nworld", "n": 1.5, "i": -3, "arr": [3, 1, 2]});
    assert_eq!(
        canonical_json(&value),
        "{\"arr\":[3,1,2],\"i\":-3,\"n\":1.5,\"text\":\"héllo\\nworld\"}"
    );
}

#[test]
fn canonical_row_uses_lowercase_id_and_rfc3339_micros() {
    let r = row(1);
    let text = canonical_row_json(&r);
    // id is a small u128; its Display form is lowercase hex with dashes.
    assert!(text.contains(&format!("\"id\":\"{}\"", r.id)), "{text}");
    assert!(
        text.contains("\"created_at\":\"2023-11-14T22:13:21.123456Z\""),
        "{text}"
    );
    assert!(text.contains("\"actor_id\":\"local\""), "{text}");
    assert!(text.contains("\"target_id\":\"t-1\""), "{text}");
}

#[test]
fn hash_chain_round_trips_and_links_prev_hash() {
    let mut rows = vec![row(1), row(2), row(3)];
    chained(&mut rows);
    assert_eq!(rows[0].prev_hash, None);
    assert_eq!(rows[1].prev_hash, rows[0].hash);
    assert_eq!(rows[2].prev_hash, rows[1].hash);
    for h in rows.iter().map(|r| r.hash.as_deref().unwrap()) {
        assert_eq!(h.len(), 64);
        assert!(
            h.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }
    let report = verify_chain(&rows);
    assert!(report.ok, "{report:?}");
    assert_eq!(report.total, 3);
    assert_eq!(report.chained_count, 3);
    assert_eq!(report.checked, 3);
    assert_eq!(report.legacy_prefix_count, 0);
    assert!(report.first_mismatch.is_none());
}

#[test]
fn tampered_payload_is_detected_at_the_right_row() {
    let mut rows = vec![row(1), row(2), row(3)];
    chained(&mut rows);
    rows[1].payload = json!({"evil": true});
    let report = verify_chain(&rows);
    assert!(!report.ok);
    let mismatch = report.first_mismatch.as_ref().expect("mismatch");
    assert_eq!(mismatch.id, rows[1].id.to_string());
    assert_eq!(mismatch.actual_hash, rows[1].hash);
    assert!(mismatch.expected_hash.is_some());
    assert!(mismatch.expected_hash != mismatch.actual_hash);
    assert!(!mismatch.reason.is_empty());
    // The report must not carry payloads.
    let encoded = serde_json::to_string(&report).unwrap();
    assert!(!encoded.contains("evil"), "{encoded}");
}

#[test]
fn tampered_hash_and_prev_hash_are_detected() {
    let mut rows = vec![row(1), row(2)];
    chained(&mut rows);
    rows[1].hash = Some("0".repeat(64));
    let report = verify_chain(&rows);
    assert!(!report.ok);
    assert_eq!(report.first_mismatch.unwrap().id, rows[1].id.to_string());

    let mut rows = vec![row(1), row(2)];
    chained(&mut rows);
    rows[1].prev_hash = Some("f".repeat(64));
    let report = verify_chain(&rows);
    assert!(!report.ok);
    assert_eq!(report.first_mismatch.unwrap().id, rows[1].id.to_string());
}

#[test]
fn legacy_null_prefix_is_tolerated_and_first_chained_row_anchors_empty_prev() {
    let mut legacy = row(1);
    // hash/prev_hash stay NULL.
    let mut rows = vec![row(2), row(3)];
    chained(&mut rows);
    legacy.hash = None;
    legacy.prev_hash = None;
    let all = vec![legacy, rows[0].clone(), rows[1].clone()];
    let report = verify_chain(&all);
    assert!(report.ok, "{report:?}");
    assert_eq!(report.legacy_prefix_count, 1);
    assert_eq!(report.chained_count, 2);
    assert_eq!(report.total, 3);
}

#[test]
fn unchained_row_after_chain_start_is_a_mismatch() {
    let mut rows = vec![row(1), row(2)];
    chained(&mut rows);
    let mut gap = row(3);
    gap.prev_hash = None;
    gap.hash = None;
    rows.push(gap);
    let report = verify_chain(&rows);
    assert!(!report.ok);
    assert!(report.first_mismatch.unwrap().reason.contains("hash"));
}

#[test]
fn scrub_audit_payload_removes_secret_keys_and_masks_secret_text() {
    let payload = json!({
        "path": "a.txt",
        "api_key": "SENTINEL-APIKEY",
        "nested": {"password": "SENTINEL-PW", "_execution_token": "SENTINEL-TOK", "note": "Bearer SENTINEL-BEARER done"},
        "list": [{"Authorization": "Bearer SENTINEL-AUTH"}, {"master_key": "SENTINEL-MASTER"}],
        "execution_token": "SENTINEL-EXEC",
        "content": "hello"
    });
    let scrubbed = scrub_audit_payload(&payload);
    let encoded = serde_json::to_string(&scrubbed).unwrap();
    for sentinel in [
        "SENTINEL-APIKEY",
        "SENTINEL-PW",
        "SENTINEL-TOK",
        "SENTINEL-BEARER",
        "SENTINEL-AUTH",
        "SENTINEL-MASTER",
        "SENTINEL-EXEC",
        "api_key",
        "_execution_token",
    ] {
        assert!(
            !encoded.contains(sentinel),
            "{sentinel} leaked in {encoded}"
        );
    }
    assert_eq!(scrubbed["path"], "a.txt");
    assert_eq!(scrubbed["content"], "hello");
}

#[test]
fn scrub_audit_payload_drops_hyphenated_camelcase_and_spaced_secret_keys() {
    // EXT-06 re-review finding 1: variant spellings of secret keys
    // must be dropped from persisted audit payloads just like
    // snake_case, while references and lookalikes survive.
    let payload = json!({
        "x-api-key": "VARIANT-XAPIKEY",
        "api-key": "VARIANT-APIKEY",
        "api key": "VARIANT-SPACEAPIKEY",
        "x_api_key": "VARIANT-X_APIKEY",
        "accessToken": "VARIANT-ACCESS",
        "executionToken": "VARIANT-EXEC",
        "masterKey": "VARIANT-MASTER",
        "master-key": "VARIANT-MASTER-HYPHEN",
        "privateKey": "VARIANT-PRIVATE",
        "bearerToken": "VARIANT-BEARER",
        "passphrase": "VARIANT-PASS",
        "nested": {"clientSecret": "VARIANT-CLIENT", "keep": "yes"},
        "secret_ref": "ref-1",
        "secret_refs": ["ref-2"],
        "secretRef": "ref-3",
        "max_tokens": 40,
        "token_count": 3,
        "maxTokens": 41,
        "tokenCount": 4,
        "theme": "dark",
        "name": "innocent"
    });
    let scrubbed = scrub_audit_payload(&payload);
    let encoded = serde_json::to_string(&scrubbed).unwrap();
    for leaked in [
        "VARIANT-XAPIKEY",
        "VARIANT-APIKEY",
        "VARIANT-SPACEAPIKEY",
        "VARIANT-X_APIKEY",
        "VARIANT-ACCESS",
        "VARIANT-EXEC",
        "VARIANT-MASTER",
        "VARIANT-MASTER-HYPHEN",
        "VARIANT-PRIVATE",
        "VARIANT-BEARER",
        "VARIANT-PASS",
        "VARIANT-CLIENT",
        "x-api-key",
        "accessToken",
        "executionToken",
        "masterKey",
        "privateKey",
        "bearerToken",
        "passphrase",
        "clientSecret",
    ] {
        assert!(!encoded.contains(leaked), "{leaked} leaked in {encoded}");
    }
    // References, lookalikes, and innocent keys/values survive.
    assert_eq!(scrubbed["secret_ref"], "ref-1");
    assert_eq!(scrubbed["secret_refs"], json!(["ref-2"]));
    assert_eq!(scrubbed["secretRef"], "ref-3");
    assert_eq!(scrubbed["max_tokens"], 40);
    assert_eq!(scrubbed["token_count"], 3);
    assert_eq!(scrubbed["maxTokens"], 41);
    assert_eq!(scrubbed["tokenCount"], 4);
    assert_eq!(scrubbed["theme"], "dark");
    assert_eq!(scrubbed["name"], "innocent");
    assert_eq!(scrubbed["nested"]["keep"], "yes");
}

#[test]
fn scrub_sensitive_text_masks_hyphenated_camelcase_and_spaced_variants() {
    let cases: &[(&str, &str)] = &[
        ("x-api-key=TEXTVAR1", "TEXTVAR1"),
        ("api-key: TEXTVAR2", "TEXTVAR2"),
        ("api key=TEXTVAR3", "TEXTVAR3"),
        ("x_api_key=TEXTVAR4", "TEXTVAR4"),
        ("accessToken=TEXTVAR5", "TEXTVAR5"),
        ("executionToken=TEXTVAR6", "TEXTVAR6"),
        ("masterKey=TEXTVAR7", "TEXTVAR7"),
        ("privateKey=TEXTVAR8", "TEXTVAR8"),
        ("bearerToken=TEXTVAR9", "TEXTVAR9"),
        ("passphrase=TEXTVAR10", "TEXTVAR10"),
        ("\"accessToken\": \"TEXTVAR11\"", "TEXTVAR11"),
        ("X-API-KEY=TEXTVAR12", "TEXTVAR12"),
    ];
    for (case, sentinel) in cases {
        let scrubbed = scrub_sensitive_text(case);
        assert!(
            !scrubbed.contains(sentinel),
            "{sentinel} leaked: {case} -> {scrubbed}"
        );
        assert!(
            scrubbed.contains("[redacted]"),
            "expected redaction marker: {case} -> {scrubbed}"
        );
    }
}

#[test]
fn scrub_sensitive_text_masks_all_sentinel_shapes() {
    let cases = [
        "Bearer abc.def.ghi",
        "Authorization: Bearer abc",
        "api_key=xyz123 rest",
        "\"password\": \"hunter2\"",
        "_execution_token=tok123;",
        "execution_token: tok123",
        "secret=shh",
        "master_key=deadbeef",
        "postgres://user:SENTINELPW@host/db",
    ];
    for case in cases {
        let scrubbed = scrub_sensitive_text(case);
        for sentinel in [
            "abc.def",
            "abc",
            "xyz123",
            "hunter2",
            "tok123",
            "shh",
            "deadbeef",
            "SENTINELPW",
        ] {
            if case.contains(sentinel) {
                assert!(
                    !scrubbed.contains(sentinel),
                    "{sentinel} leaked: {case} -> {scrubbed}"
                );
            }
        }
        assert!(
            scrubbed.contains("[redacted]"),
            "expected redaction marker: {scrubbed}"
        );
    }
    // Ordinary text is untouched.
    assert_eq!(
        scrub_sensitive_text("created project 42"),
        "created project 42"
    );
}

#[test]
fn memory_metrics_accumulate_totals_failures_and_duration() {
    let metrics = MemoryMetrics::new();
    assert_eq!(
        metrics.snapshot(),
        RequestMetricsSnapshot {
            total: 0,
            failures: 0,
            sum_seconds: 0.0
        }
    );
    metrics.record_recall(Duration::from_millis(10), false);
    metrics.record_recall(Duration::from_millis(30), true);
    let snap = metrics.snapshot();
    assert_eq!(snap.total, 2);
    assert_eq!(snap.failures, 1);
    assert!((snap.sum_seconds - 0.040).abs() < 1e-9, "{snap:?}");
}
