//! Dry-run evaluation for improvement proposals (EXT-01).
//!
//! An evaluation runs the *base* agent configuration and the
//! *proposed* configuration over the same enabled [`EvalCase`]s under
//! identical conditions, using only stateless text generation
//! (`ModelGateway::generate_text`): no tools are invoked, so there
//! are no external messages, memory writes, filesystem/artifact
//! writes, MCP/plugin calls, shell executions, or permission grants.
//! Success criteria are checked honestly and locally against each
//! generated output; token/cost metrics the gateway does not report
//! are `null`, never invented.

use std::sync::Arc;
use std::time::Instant;

use ishtar_core::ports::{GenerateTextRequest, ModelGateway, ModelRef};
use ishtar_domain::agent::AgentConfig;
use ishtar_domain::improvement::{EvalCase, NewEvalCase, Proposal};
use serde_json::Value;
use uuid::Uuid;

use crate::improvement::{
    ImprovementServiceError, apply_proposal, contains_secret_marker, scrub_text, scrub_value,
    truncate_chars,
};

/// Maximum objective length for an eval case (mirrors the task bound).
pub const MAX_CASE_OBJECTIVE: usize = 8_000;
/// Maximum eval-case name length.
pub const MAX_CASE_NAME: usize = 120;
/// Per-run output retained in the report.
pub const MAX_EVAL_OUTPUT_CHARS: usize = 4_000;
/// Fixture text embedded in one eval prompt.
pub const MAX_EVAL_FIXTURE_CHARS: usize = 4_000;

/// Raw eval-case creation input (already transport-decoded).
#[derive(Clone, Debug, PartialEq)]
pub struct NewEvalCaseInput {
    pub name: String,
    pub agent_id: Option<Uuid>,
    pub objective: String,
    pub success_criteria: Value,
    pub fixture: Value,
    pub enabled: Option<bool>,
}

fn validation(field: &str, message: impl Into<String>) -> ImprovementServiceError {
    ImprovementServiceError::Validation {
        field: field.to_owned(),
        message: message.into(),
    }
}

/// Validate + normalise one eval-case creation request. The fixture
/// is scrubbed of execution tokens before storage; secret-like
/// name/objective text is rejected outright.
pub fn validate_new_eval_case(
    input: NewEvalCaseInput,
) -> Result<NewEvalCase, ImprovementServiceError> {
    let name = input.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > MAX_CASE_NAME {
        return Err(validation(
            "name",
            format!("name must be 1..{MAX_CASE_NAME} characters"),
        ));
    }
    let objective = input.objective.trim().to_owned();
    if objective.is_empty() || objective.chars().count() > MAX_CASE_OBJECTIVE {
        return Err(validation(
            "objective",
            format!("objective must be 1..{MAX_CASE_OBJECTIVE} characters"),
        ));
    }
    if contains_secret_marker(&name) {
        return Err(validation("name", "name contains a secret-like value"));
    }
    if contains_secret_marker(&objective) {
        return Err(validation(
            "objective",
            "objective contains a secret-like value",
        ));
    }
    if input.success_criteria.is_null() {
        return Err(validation(
            "success_criteria",
            "success_criteria is required",
        ));
    }
    let fixture = if input.fixture.is_null() {
        serde_json::json!({})
    } else if input.fixture.is_object() {
        scrub_value(input.fixture)
    } else {
        return Err(validation("fixture", "fixture must be a JSON object"));
    };
    Ok(NewEvalCase {
        name,
        agent_id: input.agent_id,
        objective,
        success_criteria: input.success_criteria,
        fixture,
        enabled: input.enabled.unwrap_or(true),
    })
}

/// Check one generated output against a case's `success_criteria`.
/// Returns `(passed, reason)`. Supported explicit checks:
/// `contains` / `must_include` / `required_substrings` (string or
/// string array), `not_contains`, `equals`, `exists` (bool),
/// `min_length` (integer chars), and `json_contains` (subset match
/// against a JSON-parsed output). A bare string criteria means
/// "contains"; a bare array means "contains every entry". Empty
/// criteria pass only on non-empty output with no error. Unsupported
/// keys/shapes fail honestly instead of silently passing.
pub fn check_success_criteria(criteria: &Value, output: &str, has_error: bool) -> (bool, String) {
    if has_error {
        return (false, "generation failed".to_owned());
    }
    let nonempty = !output.trim().is_empty();
    match criteria {
        Value::Null => empty_criteria_result(nonempty),
        Value::Bool(_) | Value::Number(_) => {
            (false, "unsupported success criteria shape".to_owned())
        }
        Value::String(expected) => {
            if expected.trim().is_empty() {
                empty_criteria_result(nonempty)
            } else if output.contains(expected.as_str()) {
                passed()
            } else {
                (false, format!("output does not contain {expected:?}"))
            }
        }
        Value::Array(items) => {
            if items.is_empty() {
                return empty_criteria_result(nonempty);
            }
            let mut failures = Vec::new();
            for item in items {
                match item.as_str() {
                    Some(expected) if output.contains(expected) => {}
                    Some(expected) => {
                        failures.push(format!("output does not contain {expected:?}"))
                    }
                    None => failures.push("unsupported success criteria entry".to_owned()),
                }
            }
            finish(failures)
        }
        Value::Object(map) => {
            if map.is_empty() {
                return empty_criteria_result(nonempty);
            }
            let mut failures = Vec::new();
            for (key, value) in map {
                match key.as_str() {
                    "contains" | "must_include" | "required_substrings" => {
                        match strings_of(value) {
                            Some(expected) => {
                                for needle in expected {
                                    if !output.contains(needle) {
                                        failures
                                            .push(format!("output does not contain {needle:?}"));
                                    }
                                }
                            }
                            None => failures.push(format!(
                                "criteria {key:?} must be a string or array of strings"
                            )),
                        }
                    }
                    "not_contains" => match strings_of(value) {
                        Some(forbidden) => {
                            for needle in forbidden {
                                if output.contains(needle) {
                                    failures
                                        .push(format!("output unexpectedly contains {needle:?}"));
                                }
                            }
                        }
                        None => failures.push(
                            "criteria \"not_contains\" must be a string or array of strings"
                                .to_owned(),
                        ),
                    },
                    "equals" => match value.as_str() {
                        Some(expected) => {
                            if output.trim() != expected.trim() {
                                failures
                                    .push("output does not equal the expected value".to_owned());
                            }
                        }
                        None => failures.push("criteria \"equals\" must be a string".to_owned()),
                    },
                    "exists" => match value.as_bool() {
                        Some(expected) => {
                            if nonempty != expected {
                                failures.push(format!(
                                    "output existence is {nonempty}, expected {expected}"
                                ));
                            }
                        }
                        None => failures.push("criteria \"exists\" must be a boolean".to_owned()),
                    },
                    "min_length" => match value.as_u64() {
                        Some(min) => {
                            if output.chars().count() < min as usize {
                                failures.push(format!("output is shorter than {min} characters"));
                            }
                        }
                        None => failures.push(
                            "criteria \"min_length\" must be a non-negative integer".to_owned(),
                        ),
                    },
                    "json_contains" => match serde_json::from_str::<Value>(output.trim()) {
                        Ok(actual) => {
                            if !json_subset(value, &actual) {
                                failures.push(
                                    "JSON output does not contain the expected value".to_owned(),
                                );
                            }
                        }
                        Err(_) => {
                            failures.push("output is not valid JSON for json_contains".to_owned())
                        }
                    },
                    other => failures.push(format!("unsupported success criteria key {other:?}")),
                }
            }
            finish(failures)
        }
    }
}

fn passed() -> (bool, String) {
    (true, "ok".to_owned())
}

fn finish(failures: Vec<String>) -> (bool, String) {
    if failures.is_empty() {
        passed()
    } else {
        (false, failures.join("; "))
    }
}

fn empty_criteria_result(nonempty: bool) -> (bool, String) {
    if nonempty {
        passed()
    } else {
        (false, "empty output with empty criteria".to_owned())
    }
}

fn strings_of(value: &Value) -> Option<Vec<&str>> {
    match value {
        Value::String(single) => Some(vec![single.as_str()]),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(item.as_str()?);
            }
            Some(out)
        }
        _ => None,
    }
}

/// Recursive subset match: objects match key-wise, arrays match when
/// every expected element subset-matches some actual element, scalars
/// must be equal.
fn json_subset(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(expected_map), Value::Object(actual_map)) => expected_map
            .iter()
            .all(|(key, value)| actual_map.get(key).is_some_and(|a| json_subset(value, a))),
        (Value::Array(expected), Value::Array(actual)) => expected
            .iter()
            .all(|needle| actual.iter().any(|hay| json_subset(needle, hay))),
        _ => expected == actual,
    }
}

/// The bounded, scrubbed prompt used for one dry-run generation. The
/// tool list is informational only: generation invokes no tools.
pub fn build_eval_prompt(instructions: &str, case: &EvalCase, tool_keys: &[String]) -> String {
    let fixture = truncate_chars(
        &serde_json::to_string(&scrub_value(case.fixture.clone()))
            .unwrap_or_else(|_| "{}".to_owned()),
        MAX_EVAL_FIXTURE_CHARS,
    );
    format!(
        "Instructions:\n{}\n\nObjective:\n{}\n\nFixture:\n{}\n\nAvailable tools (dry-run only; do not call any tool and do not claim any side effect): {}\n\nReply with the result only.",
        truncate_chars(instructions, 4_000),
        scrub_text(&case.objective, MAX_CASE_OBJECTIVE),
        fixture,
        tool_keys.join(", "),
    )
}

struct EvalRunOutcome {
    output: String,
    error: Option<String>,
    latency_ms: u64,
}

async fn run_one(
    gateway: &Arc<dyn ModelGateway>,
    instructions: &str,
    case: &EvalCase,
    tool_keys: &[String],
    model: Option<&ModelRef>,
) -> EvalRunOutcome {
    let prompt = build_eval_prompt(instructions, case, tool_keys);
    let started = Instant::now();
    let result = gateway
        .generate_text(GenerateTextRequest {
            prompt,
            model: model.cloned(),
        })
        .await;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match result {
        Ok(text) => EvalRunOutcome {
            output: truncate_chars(
                &scrub_text(&text, MAX_EVAL_OUTPUT_CHARS),
                MAX_EVAL_OUTPUT_CHARS,
            ),
            error: None,
            latency_ms,
        },
        Err(error) => EvalRunOutcome {
            output: String::new(),
            error: Some(scrub_text(&error.to_string(), 500)),
            latency_ms,
        },
    }
}

/// Run base + proposed configurations over the same enabled cases and
/// build the stored evaluation report (`Value`). Both variants use
/// identical prompts except instructions/tool list; neither invokes
/// tools, so `tool_calls` is an honest `0` and tokens/cost are `null`.
pub async fn run_evaluation(
    gateway: &Arc<dyn ModelGateway>,
    base: &AgentConfig,
    proposal: &Proposal,
    cases: &[EvalCase],
    current_tool_keys: &[String],
) -> Result<Value, ImprovementServiceError> {
    let proposed = apply_proposal(base, proposal);
    let proposed_tools = proposal
        .tools
        .clone()
        .unwrap_or_else(|| current_tool_keys.to_owned());
    let model = match (&base.model_provider, &base.model_id) {
        (Some(provider_id), Some(model_id)) => Some(ModelRef {
            provider_id: provider_id.clone(),
            model_id: model_id.clone(),
            variant: None,
        }),
        _ => None,
    };

    let mut per_case = Vec::with_capacity(cases.len());
    let mut proposed_passed = 0u64;
    let mut base_passed = 0u64;
    let mut proposed_latency_total = 0u64;

    for case in cases {
        let base_run = run_one(
            gateway,
            &base.instructions,
            case,
            current_tool_keys,
            model.as_ref(),
        )
        .await;
        let (base_ok, _base_reason) = check_success_criteria(
            &case.success_criteria,
            &base_run.output,
            base_run.error.is_some(),
        );
        let proposed_run = run_one(
            gateway,
            &proposed.instructions,
            case,
            &proposed_tools,
            model.as_ref(),
        )
        .await;
        let (proposed_ok, reason) = check_success_criteria(
            &case.success_criteria,
            &proposed_run.output,
            proposed_run.error.is_some(),
        );
        if base_ok {
            base_passed += 1;
        }
        if proposed_ok {
            proposed_passed += 1;
        }
        proposed_latency_total += proposed_run.latency_ms;
        per_case.push(serde_json::json!({
            "id": case.id,
            "name": case.name,
            "passed": proposed_ok,
            "base_passed": base_ok,
            "proposed_passed": proposed_ok,
            "output": proposed_run.output,
            "base_output": base_run.output,
            "proposed_output": proposed_run.output,
            "tool_calls": 0,
            "base_tool_calls": 0,
            "proposed_tool_calls": 0,
            "tokens": Value::Null,
            "base_tokens": Value::Null,
            "proposed_tokens": Value::Null,
            "latency": proposed_run.latency_ms,
            "latency_ms": proposed_run.latency_ms,
            "base_latency_ms": base_run.latency_ms,
            "cost": Value::Null,
            "base_cost": Value::Null,
            "proposed_cost": Value::Null,
            "error": proposed_run.error,
            "base_error": base_run.error,
            "proposed_error": proposed_run.error,
            "reason": reason,
        }));
    }

    let total = cases.len() as u64;
    let rate = |passed: u64| -> f64 {
        if total == 0 {
            0.0
        } else {
            passed as f64 / total as f64
        }
    };
    let average_latency = if total == 0 {
        Value::Null
    } else {
        serde_json::json!(proposed_latency_total as f64 / total as f64)
    };
    let summary = serde_json::json!({
        "cases": total,
        "total": total,
        "passed": proposed_passed,
        "base_passed": base_passed,
        "proposed_passed": proposed_passed,
        "pass_rate": rate(proposed_passed),
        "base_pass_rate": rate(base_passed),
        "proposed_pass_rate": rate(proposed_passed),
        "average_tool_calls": 0.0,
        "base_average_tool_calls": 0.0,
        "tokens": Value::Null,
        "cost": Value::Null,
        "latency": average_latency,
        "latency_ms": average_latency,
    });
    Ok(serde_json::json!({
        "per_case": per_case.clone(),
        "cases": per_case,
        "summary": summary,
        "dry_run": true,
        "side_effects": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ishtar_core::ports::{
        CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage,
        GatewayPrompt, GatewaySession, InstructionEntry, PromptReceipt, ProviderSummary,
    };
    use tokio::sync::broadcast;

    fn case(criteria: Value) -> EvalCase {
        EvalCase {
            id: Uuid::now_v7(),
            name: "case".to_owned(),
            agent_id: None,
            objective: "Say the thing".to_owned(),
            success_criteria: criteria,
            fixture: serde_json::json!({ "_execution_token": "tok", "keep": 1 }),
            enabled: true,
        }
    }

    #[test]
    fn checks_cover_every_supported_key_and_known_outcomes() {
        let out = "Hello brave world";
        for criteria in [
            serde_json::json!({"contains": "brave"}),
            serde_json::json!({"contains": ["Hello", "world"]}),
            serde_json::json!({"must_include": "Hello"}),
            serde_json::json!({"required_substrings": ["brave", "world"]}),
            serde_json::json!({"not_contains": "absent"}),
            serde_json::json!({"min_length": 5}),
            serde_json::json!({"exists": true}),
            serde_json::json!("brave"),
            serde_json::json!(["Hello"]),
            serde_json::json!({}),
        ] {
            let (passed, reason) = check_success_criteria(&criteria, out, false);
            assert!(passed, "{criteria} vs {out:?}: {reason}");
        }
        assert!(
            check_success_criteria(
                &serde_json::json!({"equals": "Hello brave world"}),
                out,
                false
            )
            .0
        );
        assert!(
            check_success_criteria(
                &serde_json::json!({"json_contains": {"a": 1}}),
                "{\"a\":1,\"b\":2}",
                false
            )
            .0
        );

        for (criteria, output) in [
            (serde_json::json!({"contains": "absent"}), out),
            (serde_json::json!({"not_contains": "brave"}), out),
            (serde_json::json!({"equals": "other"}), out),
            (serde_json::json!({"exists": true}), ""),
            (serde_json::json!({"exists": false}), out),
            (serde_json::json!({"min_length": 100}), out),
            (serde_json::json!({"bogus_key": 1}), out),
            (serde_json::json!({}), ""),
            (serde_json::json!({"json_contains": {"a": 9}}), "{\"a\":1}"),
            (serde_json::json!({"json_contains": {"a": 1}}), "not json"),
        ] {
            let (passed, reason) = check_success_criteria(&criteria, output, false);
            assert!(
                !passed,
                "{criteria} vs {output:?} must fail, got ok: {reason}"
            );
        }
        // Errors always fail, even with otherwise-matching output.
        assert!(!check_success_criteria(&serde_json::json!({}), out, true).0);
    }

    struct KeywordGateway {
        sender: broadcast::Sender<GatewayEvent>,
    }

    #[async_trait::async_trait]
    impl ModelGateway for KeywordGateway {
        async fn health(&self) -> Result<GatewayHealth, GatewayError> {
            Ok(GatewayHealth {
                version: "fake".into(),
                urls: vec![],
            })
        }
        async fn list_providers(&self) -> Result<Vec<ProviderSummary>, GatewayError> {
            Ok(vec![])
        }
        async fn list_models(&self) -> Result<Vec<ishtar_core::ports::ModelSummary>, GatewayError> {
            Ok(vec![])
        }
        async fn create_session(
            &self,
            _request: CreateGatewaySession,
        ) -> Result<GatewaySession, GatewayError> {
            Ok(GatewaySession {
                id: "ses_fake".into(),
                title: None,
                model_provider: None,
                model_id: None,
                raw: serde_json::json!({}),
            })
        }
        async fn archive_session(&self, _session_id: &str) -> Result<(), GatewayError> {
            Ok(())
        }
        async fn prompt(
            &self,
            session_id: &str,
            _request: GatewayPrompt,
        ) -> Result<PromptReceipt, GatewayError> {
            Ok(PromptReceipt {
                message_id: "msg_fake".into(),
                session_id: session_id.into(),
                raw: serde_json::json!({}),
            })
        }
        async fn interrupt(&self, _session_id: &str) -> Result<(), GatewayError> {
            Ok(())
        }
        async fn messages(&self, _session_id: &str) -> Result<Vec<GatewayMessage>, GatewayError> {
            Ok(vec![])
        }
        async fn set_instructions(
            &self,
            _session_id: &str,
            _entries: Vec<InstructionEntry>,
        ) -> Result<(), GatewayError> {
            Ok(())
        }
        async fn generate_text(
            &self,
            request: GenerateTextRequest,
        ) -> Result<String, GatewayError> {
            if request.prompt.contains("Improved instructions") {
                Ok("PROPOSED-OK done".to_owned())
            } else {
                Ok("plain base output".to_owned())
            }
        }
        fn subscribe(&self) -> broadcast::Receiver<GatewayEvent> {
            self.sender.subscribe()
        }
    }

    #[tokio::test]
    async fn runner_compares_base_and_proposed_on_same_cases() {
        let (sender, _) = broadcast::channel(4);
        let gateway: Arc<dyn ModelGateway> = Arc::new(KeywordGateway { sender });
        let base = AgentConfig {
            name: "A".to_owned(),
            instructions: "Base instructions.".to_owned(),
            ..AgentConfig::default()
        };
        let proposal = Proposal {
            instructions: Some("Improved instructions.".to_owned()),
            ..Proposal::default()
        };
        let cases = vec![
            case(serde_json::json!({"contains": "PROPOSED-OK"})),
            case(serde_json::json!({"contains": "NEVER-PRESENT"})),
        ];
        let report = run_evaluation(&gateway, &base, &proposal, &cases, &[])
            .await
            .unwrap();
        assert_eq!(report["dry_run"], true);
        assert_eq!(report["side_effects"], false);
        assert_eq!(report["summary"]["pass_rate"], 0.5);
        assert_eq!(report["summary"]["base_pass_rate"], 0.0);
        assert_eq!(report["summary"]["tokens"], Value::Null);
        assert_eq!(report["summary"]["cost"], Value::Null);
        let per_case = report["per_case"].as_array().unwrap();
        assert_eq!(per_case[0]["base_passed"], false);
        assert_eq!(per_case[0]["proposed_passed"], true);
        assert_eq!(per_case[0]["passed"], true);
        assert!(
            per_case[0]["proposed_output"]
                .as_str()
                .unwrap()
                .contains("PROPOSED-OK")
        );
        assert_eq!(per_case[0]["tool_calls"], 0);
        assert_eq!(per_case[1]["proposed_passed"], false);
        // Fixture token must never reach a prompt.
        let prompt = build_eval_prompt("x", &cases[0], &[]);
        assert!(!prompt.contains("tok"), "fixture token leaked: {prompt}");
        assert!(prompt.contains("\"keep\""));
    }

    #[test]
    fn new_case_validation_scrubs_fixture_and_rejects_secrets() {
        let case = validate_new_eval_case(NewEvalCaseInput {
            name: "Case one".to_owned(),
            agent_id: None,
            objective: "Do it".to_owned(),
            success_criteria: serde_json::json!({"contains": "ok"}),
            fixture: serde_json::json!({"_execution_token": "tok", "nested": {"execution_token": "y", "v": 2}}),
            enabled: None,
        })
        .unwrap();
        assert!(case.enabled);
        assert_eq!(case.fixture, serde_json::json!({"nested": {"v": 2}}));

        for bad in [
            NewEvalCaseInput {
                name: "  ".to_owned(),
                ..base_input()
            },
            NewEvalCaseInput {
                objective: "token=supersecretvalue".to_owned(),
                ..base_input()
            },
            NewEvalCaseInput {
                success_criteria: Value::Null,
                ..base_input()
            },
            NewEvalCaseInput {
                fixture: serde_json::json!([1, 2]),
                ..base_input()
            },
        ] {
            assert!(validate_new_eval_case(bad).is_err());
        }
    }

    fn base_input() -> NewEvalCaseInput {
        NewEvalCaseInput {
            name: "Case".to_owned(),
            agent_id: None,
            objective: "Do it".to_owned(),
            success_criteria: serde_json::json!({"contains": "ok"}),
            fixture: serde_json::json!({}),
            enabled: Some(true),
        }
    }
}
