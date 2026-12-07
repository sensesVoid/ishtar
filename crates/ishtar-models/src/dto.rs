//! Tolerant parsing of OpenCode v2.4.x response bodies into port types.
//!
//! Every endpoint may wrap its payload as `{ "data": ... }` or return it
//! bare, and field spellings have drifted between OpenCode versions
//! (`providerID`/`modelID` vs `providerId`/`modelId`, `type` vs `role`).
//! The helpers below accept all observed spellings so a wrapper change in
//! OpenCode is a fixture update here, not a product change.

use ishtar_core::{
    GatewayHealth, GatewayMessage, GatewaySession, ModelRef, ModelSummary, ProviderSummary,
};
use serde_json::Value;

/// The payload of a `{ "data": ... }` envelope, or the value itself.
pub(crate) fn data_of(value: &Value) -> &Value {
    match value.get("data") {
        Some(inner) => inner,
        None => value,
    }
}

/// `data` as a list: the `data` array, a bare array, or empty.
pub(crate) fn data_array(value: &Value) -> Vec<&Value> {
    match data_of(value).as_array() {
        Some(items) => items.iter().collect(),
        None => Vec::new(),
    }
}

pub(crate) fn str_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
}

pub(crate) fn u64_field(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
    })
}

pub(crate) fn bool_field(value: &Value, keys: &[&str], default: bool) -> bool {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_bool))
        .unwrap_or(default)
}

pub(crate) fn parse_health(value: &Value) -> GatewayHealth {
    let inner = data_of(value);
    let version = str_field(inner, &["version"])
        .unwrap_or_default()
        .to_owned();
    let urls = inner
        .get("urls")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    GatewayHealth { version, urls }
}

fn provider_model_count(item: &Value) -> usize {
    if let Some(count) = u64_field(item, &["model_count", "modelCount"]) {
        return count as usize;
    }
    match item.get("models") {
        Some(Value::Array(models)) => models.len(),
        Some(Value::Object(models)) => models.len(),
        _ => 0,
    }
}

pub(crate) fn parse_providers(value: &Value) -> Vec<ProviderSummary> {
    data_array(value)
        .iter()
        .filter_map(|item| {
            let id = str_field(item, &["id", "providerID", "providerId"])?;
            Some(ProviderSummary {
                id: id.to_owned(),
                name: str_field(item, &["name"]).unwrap_or(id).to_owned(),
                activation: str_field(item, &["activation", "status"])
                    .unwrap_or("auto")
                    .to_owned(),
                model_count: provider_model_count(item),
            })
        })
        .collect()
}

/// Split a combined `provider/model` id into its parts.
fn split_combined_id(id: &str) -> Option<(&str, &str)> {
    id.split_once('/')
}

pub(crate) fn parse_models(value: &Value) -> Vec<ModelSummary> {
    data_array(value)
        .iter()
        .filter_map(|item| {
            let combined = str_field(item, &["id"]);
            let provider_id = str_field(item, &["providerID", "providerId", "provider_id"])
                .map(ToOwned::to_owned)
                .or_else(|| {
                    combined
                        .and_then(split_combined_id)
                        .map(|(provider, _)| provider.to_owned())
                })?;
            let model_id = str_field(item, &["modelID", "modelId", "model_id"])
                .map(ToOwned::to_owned)
                .or_else(|| {
                    let raw = str_field(item, &["id"])?;
                    Some(
                        split_combined_id(raw)
                            .map_or(raw, |(_, model)| model)
                            .to_owned(),
                    )
                })?;
            let limit = item.get("limit");
            let context_limit = limit
                .and_then(|limit| u64_field(limit, &["context", "contextLimit", "input"]))
                .or_else(|| u64_field(item, &["context_limit", "contextLimit"]));
            let output_limit = limit
                .and_then(|limit| u64_field(limit, &["output", "outputLimit"]))
                .or_else(|| u64_field(item, &["output_limit", "outputLimit"]));
            let tools = item
                .get("capabilities")
                .and_then(|caps| caps.get("tools"))
                .and_then(Value::as_bool)
                .unwrap_or_else(|| bool_field(item, &["tools"], false));
            // `enabled` wins when present; fall back to a non-disabled status.
            let enabled = bool_field(item, &["enabled"], true)
                && str_field(item, &["status"]) != Some("disabled");
            Some(ModelSummary {
                name: str_field(item, &["name"]).unwrap_or(&model_id).to_owned(),
                provider_id,
                model_id,
                tools,
                context_limit,
                output_limit,
                enabled,
            })
        })
        .collect()
}

pub(crate) fn model_ref_of(value: Option<&Value>) -> Option<(String, String)> {
    let model = value?;
    let provider_id = str_field(model, &["providerID", "providerId", "provider_id"])?;
    let model_id = str_field(model, &["id", "modelID", "modelId"])?;
    Some((provider_id.to_owned(), model_id.to_owned()))
}

pub(crate) fn parse_session(value: &Value) -> GatewaySession {
    let inner = data_of(value).clone();
    let (model_provider, model_id) =
        model_ref_of(inner.get("model")).map_or((None, None), |(p, m)| (Some(p), Some(m)));
    GatewaySession {
        id: str_field(&inner, &["id"]).unwrap_or_default().to_owned(),
        title: str_field(&inner, &["title"]).map(ToOwned::to_owned),
        model_provider,
        model_id,
        raw: inner,
    }
}

pub(crate) fn parse_messages(value: &Value) -> Vec<GatewayMessage> {
    data_array(value)
        .iter()
        .map(|item| GatewayMessage {
            id: str_field(item, &["id"]).unwrap_or_default().to_owned(),
            role: str_field(item, &["role", "type"])
                .unwrap_or_default()
                .to_owned(),
            raw: (*item).clone(),
        })
        .collect()
}

/// Serialize a [`ModelRef`] the way OpenCode expects it.
pub(crate) fn model_ref_body(model: &ModelRef) -> Value {
    let mut body = serde_json::json!({
        "id": model.model_id,
        "providerID": model.provider_id,
    });
    if let Some(variant) = &model.variant {
        body["variant"] = Value::String(variant.clone());
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn providers_accept_envelope_and_bare_array() {
        let enveloped = json!({"data": [{"id": "opencode", "name": "OpenCode", "activation": "enabled", "models": [{"id": "a"}, {"id": "b"}]}]});
        let providers = parse_providers(&enveloped);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].activation, "enabled");
        assert_eq!(providers[0].model_count, 2);

        let bare = json!([{"id": "x"}]);
        let providers = parse_providers(&bare);
        assert_eq!(providers[0].name, "x");
        assert_eq!(providers[0].activation, "auto");
    }

    #[test]
    fn models_accept_combined_and_split_ids() {
        let value = json!({"data": [{
            "id": "opencode/deepseek-v4.1-flash-free",
            "modelID": "deepseek-v4.1-flash-free",
            "providerID": "opencode",
            "name": "DeepSeek V4.1 Flash (free)",
            "capabilities": {"tools": true},
            "enabled": true,
            "limit": {"context": 131072, "output": 8192}
        }, {
            "id": "anthropic/claude-x",
            "name": "Claude X",
            "capabilities": {"tools": false},
            "status": "disabled",
            "limit": {"context": 200000}
        }]});
        let models = parse_models(&value);
        assert_eq!(models.len(), 2);
        let first = &models[0];
        assert_eq!(first.provider_id, "opencode");
        assert_eq!(first.model_id, "deepseek-v4.1-flash-free");
        assert!(first.tools);
        assert_eq!(first.context_limit, Some(131_072));
        assert_eq!(first.output_limit, Some(8_192));
        assert!(first.enabled);
        let second = &models[1];
        assert_eq!(second.provider_id, "anthropic");
        assert_eq!(second.model_id, "claude-x");
        assert!(!second.tools);
        assert!(!second.enabled);
        assert_eq!(second.output_limit, None);
    }

    #[test]
    fn session_and_messages_parse_envelopes() {
        let session = parse_session(&json!({"data": {
            "id": "ses_1", "title": "T",
            "model": {"id": "m1", "providerID": "opencode", "variant": "max"}
        }}));
        assert_eq!(session.id, "ses_1");
        assert_eq!(session.title.as_deref(), Some("T"));
        assert_eq!(session.model_provider.as_deref(), Some("opencode"));
        assert_eq!(session.model_id.as_deref(), Some("m1"));

        let messages = parse_messages(&json!({"data": [
            {"id": "msg_1", "type": "user"},
            {"id": "msg_2", "role": "assistant"}
        ]}));
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[1].role, "assistant");
    }

    #[test]
    fn health_parses_version_and_urls() {
        let health = parse_health(&json!({"version": "2.4.3", "urls": ["http://127.0.0.1:4096"]}));
        assert_eq!(health.version, "2.4.3");
        assert_eq!(health.urls, vec!["http://127.0.0.1:4096"]);
    }
}
