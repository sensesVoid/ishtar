//! Post-execution validation (AGT-03 plan step 9).
//!
//! Checks, in order:
//!
//! 1. the OpenCode execution succeeded;
//! 2. the final summary (accumulated assistant text) is non-empty;
//! 3. a required artifact kind is present when `success_criteria`
//!    specifies one;
//! 4. the restricted optional checks present in `success_criteria`.
//!
//! Only a closed set of criteria keys is understood —
//! `required_artifact_kind`, `artifact_kind`, `min_artifacts`,
//! `final_summary_non_empty` (and `final_summary` as its alias), and
//! `checks` (an array of objects carrying those same keys). Unknown
//! keys are **not** silently ignored: they fail validation with a
//! `unknown_success_criterion` detail, because pretending an unchecked
//! criterion passed would corrupt the completion record. Criteria are
//! never executed as code.

use serde_json::Value;
use uuid::Uuid;

/// One artifact captured from a tool result during the execution.
#[derive(Clone, Debug, PartialEq)]
pub struct CapturedArtifact {
    pub artifact_id: Uuid,
    pub version: Option<i64>,
    pub kind: Option<String>,
    pub name: Option<String>,
}

/// Inputs to [`validate_execution`].
pub struct ValidationInput<'a> {
    pub execution_succeeded: bool,
    pub final_summary: &'a str,
    pub artifacts: &'a [CapturedArtifact],
    pub success_criteria: &'a Value,
}

/// Outcome of validation: `ok` with no failures, or the list of stable
/// failure codes (each also described in `details`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ValidationOutcome {
    pub ok: bool,
    /// Stable failure codes, e.g. `validation_failed`.
    pub failures: Vec<String>,
    /// Human-readable, bounded details keyed by failure code area.
    pub details: Vec<String>,
}

impl ValidationOutcome {
    /// Persisted error object for a failed validation.
    pub fn error_value(&self) -> Value {
        serde_json::json!({
            "code": "validation_failed",
            "failures": self.failures,
            "details": self.details,
        })
    }
}

const KNOWN_KEYS: &[&str] = &[
    "required_artifact_kind",
    "artifact_kind",
    "min_artifacts",
    "final_summary_non_empty",
    "final_summary",
    "checks",
];

/// Validate one finished execution against its success criteria.
pub fn validate_execution(input: &ValidationInput<'_>) -> ValidationOutcome {
    let mut failures: Vec<String> = Vec::new();
    let mut details: Vec<String> = Vec::new();
    let fail =
        |failures: &mut Vec<String>, details: &mut Vec<String>, code: &str, detail: String| {
            if !failures.iter().any(|existing| existing == code) {
                failures.push(code.to_owned());
            }
            details.push(detail);
        };

    if !input.execution_succeeded {
        fail(
            &mut failures,
            &mut details,
            "execution_failed",
            "the gateway execution did not succeed".to_owned(),
        );
    }
    if input.final_summary.trim().is_empty() {
        fail(
            &mut failures,
            &mut details,
            "missing_final_summary",
            "final summary is empty".to_owned(),
        );
    }

    let criteria = input.success_criteria;
    let object = match criteria.as_object() {
        Some(object) => object,
        None if criteria.is_null()
            || criteria.as_object().is_none() && criteria == &Value::Object(Default::default()) =>
        {
            return ValidationOutcome {
                ok: failures.is_empty(),
                failures,
                details,
            };
        }
        _ => {
            fail(
                &mut failures,
                &mut details,
                "invalid_success_criteria",
                "success_criteria must be a JSON object".to_owned(),
            );
            return ValidationOutcome {
                ok: false,
                failures,
                details,
            };
        }
    };

    for key in object.keys() {
        if !KNOWN_KEYS.contains(&key.as_str()) {
            fail(
                &mut failures,
                &mut details,
                "unknown_success_criterion",
                format!("unvalidated success criterion: {key}"),
            );
        }
    }

    // Collect checks from the top level and the nested `checks` array.
    let mut checks: Vec<&serde_json::Map<String, Value>> = vec![object];
    if let Some(nested) = object.get("checks") {
        match nested.as_array() {
            Some(items) => {
                for item in items {
                    match item.as_object() {
                        Some(check) => {
                            for key in check.keys() {
                                if key == "checks" || !KNOWN_KEYS.contains(&key.as_str()) {
                                    fail(
                                        &mut failures,
                                        &mut details,
                                        "unknown_success_criterion",
                                        format!("unvalidated success criterion: checks.{key}"),
                                    );
                                }
                            }
                            checks.push(check);
                        }
                        None => fail(
                            &mut failures,
                            &mut details,
                            "invalid_success_criteria",
                            "success_criteria.checks entries must be objects".to_owned(),
                        ),
                    }
                }
            }
            None => fail(
                &mut failures,
                &mut details,
                "invalid_success_criteria",
                "success_criteria.checks must be an array".to_owned(),
            ),
        }
    }

    for check in checks {
        if let Some(kind) = required_kind(check)
            && !input
                .artifacts
                .iter()
                .any(|artifact| artifact.kind.as_deref() == Some(kind.as_str()))
        {
            fail(
                &mut failures,
                &mut details,
                "missing_required_artifact",
                format!("no artifact of kind {kind:?} was created"),
            );
        }
        if let Some(minimum) = check.get("min_artifacts").and_then(Value::as_u64) {
            let count = u64::try_from(input.artifacts.len()).unwrap_or(u64::MAX);
            if count < minimum {
                fail(
                    &mut failures,
                    &mut details,
                    "too_few_artifacts",
                    format!("expected at least {minimum} artifacts, got {count}"),
                );
            }
        } else if check.get("min_artifacts").is_some() {
            fail(
                &mut failures,
                &mut details,
                "invalid_success_criteria",
                "min_artifacts must be a non-negative integer".to_owned(),
            );
        }
    }

    ValidationOutcome {
        ok: failures.is_empty(),
        failures,
        details,
    }
}

fn required_kind(check: &serde_json::Map<String, Value>) -> Option<String> {
    check
        .get("required_artifact_kind")
        .or_else(|| check.get("artifact_kind"))
        .and_then(Value::as_str)
        .filter(|kind| !kind.trim().is_empty())
        .map(str::to_owned)
}

/// Extract artifacts created by one tool call result. Recognises the
/// `artifact.create` output shape (`artifact_id`, `version`, `kind`,
/// `name`) anywhere in the result tree (MCP results may nest it under
/// content text), so OpenCode tool events and direct tool outputs both
/// feed artifact capture. Non-artifact results yield nothing.
pub fn extract_artifacts(result: &Value) -> Vec<CapturedArtifact> {
    let mut found = Vec::new();
    collect_artifacts(result, &mut found);
    found
}

fn collect_artifacts(value: &Value, found: &mut Vec<CapturedArtifact>) {
    match value {
        Value::Object(object) => {
            if let Some(id) = object
                .get("artifact_id")
                .and_then(Value::as_str)
                .and_then(|raw| Uuid::parse_str(raw).ok())
                && !found.iter().any(|existing| existing.artifact_id == id)
            {
                found.push(CapturedArtifact {
                    artifact_id: id,
                    version: object.get("version").and_then(Value::as_i64),
                    kind: object
                        .get("kind")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    name: object
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                });
            }
            for child in object.values() {
                collect_artifacts(child, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_artifacts(item, found);
            }
        }
        Value::String(text) => {
            // MCP tool results often carry the JSON payload as text.
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                collect_artifacts(&parsed, found);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn artifact(kind: &str) -> CapturedArtifact {
        CapturedArtifact {
            artifact_id: Uuid::now_v7(),
            version: Some(1),
            kind: Some(kind.to_owned()),
            name: Some("report".to_owned()),
        }
    }

    fn validate(
        criteria: Value,
        artifacts: Vec<CapturedArtifact>,
        summary: &str,
    ) -> ValidationOutcome {
        validate_execution(&ValidationInput {
            execution_succeeded: true,
            final_summary: summary,
            artifacts: &artifacts,
            success_criteria: &criteria,
        })
    }

    #[test]
    fn empty_criteria_pass_with_summary() {
        assert!(validate(json!({}), vec![], "done").ok);
        assert!(validate(Value::Null, vec![], "done").ok);
    }

    #[test]
    fn required_artifact_kind_must_be_present() {
        let criteria = json!({ "required_artifact_kind": "report" });
        assert!(validate(criteria.clone(), vec![artifact("report")], "done").ok);
        let outcome = validate(criteria, vec![artifact("note")], "done");
        assert!(!outcome.ok);
        assert!(
            outcome
                .failures
                .contains(&"missing_required_artifact".to_owned())
        );
    }

    #[test]
    fn empty_summary_and_failed_execution_fail() {
        let outcome = validate(json!({}), vec![], "  ");
        assert!(
            outcome
                .failures
                .contains(&"missing_final_summary".to_owned())
        );
        let outcome = validate_execution(&ValidationInput {
            execution_succeeded: false,
            final_summary: "x",
            artifacts: &[],
            success_criteria: &json!({}),
        });
        assert!(!outcome.ok);
        assert!(outcome.failures.contains(&"execution_failed".to_owned()));
    }

    #[test]
    fn unknown_criteria_fail_closed_instead_of_passing_silently() {
        let outcome = validate(json!({ "shell_must_be_used": true }), vec![], "done");
        assert!(!outcome.ok);
        assert!(
            outcome
                .failures
                .contains(&"unknown_success_criterion".to_owned())
        );
        let nested = validate(json!({ "checks": [{ "bogus": 1 }] }), vec![], "done");
        assert!(!nested.ok);
    }

    #[test]
    fn nested_checks_and_min_artifacts_are_enforced() {
        let criteria = json!({ "checks": [{ "min_artifacts": 2 }, { "artifact_kind": "report" }] });
        assert!(
            validate(
                criteria.clone(),
                vec![artifact("report"), artifact("data")],
                "done"
            )
            .ok
        );
        assert!(!validate(criteria, vec![artifact("report")], "done").ok);
    }

    #[test]
    fn extracts_artifacts_from_nested_and_text_results() {
        let direct = extract_artifacts(
            &json!({ "artifact_id": Uuid::now_v7(), "kind": "report", "version": 3 }),
        );
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].kind.as_deref(), Some("report"));
        let id = Uuid::now_v7();
        let inner = json!({ "artifact_id": id, "kind": "note" }).to_string();
        let parsed = json!({ "content": [{ "text": inner }] });
        let nested = extract_artifacts(&parsed);
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].artifact_id, id);
    }
}
