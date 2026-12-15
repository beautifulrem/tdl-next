mod snapshot;
mod store;
mod vault;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use tdl_core::Namespace;
use zeroize::{Zeroize, Zeroizing};

use crate::error::StorageError;

pub use store::SecretStore;
pub(crate) use store::{AccountScope, ExclusiveSecretGuard, PreviousAccountPayload};
pub(crate) use vault::{aead_open_chacha20, aead_seal_chacha20, derive_argon2_key, fill_random};

pub(super) const KEYRING_SERVICE: &str = "tdl-next";
pub(super) const VAULT_FILE_NAME: &str = "vault.enc";
pub(super) const VAULT_KEY_FILE_NAME: &str = "vault.key";
pub(super) const VAULT_LOCK_FILE_NAME: &str = "vault.lock";
pub(super) const VAULT_MAGIC: &[u8; 8] = b"TDLVLT01";
pub(super) const KDF_KEY_FILE_HKDF: u8 = 1;
pub(super) const KDF_ARGON2ID_PASSPHRASE: u8 = 2;
pub(super) const VAULT_HEADER_LEN: usize = 8 + 1 + 32 + 12;

static VAULT_LOCKS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

pub(super) fn global_vault_lock(canon_dir: &Path) -> Arc<Mutex<()>> {
    let map = VAULT_LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut guard = map.lock().unwrap_or_else(|p| p.into_inner());
    Arc::clone(
        guard
            .entry(canon_dir.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// Secret storage backend selection policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SecretBackendMode {
    /// Use OS keychain when available and not disabled by headless/sandbox env vars;
    /// otherwise fall back to `ChaCha20Poly1305` `0o600` encrypted vault.
    #[default]
    Auto,
    /// Force the local `ChaCha20Poly1305` `0o600` encrypted vault file.
    EncryptedFileOnly,
}

/// Determines whether startup can create credentials or replace a broken binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretStoreUse {
    /// Use existing accounts without writing a test item.
    Existing,
    /// Inspect all bindings without requiring access to the selected session.
    List,
    /// Check that a new account can be saved before starting authorization.
    Login,
    /// Open a destination for explicit recovery even if the old store is inaccessible.
    Recover,
}

/// Active backend used by [`SecretStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SecretBackendKind {
    OsKeyring,
    EncryptedFile,
}

/// Diagnostic status describing how [`SecretStore`] resolved its backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretBackendStatus {
    pub active_backend: SecretBackendKind,
    pub keyring_probe_ok: bool,
    pub reason: Option<String>,
}

/// Namespace-scoped secret credentials stored exclusively in [`SecretStore`].
///
/// Custom `Debug` redacts `app_hash`, `dc_auth_keys`, and `proxy_password`.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountCredentials {
    pub namespace: Namespace,
    pub user_id: Option<i64>,
    pub app_id: i32,
    pub app_hash: Zeroizing<String>,
    pub app_kind: String,
    pub dc_auth_keys: BTreeMap<i32, Zeroizing<[u8; 256]>>,
    pub proxy_password: Option<Zeroizing<String>>,
}

impl AccountCredentials {
    /// An app profile, proxy password or secondary DC key alone cannot
    /// authorize requests on the account's home data center.
    pub fn has_home_dc_key(&self, home_dc: i32) -> bool {
        self.dc_auth_keys.contains_key(&home_dc)
    }
}

impl fmt::Debug for AccountCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let dc_ids: Vec<i32> = self.dc_auth_keys.keys().copied().collect();
        f.debug_struct("AccountCredentials")
            .field("namespace", &self.namespace)
            .field("user_id", &self.user_id)
            .field("app_id", &self.app_id)
            .field("app_hash", &"[REDACTED]")
            .field("app_kind", &self.app_kind)
            .field("dc_auth_key_dcs", &dc_ids)
            .field(
                "proxy_password",
                &self.proxy_password.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Bearer token protecting local `tdl-serve` HTTP endpoints.
#[derive(Clone, PartialEq, Eq)]
pub struct ServeAuthToken(Zeroizing<String>);

impl ServeAuthToken {
    pub(super) fn from_zeroizing(raw: Zeroizing<String>) -> Result<Self, StorageError> {
        if raw.trim().is_empty() {
            return Err(StorageError::VaultCorrupted(
                "serve auth token must not be empty".to_string(),
            ));
        }
        Ok(Self(raw))
    }

    /// Generates a fresh 256-bit CSPRNG URL-safe bearer token.
    pub fn generate() -> Result<Self, StorageError> {
        let mut bytes = Zeroizing::new([0u8; 32]);
        fill_random(bytes.as_mut(), StorageError::SecretStoreUnavailable)?;
        Ok(Self(Zeroizing::new(URL_SAFE_NO_PAD.encode(*bytes))))
    }

    /// Returns the token slice.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for ServeAuthToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ServeAuthToken([REDACTED])")
    }
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct SecretString(String);

impl SecretString {
    pub(super) fn new(value: String) -> Self {
        Self(value)
    }

    pub(super) fn into_zeroizing(mut self) -> Zeroizing<String> {
        Zeroizing::new(std::mem::take(&mut self.0))
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct VaultPayload {
    pub(super) accounts: BTreeMap<String, AccountCredentialsDto>,
    pub(super) serve_tokens: BTreeMap<String, SecretString>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct AccountCredentialsDto {
    namespace: String,
    user_id: Option<i64>,
    app_id: i32,
    app_hash: String,
    app_kind: String,
    dc_auth_keys_b64: BTreeMap<i32, String>,
    proxy_password: Option<String>,
}

impl Drop for AccountCredentialsDto {
    fn drop(&mut self) {
        self.app_hash.zeroize();
        for v in self.dc_auth_keys_b64.values_mut() {
            v.zeroize();
        }
        if let Some(ref mut pw) = self.proxy_password {
            pw.zeroize();
        }
    }
}

impl AccountCredentialsDto {
    pub(super) fn from_domain(creds: &AccountCredentials) -> Self {
        let dc_auth_keys_b64 = encode_auth_keys_b64(&creds.dc_auth_keys);
        Self {
            namespace: creds.namespace.to_string(),
            user_id: creds.user_id,
            app_id: creds.app_id,
            app_hash: creds.app_hash.as_str().to_string(),
            app_kind: creds.app_kind.clone(),
            dc_auth_keys_b64,
            proxy_password: creds
                .proxy_password
                .as_ref()
                .map(|p| p.as_str().to_string()),
        }
    }

    pub(super) fn into_domain(mut self) -> Result<AccountCredentials, StorageError> {
        let namespace = Namespace::new(&self.namespace).map_err(|e| {
            StorageError::VaultCorrupted(format!(
                "corrupt account namespace '{}': {e}",
                self.namespace
            ))
        })?;
        let dc_auth_keys =
            decode_auth_keys_b64(&self.dc_auth_keys_b64, "", StorageError::VaultCorrupted)?;
        Ok(AccountCredentials {
            namespace,
            user_id: self.user_id,
            app_id: self.app_id,
            app_hash: Zeroizing::new(std::mem::take(&mut self.app_hash)),
            app_kind: std::mem::take(&mut self.app_kind),
            dc_auth_keys,
            proxy_password: self.proxy_password.take().map(Zeroizing::new),
        })
    }

    /// Returns `true` when this stored payload contained at least one DC `auth_key` that is
    /// missing or different in `next` (or if the stored payload cannot be decoded).
    pub(super) fn auth_keys_replaced_by(&self, next: &AccountCredentials) -> bool {
        if self.dc_auth_keys_b64.is_empty() {
            return false;
        }
        let Ok(prev_keys) =
            decode_auth_keys_b64(&self.dc_auth_keys_b64, "", StorageError::VaultCorrupted)
        else {
            return true;
        };
        prev_keys.iter().any(|(dc_id, prev_key)| {
            next.dc_auth_keys
                .get(dc_id)
                .is_none_or(|next_key| next_key.as_ref() != prev_key.as_ref())
        })
    }

    /// Returns `true` when this stored payload contained at least one decodable DC `auth_key`
    /// and every stored `(dc_id, key)` is still present and unchanged in `next`.
    pub(super) fn auth_keys_preserved_by(&self, next: &AccountCredentials) -> bool {
        if self.dc_auth_keys_b64.is_empty() {
            return false;
        }
        let Ok(prev_keys) =
            decode_auth_keys_b64(&self.dc_auth_keys_b64, "", StorageError::VaultCorrupted)
        else {
            return false;
        };
        prev_keys.iter().all(|(dc_id, prev_key)| {
            next.dc_auth_keys
                .get(dc_id)
                .is_some_and(|next_key| next_key.as_ref() == prev_key.as_ref())
        })
    }
}

/// Base64-encodes each DC's `auth_key`; whoever owns the result must zeroize it on drop.
pub(crate) fn encode_auth_keys_b64(
    keys: &BTreeMap<i32, Zeroizing<[u8; 256]>>,
) -> BTreeMap<i32, String> {
    keys.iter()
        .map(|(&dc_id, key)| (dc_id, STANDARD.encode(key.as_ref())))
        .collect()
}

/// Decodes base64 `auth_key`s, each of which must be exactly 256 bytes. A failure becomes
/// `err` of a message naming the DC followed by `context`.
pub(crate) fn decode_auth_keys_b64(
    keys_b64: &BTreeMap<i32, String>,
    context: &str,
    err: fn(String) -> StorageError,
) -> Result<BTreeMap<i32, Zeroizing<[u8; 256]>>, StorageError> {
    let mut keys = BTreeMap::new();
    for (&dc_id, b64) in keys_b64 {
        if dc_id <= 0 {
            return Err(err(format!(
                "invalid non-positive DC id {dc_id} for auth_key{context}"
            )));
        }
        let decoded = Zeroizing::new(STANDARD.decode(b64).map_err(|e| {
            err(format!(
                "invalid base64 auth_key for DC {dc_id}{context}: {e}"
            ))
        })?);
        if decoded.len() != 256 {
            return Err(err(format!(
                "auth_key for DC {dc_id}{context} has length {} (expected 256)",
                decoded.len()
            )));
        }
        let mut key = Zeroizing::new([0u8; 256]);
        key.copy_from_slice(&decoded);
        keys.insert(dc_id, key);
    }
    Ok(keys)
}

pub(crate) async fn run_secret_blocking<F, T>(f: F) -> Result<T, StorageError>
where
    F: FnOnce() -> Result<T, StorageError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| StorageError::Io(format!("secret task panicked: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_account_dto_namespace_returns_vault_corrupted() {
        let dto = AccountCredentialsDto {
            namespace: "../bad".to_string(),
            user_id: Some(1),
            app_id: 2040,
            app_hash: "b18441a1ff607e10a989891a5462e627".to_string(),
            app_kind: "desktop".to_string(),
            dc_auth_keys_b64: BTreeMap::new(),
            proxy_password: None,
        };
        let err = dto
            .into_domain()
            .expect_err("invalid stored namespace must fail");
        assert!(
            matches!(err, StorageError::VaultCorrupted(_)),
            "expected VaultCorrupted, got {err:?}"
        );
    }
}
