//! Errors returned by the Mem_Gods sidecar supervisor (MEM-01).
//!
//! The variants are deliberately small and total: a malformed wire response
//! is [`MemoryError::Protocol`], a deadline expiry is
//! [`MemoryError::Timeout`], a down/exhausted supervisor is
//! [`MemoryError::Unavailable`], and sidecar RPC errors keep their code.

/// Sidecar-specific server error codes (see `integrations/mem-gods/sidecar.py`).
pub const RPC_SECRET_DETECTED: i64 = -32001;
pub const RPC_NOT_FOUND: i64 = -32004;

/// Every failure the supervisor can return to a caller.
#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    /// The sidecar sent bytes that are not a valid JSON-RPC 2.0 response for
    /// this protocol version, or a result that does not match the typed DTO.
    #[error("sidecar protocol error: {0}")]
    Protocol(String),
    /// The call exceeded its deadline. The supervisor itself stays healthy;
    /// for writes the caller retries with the same idempotency key.
    #[error("sidecar timeout after {timeout_ms} ms")]
    Timeout {
        /// Deadline that expired, in milliseconds.
        timeout_ms: u64,
    },
    /// The sidecar is not running (never started, crashed and restart
    /// attempts exhausted, or shut down). Memory-dependent features must
    /// degrade explicitly rather than invent context.
    #[error("memory unavailable: {0}")]
    Unavailable(String),
    /// The statement matched a suspected-secret pattern; the payload names
    /// the pattern class only, never the matched value.
    #[error("secret detected: {0}")]
    SecretDetected(String),
    /// The sidecar rejected the parameters (empty/oversized statement, …).
    #[error("invalid memory request: {0}")]
    InvalidParams(String),
    /// The requested fact does not exist in that scope database.
    #[error("memory item not found: {0}")]
    NotFound(String),
    /// Any other error reported by the sidecar over JSON-RPC.
    #[error("sidecar remote error {code}: {message}")]
    Remote {
        /// JSON-RPC error code from the sidecar.
        code: i64,
        /// Human-readable sidecar error message.
        message: String,
    },
    /// Local process/transport failure while spawning or talking to the child.
    #[error("sidecar I/O error: {0}")]
    Io(String),
    /// Local scope routing/storage failure (filesystem or the
    /// `memory_scopes` mirror). Added by MEM-02's router.
    #[error("memory storage error: {0}")]
    Storage(String),
}

impl MemoryError {
    /// Map a JSON-RPC error object to the typed variant.
    pub(crate) fn from_rpc(code: i64, message: String) -> Self {
        match code {
            RPC_SECRET_DETECTED => MemoryError::SecretDetected(message),
            RPC_NOT_FOUND => MemoryError::NotFound(message),
            -32602 => MemoryError::InvalidParams(message),
            _ => MemoryError::Remote { code, message },
        }
    }
}
