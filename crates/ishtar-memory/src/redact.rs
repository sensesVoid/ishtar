//! Suspected-secret screening for memory writes (MEM-05).
//!
//! The canonical scanner lives in `ishtar-core`
//! (`services::memory_admin_service::suspected_secret_class`) so the
//! write-policy service can screen statements and reasons *before*
//! any sidecar call without depending on this adapter crate. Its
//! pattern classes mirror the sidecar's own screen
//! (`integrations/mem-gods/sidecar.py`): `private_key`,
//! `aws_access_key`, `github_token`, `api_key`, `jwt`,
//! `bearer_token`, `secret_assignment`. This module re-exports it
//! under adapter-side names and adds the boolean convenience the
//! sidecar-facing code uses.
//!
//! A hit names the pattern class only — never the matched value —
//! so screening results are safe to put in API responses, events,
//! audit rows, and logs.

/// Pattern class of the first suspected secret in `text`, if any.
pub use ishtar_core::services::memory_admin_service::suspected_secret_class as secret_pattern_class;

/// `secret_pattern_class` under its core-policy name.
pub use ishtar_core::services::memory_admin_service::suspected_secret_class;

/// Whether `text` looks like it contains a suspected secret.
pub fn contains_suspected_secret(text: &str) -> bool {
    secret_pattern_class(text).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn re_exported_scanner_matches_core_classes() {
        assert_eq!(
            secret_pattern_class("sk-abcdefghijklmnopqrstuv"),
            Some("api_key")
        );
        assert_eq!(
            suspected_secret_class("AKIAIOSFODNN7EXAMPLE"),
            Some("aws_access_key")
        );
        assert!(contains_suspected_secret("password: correcthorsebattery"));
        assert!(!contains_suspected_secret("the ham is smoked"));
    }
}
