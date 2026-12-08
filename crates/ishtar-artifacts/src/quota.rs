//! Per-project artifact quota (AUT-04).
//!
//! The limit comes from `ISHTAR_PROJECT_QUOTA_BYTES` (default 5 GiB) and
//! is charged against the bytes of every live version in the project.
//! The service checks the quota *before* any blob is written, so a
//! rejected upload leaves neither a row nor a file behind. The check is
//! not an advisory-lock guarantee under concurrent uploads (see the
//! Phase-5 plan risks); it is exact for sequential writers.

/// Default per-project quota: 5 GiB.
pub const DEFAULT_PROJECT_QUOTA_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Environment variable overriding [`DEFAULT_PROJECT_QUOTA_BYTES`].
pub const QUOTA_ENV: &str = "ISHTAR_PROJECT_QUOTA_BYTES";

/// The quota exceeded by an attempted write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuotaExceeded {
    pub limit_bytes: u64,
    pub used_bytes: i64,
    pub incoming_bytes: u64,
}

/// Parse the configured quota, falling back to the default when the
/// variable is unset, unparsable, or zero-valued garbage (`0` is a
/// legitimate "nothing fits" limit only when set explicitly as a
/// positive parse from a non-empty string — `"0"` parses to 0 and is
/// honored, so tests and operators can pin a project shut).
pub fn quota_bytes_from_env() -> u64 {
    quota_bytes_from(std::env::var(QUOTA_ENV).ok().as_deref())
}

/// Pure parsing core for [`quota_bytes_from_env`].
pub fn quota_bytes_from(raw: Option<&str>) -> u64 {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => value.parse::<u64>().unwrap_or(DEFAULT_PROJECT_QUOTA_BYTES),
        None => DEFAULT_PROJECT_QUOTA_BYTES,
    }
}

/// Reject when `used + incoming` would exceed `limit`.
pub fn check_quota(
    used_bytes: i64,
    incoming_bytes: u64,
    limit_bytes: u64,
) -> Result<(), QuotaExceeded> {
    let used = u64::try_from(used_bytes).unwrap_or(0);
    if used.saturating_add(incoming_bytes) > limit_bytes {
        return Err(QuotaExceeded {
            limit_bytes,
            used_bytes,
            incoming_bytes,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_five_gib() {
        assert_eq!(quota_bytes_from(None), DEFAULT_PROJECT_QUOTA_BYTES);
        assert_eq!(quota_bytes_from(Some("")), DEFAULT_PROJECT_QUOTA_BYTES);
        assert_eq!(
            quota_bytes_from(Some("garbage")),
            DEFAULT_PROJECT_QUOTA_BYTES
        );
        assert_eq!(quota_bytes_from(Some(" 1024 ")), 1024);
        assert_eq!(quota_bytes_from(Some("0")), 0);
    }

    #[test]
    fn check_rejects_only_beyond_the_limit() {
        assert!(check_quota(90, 10, 100).is_ok());
        assert!(check_quota(90, 11, 100).is_err());
        assert!(check_quota(0, 0, 0).is_ok());
        assert!(check_quota(0, 1, 0).is_err());
        assert!(check_quota(-5, 1, 100).is_ok());
    }
}
