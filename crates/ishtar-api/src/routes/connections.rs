//! Connection + credential endpoints (EXT-05).
//!
//! Thin HTTP surface over `ishtar_security` services. Secrets
//! arrive transiently in request bodies (`secret` fields on
//! create/update/rotate), are encrypted inside the service, and
//! are never echoed: public views carry `secret_configured`
//! only — no plaintext, ciphertext, nonce, or `secret_ref`.
//! Request structs deliberately have no `Debug` derive so a
//! secret can never ride a stray log line. Key rotation never
//! accepts key material in a body: `POST
//! /api/v1/credentials/rotate-key` reads
//! `ISHTAR_MASTER_KEY_NEXT` + `ISHTAR_MASTER_KEY_NEXT_VERSION`
//! from the process environment and returns `{rotated_count}`
//! only. Unwired (no master key) is a 503 — fails closed.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ishtar_core::ports::{Connection, ConnectionStatus};
use ishtar_security::{
    ConnectionError, ConnectionPatch, ConnectionService, CredentialMeta, CredentialService,
    MasterKey, NewConnectionInput, SecretString, redact_value,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// `POST /api/v1/connections` body (no `Debug`: carries a secret).
#[derive(Deserialize)]
pub struct CreateConnectionRequest {
    pub provider: String,
    pub name: String,
    #[serde(default)]
    pub config: Option<Value>,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

/// `PUT/PATCH /api/v1/connections/{id}` body (no `Debug`).
#[derive(Deserialize, Default)]
pub struct UpdateConnectionRequest {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub config: Option<Value>,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub clear_secret: Option<bool>,
    #[serde(default)]
    pub status: Option<String>,
}

/// `POST /api/v1/credentials` body (no `Debug`: carries a secret).
#[derive(Deserialize)]
pub struct CreateCredentialRequest {
    pub name: String,
    pub secret: String,
}

/// `POST /api/v1/credentials/{id}/rotate-secret` body (no `Debug`).
#[derive(Deserialize)]
pub struct RotateSecretRequest {
    pub secret: String,
}

/// `POST /api/v1/credentials/retire-key-version` body.
#[derive(Deserialize)]
pub struct RetireKeyRequest {
    pub version: i32,
}

pub async fn list_connections(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = require_connections(&state)?;
    let items: Vec<Value> = service
        .list()
        .await
        .map_err(map_error)?
        .iter()
        .map(public_connection)
        .collect();
    Ok(Json(json!({ "items": items })).into_response())
}

pub async fn create_connection(
    State(state): State<AppState>,
    Json(request): Json<CreateConnectionRequest>,
) -> Result<Response, ApiError> {
    let service = require_connections(&state)?;
    let conn = service
        .create(NewConnectionInput {
            provider: request.provider,
            name: request.name,
            config: request.config.unwrap_or_else(|| json!({})),
            secret: request.secret.map(SecretString::from),
            status: parse_status(request.status.as_deref())?,
        })
        .await
        .map_err(map_error)?;
    Ok((StatusCode::CREATED, Json(public_connection(&conn))).into_response())
}

pub async fn get_connection(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_connections(&state)?;
    let conn = service.get(id).await.map_err(map_error)?;
    Ok(Json(public_connection(&conn)).into_response())
}

pub async fn update_connection(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    request: Option<Json<UpdateConnectionRequest>>,
) -> Result<Response, ApiError> {
    let service = require_connections(&state)?;
    let request = request.map(|Json(body)| body).unwrap_or_default();
    let conn = service
        .update(
            id,
            ConnectionPatch {
                provider: request.provider,
                name: request.name,
                config: request.config,
                secret: request.secret.map(SecretString::from),
                clear_secret: request.clear_secret.unwrap_or(false),
                status: parse_status(request.status.as_deref())?,
            },
        )
        .await
        .map_err(map_error)?;
    Ok(Json(public_connection(&conn)).into_response())
}

pub async fn delete_connection(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_connections(&state)?;
    service.remove(id).await.map_err(map_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn test_connection(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_connections(&state)?;
    let conn = service.test(id).await.map_err(map_error)?;
    Ok(Json(public_connection(&conn)).into_response())
}

pub async fn list_credentials(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = require_credentials(&state)?;
    let items: Vec<Value> = service
        .list_credentials()
        .await
        .map_err(map_error)?
        .iter()
        .map(public_credential)
        .collect();
    Ok(Json(json!({ "items": items })).into_response())
}

pub async fn create_credential(
    State(state): State<AppState>,
    Json(request): Json<CreateCredentialRequest>,
) -> Result<Response, ApiError> {
    let service = require_credentials(&state)?;
    let meta = service
        .create_credential(&request.name, &SecretString::from(request.secret))
        .await
        .map_err(map_error)?;
    Ok((StatusCode::CREATED, Json(public_credential(&meta))).into_response())
}

pub async fn delete_credential(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let service = require_credentials(&state)?;
    service.delete_credential(id).await.map_err(map_error)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn rotate_secret(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(request): Json<RotateSecretRequest>,
) -> Result<Response, ApiError> {
    let service = require_credentials(&state)?;
    let meta = service
        .rotate_secret(id, &SecretString::from(request.secret), None)
        .await
        .map_err(map_error)?;
    Ok(Json(public_credential(&meta)).into_response())
}

/// Re-encrypt every credential under the env-supplied next key.
/// The key never travels in a request body; only the count is
/// returned.
pub async fn rotate_key(State(state): State<AppState>) -> Result<Response, ApiError> {
    let service = require_credentials(&state)?;
    let material = std::env::var("ISHTAR_MASTER_KEY_NEXT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            ApiError::coded(
                422,
                "master_key_unavailable",
                "ISHTAR_MASTER_KEY_NEXT is not configured",
                json!({}),
            )
        })?;
    let version_raw = std::env::var("ISHTAR_MASTER_KEY_NEXT_VERSION").ok();
    let version: i32 = version_raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ApiError::coded(
                422,
                "invalid_key_version",
                "ISHTAR_MASTER_KEY_NEXT_VERSION is not configured",
                json!({}),
            )
        })?
        .parse()
        .ok()
        .filter(|value| *value >= 1)
        .ok_or_else(|| {
            ApiError::coded(
                422,
                "invalid_key_version",
                "ISHTAR_MASTER_KEY_NEXT_VERSION must be a positive integer",
                json!({}),
            )
        })?;
    let new_key = MasterKey::decode(&material)
        .map_err(|_| ApiError::coded(422, "invalid_master_key", "invalid master key", json!({})))?;
    let rotated_count = service
        .rotate_key_version(&new_key, version)
        .await
        .map_err(map_error)?;
    Ok(Json(json!({ "rotated_count": rotated_count })).into_response())
}

/// Report whether an older key version may be retired (nothing
/// remains below it). Removing the old key from env/keyring
/// stays an operator action; this endpoint never mutates keys.
pub async fn retire_key_version(
    State(state): State<AppState>,
    Json(request): Json<RetireKeyRequest>,
) -> Result<Response, ApiError> {
    let service = require_credentials(&state)?;
    let outcome = service
        .retire_key_version(request.version)
        .await
        .map_err(map_error)?;
    if !outcome.retired {
        return Err(ApiError::coded(
            409,
            "key_version_in_use",
            "credentials remain below this key version",
            json!({ "remaining_below": outcome.remaining_below }),
        ));
    }
    Ok(Json(json!({
        "version": outcome.version,
        "retired": true,
        "remaining_below": outcome.remaining_below,
    }))
    .into_response())
}

fn parse_status(raw: Option<&str>) -> Result<Option<ConnectionStatus>, ApiError> {
    match raw {
        None => Ok(None),
        Some(value) => ConnectionStatus::parse(value).map(Some).ok_or_else(|| {
            ApiError::coded(
                422,
                "validation_error",
                "status must be disabled, connected, failed, or needs_auth",
                json!({}),
            )
        }),
    }
}

fn require_connections(state: &AppState) -> Result<Arc<ConnectionService>, ApiError> {
    state.connections().ok_or_else(|| {
        ApiError::coded(
            503,
            "connections_unavailable",
            "connections are unavailable (no master key configured)",
            json!({}),
        )
    })
}

fn require_credentials(state: &AppState) -> Result<Arc<CredentialService>, ApiError> {
    state.credentials().ok_or_else(|| {
        ApiError::coded(
            503,
            "connections_unavailable",
            "credentials are unavailable (no master key configured)",
            json!({}),
        )
    })
}

fn map_error(error: ConnectionError) -> ApiError {
    match error.code.as_str() {
        "not_found" => ApiError::NotFound,
        "validation_error" => ApiError::coded(422, "validation_error", error.message, json!({})),
        "conflict" => ApiError::Conflict(error.message),
        "version_conflict" => ApiError::coded(409, "version_conflict", error.message, json!({})),
        "decrypt_failed" => ApiError::coded(
            422,
            "decrypt_failed",
            "credential decryption failed",
            json!({}),
        ),
        "unknown_key_version" => ApiError::coded(
            422,
            "unknown_key_version",
            "unknown credential key version",
            json!({}),
        ),
        "invalid_nonce" => ApiError::coded(
            422,
            "decrypt_failed",
            "credential decryption failed",
            json!({}),
        ),
        _ => ApiError::Internal(anyhow::anyhow!(
            "connection operation failed: {}",
            error.code
        )),
    }
}

/// Allowlisted connection view: `secret_configured` only — never
/// `secret_ref`, ciphertext, nonce, or plaintext. Config/health
/// go through `redact_value` (stronger than
/// `sanitize_config_value`): secret-shaped keys such as
/// `secret_ref`/`ciphertext`/`nonce`/`master_key` are dropped
/// even if a stored row somehow carried them (defense in depth
/// on top of the service+DB scrubbing).
fn public_connection(conn: &Connection) -> Value {
    json!({
        "id": conn.id,
        "provider": conn.provider,
        "name": conn.name,
        "config": redact_value(&conn.config),
        "secret_configured": conn.secret_ref.is_some(),
        "status": conn.status.as_str(),
        "health": redact_value(&conn.health),
        "created_at": conn.created_at.to_rfc3339(),
        "updated_at": conn.updated_at.to_rfc3339(),
    })
}

/// Safe credential metadata view.
fn public_credential(meta: &CredentialMeta) -> Value {
    json!({
        "id": meta.id,
        "name": meta.name,
        "secret_configured": true,
        "key_version": meta.key_version,
        "created_at": meta.created_at.to_rfc3339(),
        "rotated_at": meta.rotated_at.map(|t| t.to_rfc3339()),
    })
}
