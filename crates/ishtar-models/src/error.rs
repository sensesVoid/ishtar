//! Mapping from OpenCode HTTP failures to [`GatewayError`].
//!
//! The mapping is deliberately small and total: every non-success status
//! becomes exactly one `GatewayError` variant. Body snippets are capped and
//! callers must never pass prompt text or credentials into them — upstream
//! error bodies are short JSON documents from OpenCode itself.

use ishtar_core::GatewayError;
use reqwest::StatusCode;

/// Maximum characters kept from an upstream error body.
const SNIPPET_MAX_CHARS: usize = 512;

/// Truncate `body` to at most [`SNIPPET_MAX_CHARS`] characters.
pub(crate) fn snippet(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() <= SNIPPET_MAX_CHARS {
        trimmed.to_owned()
    } else {
        trimmed.chars().take(SNIPPET_MAX_CHARS).collect()
    }
}

/// Map an HTTP status (with its body text) to a `GatewayError`.
pub(crate) fn map_status_error(status: StatusCode, body: &str) -> GatewayError {
    map_status_error_with_retry_after(status, body, None)
}

/// Map an HTTP status to a `GatewayError`, carrying the upstream
/// `Retry-After` header value for rate-limit responses (COR-07).
pub(crate) fn map_status_error_with_retry_after(
    status: StatusCode,
    body: &str,
    retry_after: Option<&str>,
) -> GatewayError {
    let code = status.as_u16();
    let text = snippet(body);
    match code {
        401 | 403 => GatewayError::Unauthorized,
        404 => GatewayError::NotFound(if text.is_empty() {
            "not found".to_owned()
        } else {
            text
        }),
        409 => GatewayError::Conflict(if text.is_empty() {
            "conflict".to_owned()
        } else {
            text
        }),
        429 => GatewayError::RateLimited {
            retry_after: retry_after
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
            message: if text.is_empty() {
                "rate limited".to_owned()
            } else {
                text
            },
        },
        _ => GatewayError::Upstream(code, text),
    }
}

/// Map a transport failure (connect refused, DNS, timeout, reset, …). The
/// reqwest error's `Display` names the URL and cause but never headers or
/// bodies, so it is safe to surface to operators. Timeouts get their own
/// variant so the API can answer 504 `gateway_timeout` (COR-07) instead
/// of the generic provider-unavailable code.
pub(crate) fn map_transport_error(error: reqwest::Error) -> GatewayError {
    // Connect failures (refused, DNS, connect timeout — e.g. OpenCode
    // stopped) stay `Unavailable`; only a stall after connecting is a
    // gateway timeout.
    if error.is_timeout() && !error.is_connect() {
        GatewayError::Timeout(error.to_string())
    } else {
        GatewayError::Unavailable(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(err: &GatewayError) -> String {
        err.to_string()
    }

    #[test]
    fn maps_statuses_to_variants() {
        assert!(matches!(
            map_status_error(StatusCode::UNAUTHORIZED, "no"),
            GatewayError::Unauthorized
        ));
        assert!(matches!(
            map_status_error(StatusCode::FORBIDDEN, "no"),
            GatewayError::Unauthorized
        ));
        assert!(matches!(
            map_status_error(StatusCode::NOT_FOUND, "missing model"),
            GatewayError::NotFound(_)
        ));
        assert!(matches!(
            map_status_error(StatusCode::CONFLICT, "busy"),
            GatewayError::Conflict(_)
        ));
        match map_status_error(StatusCode::BAD_GATEWAY, "boom") {
            GatewayError::Upstream(502, body) => assert_eq!(body, "boom"),
            other => panic!("expected Upstream(502, _), got {other}"),
        }
        assert!(text_of(&map_status_error(StatusCode::INTERNAL_SERVER_ERROR, "x")).contains("500"));
    }

    #[test]
    fn maps_429_with_retry_after() {
        match map_status_error_with_retry_after(
            StatusCode::TOO_MANY_REQUESTS,
            "slow down",
            Some("7"),
        ) {
            GatewayError::RateLimited {
                retry_after,
                message,
            } => {
                assert_eq!(retry_after.as_deref(), Some("7"));
                assert_eq!(message, "slow down");
            }
            other => panic!("expected RateLimited, got {other}"),
        }
        // No (or blank) header: still rate-limited, without a retry hint.
        match map_status_error(StatusCode::TOO_MANY_REQUESTS, "") {
            GatewayError::RateLimited {
                retry_after,
                message,
            } => {
                assert_eq!(retry_after, None);
                assert_eq!(message, "rate limited");
            }
            other => panic!("expected RateLimited, got {other}"),
        }
    }

    #[test]
    fn snippet_is_capped() {
        let long = "x".repeat(10_000);
        assert_eq!(snippet(&long).chars().count(), SNIPPET_MAX_CHARS);
        assert_eq!(snippet("  hi  "), "hi");
    }
}
