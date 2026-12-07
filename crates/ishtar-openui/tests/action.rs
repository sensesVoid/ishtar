//! GUI-02 action validation tests (plan "Action validation" and "Tests"):
//! valid actions return canonical args; unknown, malformed, oversize and
//! stale-registry calls are rejected with typed errors.

use ishtar_core::{ActionError, GenerativeUi};
use ishtar_openui::{MAX_ACTION_ARGS_BYTES, OpenUiContract};
use serde_json::json;

#[test]
fn valid_action_returns_canonical_args_and_schema_hash() {
    let contract = OpenUiContract::embedded();
    // Args supplied out of key order on purpose: serde_json's default Map is
    // sorted, and the returned canonical args must serialize sorted.
    let args = json!({"value": "EMEA", "tableId": "t1", "column": "region"});
    let validated = contract
        .validate_action("FilterTable", &args)
        .expect("valid FilterTable passes");
    assert_eq!(validated.name, "FilterTable");
    assert_eq!(
        validated.args.to_string(),
        r#"{"column":"region","tableId":"t1","value":"EMEA"}"#
    );
    assert!(validated.schema_hash.starts_with("sha256:"));
    assert_eq!(validated.schema_hash.len(), "sha256:".len() + 64);
    // Stable across calls and distinct per action schema.
    let again = contract
        .validate_action("FilterTable", &args)
        .expect("valid again");
    assert_eq!(again.schema_hash, validated.schema_hash);
    let other = contract
        .validate_action("RefreshData", &json!({"queryId": "projects.summary"}))
        .expect("valid RefreshData passes");
    assert_ne!(other.schema_hash, validated.schema_hash);
}

#[test]
fn every_registered_action_accepts_its_documented_args() {
    let contract = OpenUiContract::embedded();
    for (name, args) in [
        (
            "FilterTable",
            json!({"tableId": "t1", "column": "region", "value": ""}),
        ),
        ("RefreshData", json!({"queryId": "projects.summary"})),
        (
            "ExportTable",
            json!({"tableId": "t1", "filename": "out.csv"}),
        ),
        (
            "SubmitForm",
            json!({"formId": "f1", "values": {"title": "Plan", "count": 2, "ok": true, "nested": {"a": [1, null]}}}),
        ),
    ] {
        let validated = contract
            .validate_action(name, &args)
            .unwrap_or_else(|e| panic!("{name} should validate: {e}"));
        assert_eq!(validated.name, name);
    }
}

#[test]
fn unknown_action_is_rejected() {
    let contract = OpenUiContract::embedded();
    let err = contract
        .validate_action("DeleteEverything", &json!({}))
        .expect_err("unknown action must be rejected");
    assert_eq!(
        err,
        ActionError::Unknown {
            name: "DeleteEverything".to_owned()
        }
    );
    assert_eq!(err.code(), "unknown_action");
}

#[test]
fn missing_extra_and_mistyped_args_are_rejected_with_paths() {
    let contract = OpenUiContract::embedded();

    let missing = contract
        .validate_action("FilterTable", &json!({"tableId": "t1", "column": "region"}))
        .expect_err("missing value must be rejected");
    match &missing {
        ActionError::Invalid { path, .. } => {
            assert!(path.contains("value"), "path should name the field: {path}")
        }
        other => panic!("expected Invalid, got {other:?}"),
    }

    let extra = contract
        .validate_action(
            "RefreshData",
            &json!({"queryId": "projects.summary", "admin": true}),
        )
        .expect_err("extra arg must be rejected");
    match &extra {
        ActionError::Invalid { path, message } => {
            assert!(path.contains("admin"), "path should name the field: {path}");
            assert!(message.contains("admin"), "message should name the field");
        }
        other => panic!("expected Invalid, got {other:?}"),
    }

    let mistyped = contract
        .validate_action(
            "FilterTable",
            &json!({"tableId": 42, "column": "region", "value": "EMEA"}),
        )
        .expect_err("numeric tableId must be rejected");
    match &mistyped {
        ActionError::Invalid { path, .. } => assert_eq!(path, "$.tableId"),
        other => panic!("expected Invalid, got {other:?}"),
    }

    let empty_id = contract
        .validate_action(
            "FilterTable",
            &json!({"tableId": "", "column": "region", "value": "EMEA"}),
        )
        .expect_err("empty tableId violates minLength");
    assert!(matches!(empty_id, ActionError::Invalid { .. }));

    let not_object = contract
        .validate_action("RefreshData", &json!("projects.summary"))
        .expect_err("non-object args must be rejected");
    assert!(matches!(not_object, ActionError::Invalid { .. }));
}

#[test]
fn oversize_args_are_rejected_before_schema_validation() {
    let contract = OpenUiContract::embedded();
    // SubmitForm.values is an open record in the registry; the GUI-02 size
    // cap is what bounds it.
    let big = "x".repeat(MAX_ACTION_ARGS_BYTES);
    let err = contract
        .validate_action(
            "SubmitForm",
            &json!({"formId": "f1", "values": {"blob": big}}),
        )
        .expect_err("oversize args must be rejected");
    match err {
        ActionError::TooLarge {
            limit_bytes,
            actual_bytes,
        } => {
            assert_eq!(limit_bytes, MAX_ACTION_ARGS_BYTES);
            assert!(actual_bytes > limit_bytes);
        }
        other => panic!("expected TooLarge, got {other:?}"),
    }
    assert_eq!(MAX_ACTION_ARGS_BYTES, 64 * 1024);
}

#[test]
fn stale_registry_version_is_rejected() {
    let contract = OpenUiContract::embedded();
    let args = json!({"queryId": "projects.summary"});
    let err = contract
        .validate_action_request("sha256:stale", "RefreshData", &args)
        .expect_err("stale registry hash must be rejected");
    assert_eq!(
        err,
        ActionError::VersionMismatch {
            expected: contract.registry_hash().to_owned(),
            actual: "sha256:stale".to_owned()
        }
    );
    assert_eq!(err.code(), "registry_version_mismatch");

    // The current hash passes, through both the inherent method and the port.
    let ok = contract
        .validate_action_request(contract.registry_hash(), "RefreshData", &args)
        .expect("current registry hash passes");
    assert_eq!(ok.name, "RefreshData");
    let service: &dyn GenerativeUi = contract;
    assert_eq!(
        service
            .validate_action_request(contract.registry_hash(), "RefreshData", &args)
            .expect("port validates"),
        ok
    );
}
