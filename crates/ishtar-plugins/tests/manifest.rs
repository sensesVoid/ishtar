//! EXT-04 manifest validation tests: shape, identity, permissions,
//! reserved keys, secrets, schemas, and generated tool keys.

use ishtar_plugins::{generated_tool_key, parse_manifest, slugify};
use serde_json::{Value, json};

fn valid() -> Value {
    json!({
        "id": "com.example.csv-tools",
        "version": "0.1.0",
        "name": "CSV Tools",
        "description": "Summarizes CSV text.",
        "runtime": "wasm",
        "entry": "plugin.wasm",
        "capabilities": ["tools"],
        "permissions": { "filesystem": "none", "network": "none" },
        "tools": [{
            "key": "csv.summarize",
            "input_schema": { "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] },
            "output_schema": { "type": "object", "properties": { "summary": { "type": "string" } }, "required": ["summary"] }
        }],
        "config_schema": { "type": "object", "properties": { "row_limit": { "type": "integer" } } }
    })
}

fn expect_invalid(manifest: &Value, why: &str) {
    let err = parse_manifest(manifest).unwrap_err();
    assert_eq!(
        err.code, "validation_error",
        "{why}: expected validation_error, got {}: {}",
        err.code, err.message
    );
}

#[test]
fn valid_manifest_parses_and_generates_keys() {
    let manifest = parse_manifest(&valid()).unwrap();
    assert_eq!(manifest.id, "com.example.csv-tools");
    assert_eq!(manifest.version, "0.1.0");
    assert_eq!(manifest.tools.len(), 1);
    assert_eq!(manifest.tools[0].key, "csv.summarize");
    assert_eq!(
        generated_tool_key(&manifest.id, "csv.summarize"),
        "plugin.com-example-csv-tools.csv-summarize"
    );
    // Optional medium risk declarations are accepted (and ignored:
    // generated tools are always medium).
    let mut with_risk = valid();
    with_risk["risk"] = json!("medium");
    with_risk["tools"][0]["risk"] = json!("medium");
    assert!(parse_manifest(&with_risk).is_ok());
}

#[test]
fn slugify_is_safe_and_bounded() {
    assert_eq!(
        slugify("com.example.csv-tools", 48),
        "com-example-csv-tools"
    );
    assert_eq!(slugify("CSV Summarize!", 48), "csv-summarize");
    assert_eq!(slugify("  ..__  ", 48), "plugin");
    assert_eq!(slugify(&"x".repeat(100), 10).len(), 10);
    assert_eq!(generated_tool_key("a.b", "c.d"), "plugin.a-b.c-d");
}

#[test]
fn identity_and_version_rules() {
    for (id, why) in [
        ("Com.Example", "uppercase id"),
        ("com_example.tools", "underscore id"),
        ("com..example", "double dot id"),
        (".leading-dot", "leading dot"),
        ("trailing-dot.", "trailing dot"),
        ("-leading-dash", "leading dash"),
        ("trailing-dash-", "trailing dash"),
        ("", "empty id"),
        ("has space", "space in id"),
        ("slash/id", "slash in id"),
    ] {
        let mut m = valid();
        m["id"] = json!(id);
        expect_invalid(&m, why);
    }
    let mut m = valid();
    m["id"] = json!("a".repeat(121));
    expect_invalid(&m, "id too long");

    for version in [
        "1.0",
        "v1.0.0",
        "01.0.0",
        "1.0.0-",
        "1.0.0+",
        "1.0.0-alpha..1",
        "1.0.x",
        "",
    ] {
        let mut m = valid();
        m["version"] = json!(version);
        expect_invalid(&m, &format!("bad semver {version:?}"));
    }
    for version in [
        "1.0.0",
        "0.0.0",
        "10.20.30",
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0+build.5",
        "1.0.0-rc.1+build",
    ] {
        let mut m = valid();
        m["version"] = json!(version);
        assert!(parse_manifest(&m).is_ok(), "semver {version:?} must pass");
    }
}

#[test]
fn runtime_entry_capabilities_and_permissions_are_locked() {
    let mut m = valid();
    m["runtime"] = json!("native");
    expect_invalid(&m, "native runtime");
    let mut m = valid();
    m["runtime"] = json!("wasm32");
    expect_invalid(&m, "runtime must be exactly wasm");

    for entry in [
        "other.wasm",
        "../plugin.wasm",
        "sub/plugin.wasm",
        "plugin\\x.wasm",
        "/abs/plugin.wasm",
        "plugin.wasm.exe",
        "PLUGIN.WASM",
    ] {
        let mut m = valid();
        m["entry"] = json!(entry);
        expect_invalid(&m, &format!("bad entry {entry:?}"));
    }

    for caps in [
        json!([]),
        json!(["memory"]),
        json!(["tools", "network"]),
        json!(["tools", "tools"]),
        json!(["filesystem"]),
        json!(["shell"]),
        json!(["mcp"]),
        json!(["plugin"]),
        json!(["approval"]),
        json!(["permission"]),
        json!("tools"),
    ] {
        let mut m = valid();
        m["capabilities"] = caps;
        expect_invalid(&m, "capabilities must be exactly [tools]");
    }

    for perms in [
        json!({ "filesystem": "read", "network": "none" }),
        json!({ "filesystem": "none", "network": "http" }),
        json!({ "filesystem": "none" }),
        json!({ "network": "none" }),
        json!({ "filesystem": "none", "network": "none", "shell": "exec" }),
        json!({ "filesystem": "none", "network": "none", "permissions": ["*"] }),
        json!({}),
        json!("none"),
    ] {
        let mut m = valid();
        m["permissions"] = perms;
        expect_invalid(&m, "permissions must be exactly filesystem/network none");
    }
}

#[test]
fn secrets_and_self_grants_are_rejected_everywhere() {
    let mut m = valid();
    m["approve_always"] = json!(true);
    expect_invalid(&m, "approve_always");
    let mut m = valid();
    m["tools"][0]["approve_always"] = json!(true);
    expect_invalid(&m, "nested approve_always");
    let mut m = valid();
    m["api_key"] = json!("SENTINEL");
    expect_invalid(&m, "api_key");
    let mut m = valid();
    m["tools"][0]["input_schema"]["properties"]["_execution_token"] = json!({ "type": "string" });
    expect_invalid(&m, "execution token in schema");
    let mut m = valid();
    m["tools"][0]["input_schema"]["required"] = json!(["text", "execution_token"]);
    expect_invalid(&m, "execution_token required in schema");
    let mut m = valid();
    m["tools"][0]["output_schema"]["properties"]["password"] = json!({ "type": "string" });
    expect_invalid(&m, "password property in schema");
    let mut m = valid();
    m["config_schema"] =
        json!({ "type": "object", "properties": { "secret": { "type": "string" } } });
    expect_invalid(&m, "secret in config schema");
    let mut m = valid();
    m["description"] = json!("api_key = abcdefgh12345678");
    expect_invalid(&m, "secret assignment in description");
    let mut m = valid();
    m["permissions"] = json!({ "filesystem": "none", "network": "none", "grant": ["*"] });
    expect_invalid(&m, "permission grant widening");
    let mut m = valid();
    m["tools"][0]["permissions"] = json!({ "allow": ["*"] });
    expect_invalid(&m, "tool-level permission grant");
}

#[test]
fn reserved_and_external_tool_keys_are_rejected() {
    for key in [
        "shell.exec",
        "memory.remember",
        "filesystem.write",
        "approval.grant",
        "approval.decide",
        "mcp.echo",
        "plugin.install",
        "memory.read",
        "web.search",
        "external.send",
        "permission.grant",
        "csv.grant-all",
        "slack.send",
        "email.send",
        "message.send",
        "csv.install",
        "CSV.UPPER",
        "csv..double",
        "-leading.csv",
        "csv.exploded-",
        "has space.key",
    ] {
        let mut m = valid();
        m["tools"][0]["key"] = json!(key);
        expect_invalid(&m, &format!("reserved/unsafe tool key {key:?}"));
    }
}

#[test]
fn high_and_critical_risk_cannot_be_self_declared() {
    for risk in ["high", "critical", "low"] {
        let mut m = valid();
        m["risk"] = json!(risk);
        expect_invalid(&m, &format!("top-level risk {risk}"));
        let mut m = valid();
        m["tools"][0]["risk"] = json!(risk);
        expect_invalid(&m, &format!("tool risk {risk}"));
    }
}

#[test]
fn schema_and_shape_rules() {
    // missing / extra top-level keys
    let mut m = valid();
    m.as_object_mut().unwrap().remove("name");
    expect_invalid(&m, "missing name");
    let mut m = valid();
    m["surprise"] = json!(true);
    expect_invalid(&m, "unknown top-level key");
    let mut m = valid();
    m["tools"][0]["surprise"] = json!(true);
    expect_invalid(&m, "unknown tool key");

    // name / description bounds
    let mut m = valid();
    m["name"] = json!("   ");
    expect_invalid(&m, "blank name");
    let mut m = valid();
    m["name"] = json!("n".repeat(121));
    expect_invalid(&m, "name too long");
    let mut m = valid();
    m["description"] = json!("d".repeat(1001));
    expect_invalid(&m, "description too long");

    // tools list bounds + duplicates
    let mut m = valid();
    m["tools"] = json!([]);
    expect_invalid(&m, "empty tools");
    let mut m = valid();
    m["tools"] = json!([m["tools"][0].clone(), m["tools"][0].clone()]);
    expect_invalid(&m, "duplicate tool keys");
    let mut m = valid();
    let mut many = Vec::new();
    for i in 0..33 {
        many.push(json!({
            "key": format!("csv.tool{i}"),
            "input_schema": {},
            "output_schema": {}
        }));
    }
    m["tools"] = json!(many);
    expect_invalid(&m, "too many tools");

    // schemas must be objects, compile, and stay bounded
    let mut m = valid();
    m["tools"][0]["input_schema"] = json!("nope");
    expect_invalid(&m, "input schema not object");
    let mut m = valid();
    m["tools"][0]["input_schema"] = json!({ "type": "nonsense" });
    expect_invalid(&m, "input schema does not compile");
    let mut m = valid();
    m["tools"][0]["output_schema"] = json!({ "type": "nonsense" });
    expect_invalid(&m, "output schema does not compile");
    let mut m = valid();
    m["tools"][0]["input_schema"] = json!({
        "type": "object",
        "properties": { "blob": { "type": "string", "minLength": 40000 } },
        "description": "x".repeat(40000)
    });
    expect_invalid(&m, "input schema oversized");

    // config_schema must be an object that compiles
    let mut m = valid();
    m["config_schema"] = json!("nope");
    expect_invalid(&m, "config schema not object");
    let mut m = valid();
    m["config_schema"] = json!({ "type": "nonsense" });
    expect_invalid(&m, "config schema does not compile");

    // manifest root must be an object
    expect_invalid(&json!([1, 2]), "manifest not an object");
    expect_invalid(&json!("text"), "manifest not an object (string)");
}

#[test]
fn generated_keys_avoid_collisions_and_stay_bounded() {
    let mut m = valid();
    m["id"] = json!(format!("{}.{}", "a".repeat(60), "b".repeat(59)));
    // generated key would exceed the bound -> reject at parse time
    let parsed = parse_manifest(&m);
    assert!(
        parsed.is_err(),
        "over-long generated key must be rejected: {parsed:?}"
    );
}
