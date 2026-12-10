//! Secret values and master-key material (EXT-05).
//!
//! [`SecretString`] is the only plaintext carrier: it has no
//! `Debug`/`Display`/`Serialize` rendering of its contents (Debug
//! prints a fixed redaction), zeroizes on drop, and exposes its
//! contents only via [`SecretString::expose`] inside the adapter
//! that needs the value. [`MasterKey`] likewise never renders.
//!
//! Master keys decode from base64 (standard or URL-safe, padded or
//! not), 64-char hex, or a raw exactly-32-byte string. Decoding
//! errors are fixed strings — key material is never echoed.

use std::collections::HashMap;
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use zeroize::Zeroizing;

use crate::crypto::CryptoError;

/// OS keyring service name for the ISHTAR master key.
pub const KEYRING_SERVICE: &str = "ishtar";
/// OS keyring account name for the ISHTAR master key.
pub const KEYRING_USER: &str = "master-key";

/// A plaintext secret held only in memory. Never log, render, or
/// serialize this type; hand [`Self::expose`] only to the adapter
/// performing the authenticated call.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    /// Adapter-only access to the plaintext.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self::new(value.to_owned())
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&String> for SecretString {
    fn from(value: &String) -> Self {
        Self::new(value.clone())
    }
}

/// A 32-byte ChaCha20-Poly1305 master key. Never renders.
#[derive(Clone, PartialEq, Eq)]
pub struct MasterKey(Zeroizing<[u8; 32]>);

impl MasterKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// Decode base64 (standard/URL-safe), hex (64 chars), or a raw
    /// exactly-32-byte value. Errors never echo the input.
    pub fn decode(value: &str) -> Result<Self, CryptoError> {
        decode_master_key(value)
    }

    pub fn len(&self) -> usize {
        32
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    pub(crate) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MasterKey(<redacted>)")
    }
}

/// Decode a master key from base64 (standard or URL-safe, padded or
/// unpadded), 64-char hex, or raw exactly-32 bytes. Anything else
/// fails closed with a fixed error (never echoes the input).
pub fn decode_master_key(value: &str) -> Result<MasterKey, CryptoError> {
    let trimmed = value.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut bytes = [0u8; 32];
        for (index, pair) in trimmed.as_bytes().chunks(2).enumerate() {
            let text = std::str::from_utf8(pair).map_err(|_| CryptoError::InvalidKey)?;
            bytes[index] = u8::from_str_radix(text, 16).map_err(|_| CryptoError::InvalidKey)?;
        }
        return Ok(MasterKey::from_bytes(bytes));
    }
    for engine_decode in [
        STANDARD.decode(trimmed),
        URL_SAFE_NO_PAD.decode(trimmed),
        URL_SAFE.decode(trimmed),
    ] {
        if let Ok(decoded) = engine_decode
            && decoded.len() == 32
        {
            let mut bytes = [0u8; 32];
            bytes.copy_from_slice(&decoded);
            return Ok(MasterKey::from_bytes(bytes));
        }
    }
    let raw = trimmed.as_bytes();
    if raw.len() == 32 {
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(raw);
        return Ok(MasterKey::from_bytes(bytes));
    }
    Err(CryptoError::InvalidKey)
}

/// OS-keyring access for master-key material. Implementations must
/// never log values; failures surface as [`CryptoError`] with fixed
/// messages and fail closed (no invented fallback key).
pub trait KeyringStore: Send + Sync {
    fn get(&self, service: &str, user: &str) -> Result<Option<String>, CryptoError>;
    fn set(&self, service: &str, user: &str, value: &str) -> Result<(), CryptoError>;
}

/// Production store backed by the OS keyring (`keyring` crate):
/// service `ishtar`, user `master-key` (see [`KEYRING_SERVICE`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct OsKeyringStore;

impl KeyringStore for OsKeyringStore {
    fn get(&self, service: &str, user: &str) -> Result<Option<String>, CryptoError> {
        let entry =
            keyring::Entry::new(service, user).map_err(|_| CryptoError::KeyringUnavailable)?;
        match entry.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(CryptoError::KeyringUnavailable),
        }
    }

    fn set(&self, service: &str, user: &str, value: &str) -> Result<(), CryptoError> {
        let entry =
            keyring::Entry::new(service, user).map_err(|_| CryptoError::KeyringUnavailable)?;
        entry
            .set_password(value)
            .map_err(|_| CryptoError::KeyringUnavailable)
    }
}

/// In-memory store for tests and adapters that injection-test the
/// keyring path without touching the real OS keyring.
#[derive(Default)]
pub struct MemoryKeyringStore {
    entries: Mutex<HashMap<(String, String), String>>,
}

impl KeyringStore for MemoryKeyringStore {
    fn get(&self, service: &str, user: &str) -> Result<Option<String>, CryptoError> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .get(&(service.to_owned(), user.to_owned()))
            .cloned())
    }

    fn set(&self, service: &str, user: &str, value: &str) -> Result<(), CryptoError> {
        self.entries
            .lock()
            .unwrap()
            .insert((service.to_owned(), user.to_owned()), value.to_owned());
        Ok(())
    }
}
