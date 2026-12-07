//! Per-execution HMAC tokens (AGT-03).
//!
//! Every ISHTAR MCP tool call carries an `_execution_token`: a short-lived
//! HMAC-SHA256-signed token binding the call to one execution
//! (`{execution_id, task_id, agent_id, exp}`), plus the execution's
//! `project_id` when it has one — the built-in tools scope project
//! resources from the verified context, never from model-supplied
//! arguments, so the project must ride inside the signed claims.
//!
//! Format: `base64url(payload_json) "." base64url(hmac_sha256(payload_b64))`
//! with padding-free base64url. Verification recomputes the MAC over the
//! payload segment and compares with [`hmac::Mac::verify_slice`]
//! (constant-time), then checks `exp`. The key itself is never logged
//! (its `Debug` output is redacted) and the token is never written to
//! logs, events, or persisted transcripts by the orchestrator.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// Default execution-token lifetime: 15 minutes (the plan's approval-expiry
/// horizon); the orchestrator shortens it to the execution deadline when
/// that is sooner.
pub const DEFAULT_TOKEN_TTL_SECS: i64 = 900;

/// The claims bound into one execution token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionClaims {
    pub execution_id: Uuid,
    pub task_id: Uuid,
    pub agent_id: Uuid,
    /// Execution project, when the task belongs to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
    /// Expiry, unix seconds.
    pub exp: i64,
}

/// Why a token was rejected. MCP maps every variant to the stable
/// `unauthorized` tool-error code; the distinction exists for tests and
/// operator logs (which must never carry the token itself).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    #[error("malformed execution token")]
    Malformed,
    #[error("invalid execution token")]
    BadSignature,
    #[error("execution token expired")]
    Expired,
}

impl TokenError {
    /// Stable machine code exposed to MCP callers.
    pub fn code(&self) -> &'static str {
        "unauthorized"
    }
}

/// HMAC signer/verifier for execution tokens. The key comes from
/// `ISHTAR_MCP_TOKEN_KEY`, falling back to the instance bearer token
/// (`ISHTAR_AUTH_TOKEN`) — see [`TokenSigner::from_env_or`].
#[derive(Clone)]
pub struct TokenSigner {
    key: Vec<u8>,
}

impl std::fmt::Debug for TokenSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSigner")
            .field("key", &"<redacted>")
            .finish()
    }
}

impl TokenSigner {
    pub fn new(key: impl Into<Vec<u8>>) -> Self {
        Self { key: key.into() }
    }

    /// Resolve the signing key from explicit values: the dedicated MCP key
    /// when present and non-blank, otherwise the fallback (the instance
    /// auth token). Returns `None` when both are empty — callers fail
    /// closed (no signer, MCP calls stay unauthorized / prompt carries no
    /// token) rather than signing with an empty key.
    pub fn from_env_or(mcp_key: Option<&str>, fallback: &str) -> Option<Self> {
        let key = mcp_key
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let fallback = fallback.trim();
                (!fallback.is_empty()).then(|| fallback.to_owned())
            })?;
        Some(Self::new(key.into_bytes()))
    }

    /// Resolve the signing key from the process environment
    /// (`ISHTAR_MCP_TOKEN_KEY`, else `ISHTAR_AUTH_TOKEN`).
    pub fn from_env() -> Option<Self> {
        Self::from_env_or(
            std::env::var("ISHTAR_MCP_TOKEN_KEY").ok().as_deref(),
            &std::env::var("ISHTAR_AUTH_TOKEN").unwrap_or_default(),
        )
    }

    fn mac(&self, payload_b64: &str) -> Result<HmacSha256, TokenError> {
        let mut mac = HmacSha256::new_from_slice(&self.key).map_err(|_| TokenError::Malformed)?;
        mac.update(payload_b64.as_bytes());
        Ok(mac)
    }

    /// Sign claims into a compact token string.
    pub fn sign(&self, claims: &ExecutionClaims) -> String {
        let payload = serde_json::to_vec(claims).expect("claims serialize");
        let payload_b64 = URL_SAFE_NO_PAD.encode(payload);
        let mac = self.mac(&payload_b64).expect("hmac accepts any key length");
        let signature = mac.finalize().into_bytes();
        format!("{payload_b64}.{}", URL_SAFE_NO_PAD.encode(signature))
    }

    /// Sign a fresh token for one execution expiring `ttl_secs` after
    /// `now_unix`.
    pub fn sign_for(
        &self,
        execution_id: Uuid,
        task_id: Uuid,
        agent_id: Uuid,
        project_id: Option<Uuid>,
        now_unix: i64,
        ttl_secs: i64,
    ) -> String {
        self.sign(&ExecutionClaims {
            execution_id,
            task_id,
            agent_id,
            project_id,
            exp: now_unix + ttl_secs.max(0),
        })
    }

    /// Verify a token at `now_unix`: signature first (constant-time),
    /// then expiry. A token is expired when `exp <= now`.
    pub fn verify(&self, token: &str, now_unix: i64) -> Result<ExecutionClaims, TokenError> {
        let (payload_b64, signature_b64) = token.split_once('.').ok_or(TokenError::Malformed)?;
        if payload_b64.is_empty() || signature_b64.is_empty() || signature_b64.contains('.') {
            return Err(TokenError::Malformed);
        }
        let signature = URL_SAFE_NO_PAD
            .decode(signature_b64)
            .map_err(|_| TokenError::Malformed)?;
        let mac = self.mac(payload_b64)?;
        mac.verify_slice(&signature)
            .map_err(|_| TokenError::BadSignature)?;
        let payload = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .map_err(|_| TokenError::Malformed)?;
        let claims: ExecutionClaims =
            serde_json::from_slice(&payload).map_err(|_| TokenError::Malformed)?;
        if claims.exp <= now_unix {
            return Err(TokenError::Expired);
        }
        Ok(claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(exp: i64) -> ExecutionClaims {
        ExecutionClaims {
            execution_id: Uuid::now_v7(),
            task_id: Uuid::now_v7(),
            agent_id: Uuid::now_v7(),
            project_id: Some(Uuid::now_v7()),
            exp,
        }
    }

    #[test]
    fn sign_verify_round_trip() {
        let signer = TokenSigner::new(b"test-key");
        let expected = claims(2_000);
        let token = signer.sign(&expected);
        assert_eq!(signer.verify(&token, 1_000).unwrap(), expected);
    }

    #[test]
    fn tampered_payload_and_wrong_key_fail_signature() {
        let signer = TokenSigner::new(b"test-key");
        let token = signer.sign(&claims(2_000));
        let [payload, signature] = token.split('.').collect::<Vec<_>>()[..] else {
            unreachable!()
        };
        let forged_payload = if payload.starts_with('A') {
            format!("B{payload}")
        } else {
            format!("A{payload}")
        };
        assert_eq!(
            signer.verify(&format!("{forged_payload}.{signature}"), 1_000),
            Err(TokenError::BadSignature)
        );
        let other = TokenSigner::new(b"other-key");
        assert_eq!(other.verify(&token, 1_000), Err(TokenError::BadSignature));
    }

    #[test]
    fn expired_and_malformed_tokens_are_rejected() {
        let signer = TokenSigner::new(b"test-key");
        let token = signer.sign(&claims(1_500));
        assert_eq!(signer.verify(&token, 1_500), Err(TokenError::Expired));
        assert_eq!(signer.verify(&token, 9_999), Err(TokenError::Expired));
        assert_eq!(signer.verify("garbage", 0), Err(TokenError::Malformed));
        assert_eq!(signer.verify("a.b.c", 0), Err(TokenError::Malformed));
        assert_eq!(signer.verify("", 0), Err(TokenError::Malformed));
        assert_eq!(TokenError::Expired.code(), "unauthorized");
    }

    #[test]
    fn key_resolution_prefers_dedicated_key_and_rejects_empty() {
        let dedicated = TokenSigner::from_env_or(Some(" mcp-key "), "auth").unwrap();
        let claims = claims(2_000);
        let token = dedicated.sign(&claims);
        assert!(TokenSigner::new(b"mcp-key").verify(&token, 0).is_ok());
        assert!(TokenSigner::from_env_or(None, "auth").is_some());
        assert!(TokenSigner::from_env_or(Some("  "), "").is_none());
        assert!(TokenSigner::from_env_or(None, "").is_none());
        assert!(!format!("{:?}", TokenSigner::new(b"super-secret")).contains("super-secret"));
    }
}
