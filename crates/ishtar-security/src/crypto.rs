//! ChaCha20-Poly1305 credential encryption (EXT-05).
//!
//! Every encryption draws a fresh random 12-byte nonce (never
//! reused); decryption verifies the Poly1305 tag, so wrong-key,
//! tampered, truncated, or mis-versioned inputs all fail closed
//! with fixed errors. There is no plaintext fallback anywhere.
//!
//! Key loading ([`KeyRing::from_sources`]): the current key comes
//! from `ISHTAR_MASTER_KEY` (version `ISHTAR_MASTER_KEY_VERSION`,
//! default 1), earlier keys from the optional `ISHTAR_MASTER_KEYS`
//! JSON map (`{"1": "<key>", …}`) for the rotation migration
//! window, and — only when the env key is absent — from the OS
//! keyring (service `ishtar`, user `master-key`). If nothing
//! supplies a current key, loading fails closed.

use std::collections::BTreeMap;

use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::generic_array::GenericArray;
use chacha20poly1305::aead::generic_array::typenum::U12;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};

/// The 12-byte ChaCha20-Poly1305 nonce type.
type Nonce12 = GenericArray<u8, U12>;
use serde_json::Value;

use crate::secrets::{
    KEYRING_SERVICE, KEYRING_USER, KeyringStore, MasterKey, SecretString, decode_master_key,
};

/// Environment variable holding the current master key.
pub const MASTER_KEY_ENV: &str = "ISHTAR_MASTER_KEY";
/// Environment variable holding the current key version (default 1).
pub const MASTER_KEY_VERSION_ENV: &str = "ISHTAR_MASTER_KEY_VERSION";
/// Environment variable holding earlier keys as a JSON version map.
pub const MASTER_KEYS_ENV: &str = "ISHTAR_MASTER_KEYS";

/// Failures from key loading / encryption / decryption. Messages
/// are fixed strings: no key material, ciphertext, or plaintext
/// ever rides along.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum CryptoError {
    #[error("invalid master key")]
    InvalidKey,
    #[error("master key unavailable")]
    MasterKeyUnavailable,
    #[error("keyring unavailable")]
    KeyringUnavailable,
    #[error("invalid key version")]
    InvalidVersion,
    #[error("unknown key version")]
    UnknownKeyVersion,
    #[error("invalid nonce")]
    InvalidNonce,
    #[error("encryption failed")]
    EncryptFailed,
    #[error("decryption failed")]
    DecryptFailed,
    #[error("random source failed")]
    RandomFailed,
}

impl CryptoError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidKey => "invalid_master_key",
            Self::MasterKeyUnavailable => "master_key_unavailable",
            Self::KeyringUnavailable => "keyring_unavailable",
            Self::InvalidVersion => "invalid_key_version",
            Self::UnknownKeyVersion => "unknown_key_version",
            Self::InvalidNonce => "invalid_nonce",
            Self::EncryptFailed => "encrypt_failed",
            Self::DecryptFailed => "decrypt_failed",
            Self::RandomFailed => "random_failed",
        }
    }
}

/// One encrypted secret: AEAD ciphertext + 12-byte random nonce +
/// key version. Server-side only; `Debug` is redacted and there is
/// no serialization of the contents.
#[derive(Clone, PartialEq, Eq)]
pub struct EncryptedSecret {
    pub ciphertext: Vec<u8>,
    pub nonce: Vec<u8>,
    pub key_version: i32,
}

impl std::fmt::Debug for EncryptedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptedSecret")
            .field("ciphertext", &"<redacted>")
            .field("nonce", &"<redacted>")
            .field("key_version", &self.key_version)
            .finish()
    }
}

/// Encrypt `secret` under an explicit key/version (used by key
/// rotation, where the target key is not yet the ring's current).
pub fn encrypt_with_key(
    key: &MasterKey,
    key_version: i32,
    secret: &SecretString,
) -> Result<EncryptedSecret, CryptoError> {
    if key_version < 1 {
        return Err(CryptoError::InvalidVersion);
    }
    let cipher =
        ChaCha20Poly1305::new_from_slice(key.bytes()).map_err(|_| CryptoError::InvalidKey)?;
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| CryptoError::RandomFailed)?;
    let ciphertext = cipher
        .encrypt(
            Nonce12::from_slice(&nonce),
            Payload {
                msg: secret.expose().as_bytes(),
                aad: &[],
            },
        )
        .map_err(|_| CryptoError::EncryptFailed)?;
    Ok(EncryptedSecret {
        ciphertext,
        nonce: nonce.to_vec(),
        key_version,
    })
}

/// A versioned set of master keys: the current version encrypts,
/// every retained version decrypts (rotation migration window).
#[derive(Clone)]
pub struct KeyRing {
    current_version: i32,
    keys: BTreeMap<i32, MasterKey>,
}

impl std::fmt::Debug for KeyRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyRing")
            .field("current_version", &self.current_version)
            .field("versions", &self.keys.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl KeyRing {
    /// Build a ring; the current version must exist and be >= 1.
    pub fn new(current_version: i32, keys: BTreeMap<i32, MasterKey>) -> Result<Self, CryptoError> {
        if current_version < 1 || !keys.contains_key(&current_version) {
            return Err(CryptoError::InvalidVersion);
        }
        Ok(Self {
            current_version,
            keys,
        })
    }

    /// A single-key ring (the common configuration).
    pub fn single(key: MasterKey, version: i32) -> Result<Self, CryptoError> {
        Self::new(version, BTreeMap::from([(version, key)]))
    }

    pub fn current_version(&self) -> i32 {
        self.current_version
    }

    /// Whether `version` can decrypt (retained migration window).
    pub fn has_version(&self, version: i32) -> bool {
        self.keys.contains_key(&version)
    }

    /// Add (or replace) a key version without changing current.
    pub fn add_key(&mut self, version: i32, key: MasterKey) {
        if version >= 1 {
            self.keys.insert(version, key);
        }
    }

    /// Make `version` current after its key was added (rotation).
    pub fn activate(&mut self, version: i32) {
        if version >= 1 && self.keys.contains_key(&version) {
            self.current_version = version;
        }
    }

    /// Build a ring from environment lookups plus a keyring store.
    ///
    /// `ISHTAR_MASTER_KEYS` (JSON `{"<version>": "<key>"}`) supplies
    /// retained versions; `ISHTAR_MASTER_KEY` supplies the current
    /// key at `ISHTAR_MASTER_KEY_VERSION` (default 1). Only when
    /// neither supplies the current key is the OS keyring consulted
    /// (service `ishtar`, user `master-key`); if it has nothing,
    /// loading fails closed with `master_key_unavailable`.
    pub fn from_sources<E>(env: E, keyring: &dyn KeyringStore) -> Result<Self, CryptoError>
    where
        E: Fn(&str) -> Option<String>,
    {
        let current_version = match env(MASTER_KEY_VERSION_ENV) {
            Some(raw) if !raw.trim().is_empty() => raw
                .trim()
                .parse::<i32>()
                .ok()
                .filter(|v| *v >= 1)
                .ok_or(CryptoError::InvalidVersion)?,
            _ => 1,
        };
        let mut keys: BTreeMap<i32, MasterKey> = BTreeMap::new();
        if let Some(raw) = env(MASTER_KEYS_ENV)
            && !raw.trim().is_empty()
        {
            let parsed: Value = serde_json::from_str(&raw).map_err(|_| CryptoError::InvalidKey)?;
            let object = parsed.as_object().ok_or(CryptoError::InvalidKey)?;
            for (version_text, material) in object {
                let version: i32 = version_text
                    .parse()
                    .ok()
                    .filter(|v| *v >= 1)
                    .ok_or(CryptoError::InvalidKey)?;
                let material = material.as_str().ok_or(CryptoError::InvalidKey)?;
                keys.insert(version, decode_master_key(material)?);
            }
        }
        let current_material = env(MASTER_KEY_ENV).filter(|v| !v.trim().is_empty());
        if let Some(material) = current_material {
            keys.insert(current_version, decode_master_key(&material)?);
        } else if let std::collections::btree_map::Entry::Vacant(entry) =
            keys.entry(current_version)
        {
            // Last resort: the OS keyring. Absence fails closed.
            let stored = keyring.get(KEYRING_SERVICE, KEYRING_USER)?;
            let material = stored
                .filter(|v| !v.trim().is_empty())
                .ok_or(CryptoError::MasterKeyUnavailable)?;
            entry.insert(decode_master_key(&material)?);
        }
        Self::new(current_version, keys)
    }

    /// Load from the process environment + OS keyring.
    pub fn from_env() -> Result<Self, CryptoError> {
        Self::from_env_or_keyring(&crate::secrets::OsKeyringStore)
    }

    /// Load from the process environment, falling back to the given
    /// keyring store for the current key when env has none.
    pub fn from_env_or_keyring(keyring: &dyn KeyringStore) -> Result<Self, CryptoError> {
        Self::from_sources(|name| std::env::var(name).ok(), keyring)
    }

    /// Encrypt under the current key/version with a fresh nonce.
    pub fn encrypt(&self, secret: &SecretString) -> Result<EncryptedSecret, CryptoError> {
        let key = self
            .keys
            .get(&self.current_version)
            .ok_or(CryptoError::UnknownKeyVersion)?;
        encrypt_with_key(key, self.current_version, secret)
    }

    /// Decrypt one [`EncryptedSecret`] with its recorded version.
    pub fn decrypt(&self, encrypted: &EncryptedSecret) -> Result<SecretString, CryptoError> {
        self.decrypt_parts(
            &encrypted.ciphertext,
            &encrypted.nonce,
            encrypted.key_version,
        )
    }

    /// Decrypt raw parts (repository rows). Any mismatch — unknown
    /// version, bad nonce length, wrong key, tampered or truncated
    /// ciphertext — fails closed.
    pub fn decrypt_parts(
        &self,
        ciphertext: &[u8],
        nonce: &[u8],
        key_version: i32,
    ) -> Result<SecretString, CryptoError> {
        let key = self
            .keys
            .get(&key_version)
            .ok_or(CryptoError::UnknownKeyVersion)?;
        if nonce.len() != 12 {
            return Err(CryptoError::InvalidNonce);
        }
        let cipher =
            ChaCha20Poly1305::new_from_slice(key.bytes()).map_err(|_| CryptoError::InvalidKey)?;
        let plaintext = cipher
            .decrypt(
                Nonce12::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad: &[],
                },
            )
            .map_err(|_| CryptoError::DecryptFailed)?;
        let text = String::from_utf8(plaintext).map_err(|_| CryptoError::DecryptFailed)?;
        Ok(SecretString::new(text))
    }
}
