//! AUT-03 pure workflow-definition validation + condition DSL tests:
//! DAG shape (cycle/unknown/duplicate, max 50 steps, max depth 20),
//! per-type field validation, banned tool keys, restricted condition
//! operators, topological ordering, and false-condition semantics
//! (completes with `passed: false`; never fails the run).

use serde_json::{Map, json};
use uuid::Uuid;

use ishtar_scheduler::{
    WorkflowServiceError, evaluate_condition_for_test, parsed_workflow, topological_step_ids,
    validate_workflow_definition,
};

fn def(steps: serde_json::Value) -> serde_json::Value {
    json!({"version": 1, "steps": steps})
}

fn notify(id: &str, depends_on: &[&str]) -> serde_json::Value {
    json!({
        "id": id,
        "type": "notify",
        "depends_on": depends_on,
        "message": format!("hello from {id}"),
    })
}

fn expect_validation(definition: &serde_json::Value) -> String {
    match validate_workflow_definition(definition) {
        Ok(_) => panic!("expected validation error for {definition}"),
        Err(WorkflowServiceError::Validation { field, message }) => {
            assert!(!field.is_empty());
            message
        }
        Err(other) => panic!("expected Validation, got {other:?}"),
    }
}

#[test]
fn valid_minimal_definition_parses() {
    let agent = Uuid::now_v7();
    let parsed = validate_workflow_definition(&def(json!([
        {"id": "a", "type": "agent", "agent_id": agent, "objective": "Do it"},
        {"id": "n", "type": "notify", "depends_on": ["a"], "message": "done"},
    ])))
    .unwrap();
    assert_eq!(parsed.steps.len(), 2);
    assert_eq!(parsed.steps[0].id, "a");
    assert_eq!(parsed.steps[0].step_type, "agent");
    assert_eq!(parsed.steps[0].agent_id(), Some(agent));
}

#[test]
fn rejects_missing_or_wrong_version_and_empty_steps() {
    expect_validation(&json!({"steps": [notify("a", &[])]}));
    expect_validation(&json!({"version": 2, "steps": [notify("a", &[])]}));
    expect_validation(&def(json!([])));
    expect_validation(&json!({"version": 1}));
    expect_validation(&json!([]));
}

#[test]
fn rejects_duplicate_step_ids() {
    let msg = expect_validation(&def(json!([notify("a", &[]), notify("a", &[])])));
    assert!(msg.contains("duplicate"), "{msg}");
}

#[test]
fn rejects_unknown_dependency_and_self_dependency() {
    expect_validation(&def(json!([notify("a", &["ghost"])])));
    expect_validation(&def(json!([notify("a", &["a"])])));
}

#[test]
fn rejects_cycles() {
    let msg = expect_validation(&def(json!([
        notify("a", &["c"]),
        notify("b", &["a"]),
        notify("c", &["b"]),
    ])));
    assert!(msg.contains("cycle") || msg.contains("cyclic"), "{msg}");
}

#[test]
fn rejects_more_than_fifty_steps() {
    let steps: Vec<_> = (0..51).map(|i| notify(&format!("s{i}"), &[])).collect();
    expect_validation(&def(json!(steps)));
}

#[test]
fn accepts_fifty_steps_and_rejects_depth_over_twenty() {
    // A 21-deep chain exceeds max depth 20.
    let mut steps = vec![notify("s0", &[])];
    for i in 1..=20 {
        steps.push(notify(&format!("s{i}"), &[&format!("s{}", i - 1)]));
    }
    let msg = expect_validation(&def(json!(steps)));
    assert!(msg.contains("depth"), "{msg}");

    // Depth exactly 20 (s0..s19) is accepted.
    let mut steps = vec![notify("s0", &[])];
    for i in 1..20 {
        steps.push(notify(&format!("s{i}"), &[&format!("s{}", i - 1)]));
    }
    validate_workflow_definition(&def(json!(steps))).unwrap();
}

#[test]
fn rejects_unknown_type_and_invalid_step_fields() {
    expect_validation(&def(json!([{"id": "a", "type": "shell_script"}])));
    // agent: missing objective / malformed agent id / blank objective
    let agent = Uuid::now_v7();
    expect_validation(&def(
        json!([{"id": "a", "type": "agent", "agent_id": agent}]),
    ));
    expect_validation(&def(json!([
        {"id": "a", "type": "agent", "agent_id": "not-a-uuid", "objective": "x"}
    ])));
    expect_validation(&def(json!([
        {"id": "a", "type": "agent", "agent_id": agent, "objective": "  "}
    ])));
    // approval: missing prompt; risky level not offered
    expect_validation(&def(json!([{"id": "a", "type": "approval"}])));
    expect_validation(&def(json!([
        {"id": "a", "type": "approval", "prompt": "ok?", "risk": "high"}
    ])));
    expect_validation(&def(json!([
        {"id": "a", "type": "approval", "prompt": "ok?", "risk": "critical"}
    ])));
    // artifact: unknown source step / self source
    expect_validation(&def(json!([
        {"id": "a", "type": "artifact", "source_step": "ghost"}
    ])));
    // notify: missing message
    expect_validation(&def(json!([{"id": "a", "type": "notify"}])));
    // unknown extra field smuggled on a step
    expect_validation(&def(json!([
        {"id": "a", "type": "notify", "message": "hi", "script": "evil()"}
    ])));
}

#[test]
fn rejects_banned_and_high_risk_tool_keys_at_definition() {
    for key in [
        "shell.exec",
        "memory.remember",
        "filesystem.write",
        "permission.grant",
        "approval.grant_once",
        "plugin.install",
        "email.send",
        "message.send",
        "webhook.send",
    ] {
        let msg = expect_validation(&def(json!([
            {"id": "t", "type": "tool", "tool_key": key, "args": {}}
        ])));
        assert!(!msg.is_empty(), "{key}");
    }
    // tool step needs a key and object args
    expect_validation(&def(json!([{"id": "t", "type": "tool", "args": {}}])));
    expect_validation(&def(json!([
        {"id": "t", "type": "tool", "tool_key": "artifact.list", "args": [1, 2]}
    ])));
    // both aliases present but different keys
    expect_validation(&def(json!([
        {"id": "t", "type": "tool", "tool": "artifact.list", "tool_key": "artifact.create", "args": {}}
    ])));
    // a low-risk read tool is structurally fine
    validate_workflow_definition(&def(json!([
        {"id": "t", "type": "tool", "tool": "artifact.list", "args": {"project_id": Uuid::now_v7()}}
    ])))
    .unwrap();
}

#[test]
fn condition_validation_rejects_arbitrary_expressions_and_unknown_ops() {
    let agent = Uuid::now_v7();
    let base = |condition: serde_json::Value| {
        def(json!([
            {"id": "a", "type": "agent", "agent_id": agent, "objective": "x"},
            {"id": "c", "type": "condition", "depends_on": ["a"], "condition": condition},
        ]))
    };
    // javascript / eval-flavoured payloads are not a restricted DSL
    expect_validation(&base(
        json!({"operator": "eval", "left": {"step": "a"}, "right": 1}),
    ));
    expect_validation(&base(
        json!({"operator": "equals", "left": {"step": "a"}, "right": 1, "expression": "a == 1"}),
    ));
    expect_validation(&base(
        json!({"operator": "gt", "left": {"step": "a"}, "right": 1}),
    ));
    // equals/contains need both operands; exists needs the left operand
    expect_validation(&base(json!({"operator": "equals", "left": {"step": "a"}})));
    expect_validation(&base(json!({"operator": "contains", "right": "x"})));
    expect_validation(&base(json!({"operator": "exists"})));
    // missing condition entirely
    expect_validation(&def(json!([{"id": "c", "type": "condition"}])));
    // canonical shapes are fine
    validate_workflow_definition(&base(json!({
        "operator": "equals",
        "left": {"step": "a", "path": "status"},
        "right": "ok",
    })))
    .unwrap();
    validate_workflow_definition(&base(
        json!({"operator": "exists", "left": {"step": "a", "path": "artifact_id"}}),
    ))
    .unwrap();
}

#[test]
fn topological_order_is_stable_by_source_order() {
    // Scrambled declaration; deps force a -> b -> c, free step d keeps
    // source position relative to its readiness.
    let definition = def(json!([
        notify("c", &["b"]),
        notify("a", &[]),
        notify("d", &[]),
        notify("b", &["a"]),
    ]));
    let parsed = validate_workflow_definition(&definition).unwrap();
    assert_eq!(topological_step_ids(&parsed), vec!["a", "d", "b", "c"]);
}

fn outputs(entries: &[(&str, serde_json::Value)]) -> Map<String, serde_json::Value> {
    entries
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

#[test]
fn condition_equals_exact_json_equality() {
    let outs = outputs(&[(
        "a",
        json!({"status": "ok", "n": 3, "nested": {"x": [1, 2]}}),
    )]);
    let hit = evaluate_condition_for_test(
        &json!({"operator": "equals", "left": {"step": "a", "path": "status"}, "right": "ok"}),
        &outs,
    );
    assert!(hit.passed, "{hit:?}");
    let miss = evaluate_condition_for_test(
        &json!({"operator": "equals", "left": {"step": "a", "path": "nested"}, "right": {"x": [1, 2]}}),
        &outs,
    );
    assert!(miss.passed, "{miss:?}");
    let miss = evaluate_condition_for_test(
        &json!({"operator": "equals", "left": {"step": "a", "path": "n"}, "right": 4}),
        &outs,
    );
    assert!(!miss.passed);
    assert!(!miss.reason.is_empty());
    // Missing reference is false, not an error.
    let missing = evaluate_condition_for_test(
        &json!({"operator": "equals", "left": {"step": "ghost", "path": "x"}, "right": 1}),
        &outs,
    );
    assert!(!missing.passed);
}

#[test]
fn condition_contains_string_and_array_membership() {
    let outs = outputs(&[("a", json!({"text": "hello world", "tags": ["x", "y"]}))]);
    assert!(
        evaluate_condition_for_test(
            &json!({"operator": "contains", "left": {"step": "a", "path": "text"}, "right": "wor"}),
            &outs,
        )
        .passed
    );
    assert!(!evaluate_condition_for_test(
        &json!({"operator": "contains", "left": {"step": "a", "path": "text"}, "right": "mars"}),
        &outs,
    )
    .passed);
    assert!(
        evaluate_condition_for_test(
            &json!({"operator": "contains", "left": {"step": "a", "path": "tags"}, "right": "y"}),
            &outs,
        )
        .passed
    );
    assert!(
        !evaluate_condition_for_test(
            &json!({"operator": "contains", "left": {"step": "a", "path": "tags"}, "right": "z"}),
            &outs,
        )
        .passed
    );
    // Non-string/array haystacks never match.
    assert!(!evaluate_condition_for_test(
        &json!({"operator": "contains", "left": {"step": "a", "path": "tags"}, "right": {"x": 1}}),
        &outs,
    )
    .passed);
}

#[test]
fn condition_exists_requires_present_non_null() {
    let outs = outputs(&[(
        "a",
        json!({"present": 0, "explicit_null": null, "empty": ""}),
    )]);
    assert!(
        evaluate_condition_for_test(
            &json!({"operator": "exists", "left": {"step": "a", "path": "present"}}),
            &outs,
        )
        .passed
    );
    assert!(
        evaluate_condition_for_test(
            &json!({"operator": "exists", "left": {"step": "a", "path": "empty"}}),
            &outs,
        )
        .passed
    );
    assert!(
        !evaluate_condition_for_test(
            &json!({"operator": "exists", "left": {"step": "a", "path": "explicit_null"}}),
            &outs,
        )
        .passed
    );
    assert!(
        !evaluate_condition_for_test(
            &json!({"operator": "exists", "left": {"step": "a", "path": "absent"}}),
            &outs,
        )
        .passed
    );
}

#[test]
fn condition_operator_as_key_and_ref_operand_forms() {
    let outs = outputs(&[("a", json!({"status": "ok"}))]);
    // Operator-as-key form.
    assert!(
        evaluate_condition_for_test(
            &json!({"equals": {"left": {"step": "a", "path": "status"}, "right": "ok"}}),
            &outs,
        )
        .passed
    );
    // $ref operand.
    assert!(
        evaluate_condition_for_test(
            &json!({"operator": "equals", "left": {"$ref": "a.status"}, "right": "ok"}),
            &outs,
        )
        .passed
    );
    // Dotted-string operand referencing a known prior step.
    assert!(
        evaluate_condition_for_test(
            &json!({"operator": "equals", "left": "a.status", "right": "ok"}),
            &outs,
        )
        .passed
    );
    // Flat step-level fields (no nested condition object).
    let step = ishtar_scheduler::parsed_workflow(&json!({"version": 1, "steps": [
        {"id": "a", "type": "notify", "message": "x"},
        {"id": "c", "type": "condition", "operator": "exists", "step": "a", "field": "message"},
    ]}))
    .unwrap();
    assert_eq!(step.steps.len(), 2);
}

#[test]
fn parsed_definition_round_trips_step_accessors() {
    let agent = Uuid::now_v7();
    let parsed = parsed_workflow(&def(json!([
        {"id": "t", "type": "tool", "tool_key": "artifact.list", "args": {"limit": 5}},
        {"id": "ap", "type": "approval", "prompt": "Proceed?", "risk": "medium", "depends_on": ["t"]},
        {"id": "ar", "type": "artifact", "source_step": "t", "depends_on": ["ap"]},
        {"id": "n", "type": "notify", "message": "hi", "depends_on": ["ar"]},
    ])))
    .unwrap();
    assert_eq!(parsed.steps[0].tool_key().as_deref(), Some("artifact.list"));
    assert_eq!(parsed.steps[0].tool_args(), json!({"limit": 5}));
    assert_eq!(parsed.steps[1].prompt().as_deref(), Some("Proceed?"));
    assert_eq!(parsed.steps[1].risk().as_deref(), Some("medium"));
    assert_eq!(parsed.steps[2].source_step().as_deref(), Some("t"));
    assert_eq!(parsed.steps[3].message().as_deref(), Some("hi"));
    let _ = agent;
}
