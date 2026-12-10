//! ISHTAR encrypted credentials and connections (EXT-05).
//!
//! - [`crypto`]: ChaCha20-Poly1305 AEAD with random 12-byte
//!   nonces, versioned [`KeyRing`] (env `ISHTAR_MASTER_KEY*` or OS
//!   keyring, fails closed — never a plaintext/generated fallback).
//! - [`secrets`]: [`SecretString`] / [`MasterKey`] values that
//!   never render (no Debug/Display/Serialize of contents,
//!   zeroized on drop) and the [`KeyringStore`] port.
//! - [`redact`]: recursive secret scrubbing for logs/events/API.
//! - [`audit`]: EXT-06 audit hash-chain verification primitives
//!   (canonical JSON + sha256 chain + payload scrubbing), re-exported
//!   from `ishtar_core::services::audit_chain`.
//! - [`connections`]: [`CredentialService`] (encrypt/decrypt only
//!   inside the service, secret + key rotation, retire check) and
//!   [`ConnectionService`] (scrubbed config, encrypted secret
//!   attachment, minimal authenticated HTTP health probe with the
//!   shared SSRF guard).
//!
//! Plaintext secrets are never returned to clients, events, logs,
//! prompts, or generated UI; API views expose `secret_configured`
//! only.

pub mod audit;
pub mod connections;
pub mod crypto;
pub mod redact;
pub mod secrets;

pub use connections::{
    ConnectionError, ConnectionPatch, ConnectionService, ConnectionTester, CredentialMeta,
    CredentialService, NewConnectionInput, ReqwestConnectionTester, RetireOutcome,
};
pub use crypto::{
    CryptoError, EncryptedSecret, KeyRing, MASTER_KEY_ENV, MASTER_KEY_VERSION_ENV, MASTER_KEYS_ENV,
    encrypt_with_key,
};
pub use redact::{bound_scrub, redact_value, scrub_sentinels};
pub use secrets::{
    KEYRING_SERVICE, KEYRING_USER, KeyringStore, MasterKey, MemoryKeyringStore, OsKeyringStore,
    SecretString, decode_master_key,
};
