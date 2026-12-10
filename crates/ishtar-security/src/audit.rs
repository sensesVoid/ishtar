//! Audit verification surface (EXT-06).
//!
//! The canonical chain primitives (canonical JSON, hash computation,
//! chain verification, payload scrubbing, free-text secret masking)
//! live in `ishtar_core::services::audit_chain` so `ishtar-database`
//! can append chained rows without depending on this crate. This
//! module re-exports them as the security crate's audit API: callers
//! that already depend on `ishtar-security` get the same functions
//! (and the same definitions) from here.
//!
//! Format: `hash_n = sha256(hash_{n-1} || canonical_json(row_n))`
//! over `id, actor_type, actor_id, action, target_type, target_id,
//! payload, created_at`; rows written before the chain keep NULL
//! hashes and are a tolerated legacy prefix. Verification reports
//! never carry payloads.

pub use ishtar_core::ports::{AuditLogRow, AuditMismatch, AuditVerifyReport};
pub use ishtar_core::services::audit_chain::{
    canonical_json, canonical_row_json, compute_hash, scrub_audit_payload, scrub_sensitive_text,
    verify_chain,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reexported_primitives_match_core_definitions() {
        let value = serde_json::json!({"b": 1, "a": 2});
        assert_eq!(canonical_json(&value), "{\"a\":2,\"b\":1}");
        let scrubbed = scrub_sensitive_text("api_key=SENTINEL");
        assert!(!scrubbed.contains("SENTINEL"), "{scrubbed}");
    }
}
