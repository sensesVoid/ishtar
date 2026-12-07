//! GUI-02 server-side validation of complete OpenUI Lang responses
//! (task scope: "validate OpenUI Lang responses against library.json
//! before persistence"). Valid generated interfaces pass; unknown
//! components/actions, bad props, oversize input, and malformed output
//! are rejected with typed errors — never a panic.

use ishtar_core::{GenerativeUi, ResponseValidationError};
use ishtar_openui::{MAX_RESPONSE_BYTES, OpenUiContract};

const DASHBOARD: &str = r#"root = Stack([title, metrics, table], "md")
title = Text("Project overview", "h1", "default")
metrics = Grid([m1, m2], 2, "md")
m1 = Metric("Projects", "3", "+1", "up")
m2 = Metric("Artifacts", "12")
table = DataTable("artifacts", [{key: "name", label: "Name"}, {key: "size", label: "Size", format: "number"}], [{name: "plan.md", size: 120}, {name: "notes.md", size: 40}])
"#;

const FORM_EXAMPLE: &str = r#"root = Stack([note, form], "md")
note = Callout("info", "Review", "Confirm the details below.")
form = Form("project-form", [{name: "title", label: "Title", kind: "text", required: true}])
"#;

fn contract() -> &'static OpenUiContract {
    OpenUiContract::embedded()
}

#[test]
fn valid_dashboard_and_form_examples_pass() {
    for source in [DASHBOARD, FORM_EXAMPLE] {
        let validated = contract()
            .validate_response(source)
            .expect("registry example must validate");
        assert_eq!(validated.source, source);
        assert_eq!(validated.registry_hash, contract().registry_hash());
    }
}

#[test]
fn valid_inline_and_action_bearing_interfaces_pass() {
    let inline = r#"root = Stack([card], "md")
card = Card([Text("hi", "p"), Badge("new", "secondary")], "Title")
"#;
    let with_actions = r#"root = Stack([b1, b2, table], "md")
b1 = Button("Refresh", @RefreshData("projects.summary"))
b2 = Button("Filter", @FilterTable("t1", "region", "EMEA"), "secondary")
a1 = @ExportTable("t1", "out.csv")
b3 = Button("Export", a1)
table = DataTable("t1", [{key: "name", label: "Name"}], [{name: "x"}], ["FilterTable", "ExportTable"])
"#;
    // b3 is unreachable in the source above unless referenced; fix by using it.
    let with_actions = with_actions.replace(
        "root = Stack([b1, b2, table], \"md\")",
        "root = Stack([b1, b2, b3, table], \"md\")",
    );
    for source in [inline, &with_actions] {
        contract()
            .validate_response(source)
            .unwrap_or_else(|e| panic!("valid source rejected: {e}"));
    }
    // The port entry point agrees.
    let service: &dyn GenerativeUi = contract();
    assert!(service.validate_response(DASHBOARD).is_ok());
}

#[test]
fn unknown_component_is_rejected() {
    let source = "root = Stack([x], \"md\")\nx = EvilWidget(\"boom\")\n";
    let err = contract()
        .validate_response(source)
        .expect_err("unknown component must be rejected");
    assert_eq!(
        err,
        ResponseValidationError::UnknownComponent {
            name: "EvilWidget".to_owned(),
            path: "$.root.children[0]".to_owned()
        }
    );
    assert_eq!(err.code(), "unknown_component");
}

#[test]
fn unknown_action_is_rejected() {
    for action in ["@OpenUrl(\"https://example.com\")", "@DeleteAll(\"t1\")"] {
        let source = format!("root = Stack([b], \"md\")\nb = Button(\"Go\", {action})\n");
        let err = contract()
            .validate_response(&source)
            .expect_err("unregistered action must be rejected");
        assert!(
            matches!(err, ResponseValidationError::UnknownAction { .. }),
            "expected UnknownAction for {action}, got {err:?}"
        );
    }
}

#[test]
fn bad_props_are_rejected_with_paths() {
    let cases: &[(&str, &str)] = &[
        // Metric without its required value.
        ("root = Stack([m])\nm = Metric(\"Only label\")\n", "value"),
        // Text with an unknown `as` variant.
        ("root = Stack([t])\nt = Text(\"hi\", \"h9\")\n", "as"),
        // Chart height below the 160px floor.
        (
            "root = Stack([c])\nc = Chart(\"bar\", [\"a\"], [{name: \"s\", values: [1]}], 10)\n",
            "height",
        ),
        // Table row cell that is an object, not a primitive.
        (
            "root = Stack([t])\nt = DataTable(\"t\", [{key: \"n\", label: \"N\"}], [{n: {nested: 1}}])\n",
            "rows",
        ),
        // Grid columns out of the 1-6 bound.
        (
            "root = Stack([g])\ng = Grid([t], 9)\nt = Text(\"hi\")\n",
            "columns",
        ),
    ];
    for (source, needle) in cases {
        let err = contract()
            .validate_response(source)
            .expect_err("bad props must be rejected");
        match &err {
            ResponseValidationError::InvalidProps { path, .. } => assert!(
                path.contains(needle),
                "path {path} should mention {needle} for source: {source}"
            ),
            other => panic!("expected InvalidProps for {source:?}, got {other:?}"),
        }
    }
}

#[test]
fn too_many_positional_arguments_are_rejected() {
    let source = "root = Stack([t])\nt = Text(\"a\", \"p\", \"default\", \"extra\")\n";
    let err = contract()
        .validate_response(source)
        .expect_err("too many args must be rejected");
    match &err {
        ResponseValidationError::InvalidProps { message, .. } => {
            assert!(message.contains("too many"), "{message}")
        }
        other => panic!("expected InvalidProps, got {other:?}"),
    }
}

#[test]
fn oversize_response_is_rejected() {
    let filler = "a".repeat(MAX_RESPONSE_BYTES);
    let source = format!("root = Stack([t])\nt = Text(\"{filler}\")\n");
    let err = contract()
        .validate_response(&source)
        .expect_err("oversize response must be rejected");
    assert!(matches!(err, ResponseValidationError::TooLarge { .. }));
    assert_eq!(err.code(), "response_too_large");
}

#[test]
fn malformed_input_is_rejected_without_panicking() {
    let cases = [
        // Unterminated call.
        "root = Stack([t])\nt = Text(\"hi\"\n",
        // Unterminated string.
        "root = Stack([t])\nt = Text(\"hi)\n",
        // Prose instead of Lang.
        "Here is the dashboard you asked for:\n",
        // Markdown fences are not Lang.
        "```\nroot = Stack([])\n```\n",
        // HTML is not Lang.
        "root = Stack([t])\nt = <div>hi</div>\n",
        // Missing assignment operator.
        "root Stack([])\n",
    ];
    for source in cases {
        let err = contract()
            .validate_response(source)
            .expect_err("malformed input must be rejected");
        assert!(
            matches!(
                err,
                ResponseValidationError::Malformed { .. } | ResponseValidationError::MissingRoot
            ),
            "expected Malformed for {source:?}, got {err:?}"
        );
    }
}

#[test]
fn excessively_deep_nesting_is_rejected() {
    let deep = format!(
        "root = Stack([t])\nt = Text({})\n",
        "[".repeat(40) + &"]".repeat(40)
    );
    let err = contract()
        .validate_response(&deep)
        .expect_err("deep nesting must be rejected");
    assert!(
        matches!(err, ResponseValidationError::TooDeep { .. }),
        "got {err:?}"
    );
}

#[test]
fn structural_errors_are_typed() {
    let c = contract();
    assert_eq!(
        c.validate_response("t = Text(\"hi\")\n").unwrap_err(),
        ResponseValidationError::MissingRoot
    );
    assert_eq!(
        c.validate_response("").unwrap_err(),
        ResponseValidationError::MissingRoot
    );
    assert!(matches!(
        c.validate_response("root = Text(\"hi\")\n").unwrap_err(),
        ResponseValidationError::InvalidRoot { .. }
    ));
    assert_eq!(
        c.validate_response("root = Stack([missing])\n")
            .unwrap_err(),
        ResponseValidationError::UndefinedVariable {
            name: "missing".to_owned()
        }
    );
    let orphaned = format!("{DASHBOARD}extra = Text(\"orphan\")\n");
    assert_eq!(
        c.validate_response(&orphaned).unwrap_err(),
        ResponseValidationError::UnreachableVariable {
            name: "extra".to_owned()
        }
    );
    let duplicate = "root = Stack([t])\nt = Text(\"a\")\nt = Text(\"b\")\n";
    assert_eq!(
        c.validate_response(duplicate).unwrap_err(),
        ResponseValidationError::DuplicateVariable {
            name: "t".to_owned()
        }
    );
    let cyclic = "root = Stack([a])\na = b\nb = a\n";
    match c.validate_response(cyclic).unwrap_err() {
        ResponseValidationError::Malformed { message } => {
            assert!(message.contains("cyclic"), "{message}")
        }
        other => panic!("expected cyclic Malformed, got {other:?}"),
    }
}
