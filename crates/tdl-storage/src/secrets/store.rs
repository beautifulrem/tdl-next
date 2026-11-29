use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tdl_core::Namespace;
use zeroize::Zeroizing;

use super::vault::{compute_dir_hash16, resolve_backend, vault_path_exists_or_symlink};
use super::{
    AccountCredentials, AccountCredentialsDto, KEYRING_SERVICE, SecretBackendKind,
    SecretBackendMode, SecretBackendStatus, ServeAuthToken, VAULT_FILE_NAME, VAULT_KEY_FILE_NAME,
    VAULT_LOCK_FILE_NAME, global_vault_lock,
};
use crate::error::StorageError;
use crate::fs_sec::{ensure_secure_dir, open_secure_rw, verify_strict_existing_file};

struct VaultFileLock(File);

impl Drop for VaultFileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Namespace-scoped secret store backed by OS keychain (`keyring 4.2` `v1`) with an explicit
/// `ChaCha20Poly1305` `0o600`/`0o700` encrypted vault fallback for headless/sandboxed environments.
#[derive(Clone)]
pub struct SecretStore {
    pub(super) canon_dir: PathBuf,
    pub(super) dir_hash16: String,
    pub(super) vault_path: PathBuf,
    pub(super) vault_key_path: PathBuf,
    pub(super) vault_lock_path: PathBuf,
    pub(super) lock: Arc<Mutex<()>>,
    pub(super) status: SecretBackendStatus,
}

impl fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretStore")
            .field("canon_dir", &self.canon_dir)
            .field("dir_hash16", &self.dir_hash16)
            .field("status", &self.status)
            .finish()
    }
}

impl SecretStore {
    /// Opens a [`SecretStore`] scoped to `data_dir` with `SecretBackendMode::Auto`.
    pub fn open_auto(data_dir: &Path) -> Result<Self, StorageError> {
        Self::open(data_dir, SecretBackendMode::Auto)
    }

    /// Opens a [`SecretStore`] scoped to `data_dir` using the specified backend mode.
    pub fn open(data_dir: &Path, mode: SecretBackendMode) -> Result<Self, StorageError> {
        ensure_secure_dir(data_dir)?;
        let canon_dir = std::fs::canonicalize(data_dir)?;
        let dir_hash16 = compute_dir_hash16(&canon_dir);
        let vault_path = canon_dir.join(VAULT_FILE_NAME);
        let vault_key_path = canon_dir.join(VAULT_KEY_FILE_NAME);
        let vault_lock_path = canon_dir.join(VAULT_LOCK_FILE_NAME);
        let lock = global_vault_lock(&canon_dir);

        let status = resolve_backend(mode, &vault_path)?;

        if status.active_backend == SecretBackendKind::EncryptedFile {
            let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            if vault_path_exists_or_symlink(&vault_path)? {
                verify_strict_existing_file(&vault_path)?;
            }
            if vault_path_exists_or_symlink(&vault_key_path)? {
                verify_strict_existing_file(&vault_key_path)?;
            }
            if vault_path_exists_or_symlink(&vault_lock_path)? {
                verify_strict_existing_file(&vault_lock_path)?;
            }
        }

        Ok(Self {
            canon_dir,
            dir_hash16,
            vault_path,
            vault_key_path,
            vault_lock_path,
            lock,
            status,
        })
    }

    fn lock_file_exclusive(&self) -> Result<VaultFileLock, StorageError> {
        let file = open_secure_rw(&self.vault_lock_path)?;
        file.lock()?;
        Ok(VaultFileLock(file))
    }

    fn lock_file_shared(&self) -> Result<VaultFileLock, StorageError> {
        let file = open_secure_rw(&self.vault_lock_path)?;
        file.lock_shared()?;
        Ok(VaultFileLock(file))
    }

    /// Returns diagnostic backend selection status for `doctor --json` and telemetry.
    pub fn status(&self) -> &SecretBackendStatus {
        &self.status
    }

    /// Returns the non-secret reference identifier recorded in SQLite `namespaces.secret_ref`.
    pub fn secret_ref_for(&self, namespace: &Namespace) -> String {
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                format!("keyring:{}:{}", self.dir_hash16, namespace)
            }
            SecretBackendKind::EncryptedFile => {
                format!("vault:{}:{}", self.dir_hash16, namespace)
            }
        }
    }

    /// Stores or updates [`AccountCredentials`] for `creds.namespace`.
    pub fn store_account(&self, creds: &AccountCredentials) -> Result<(), StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.store_account_locked(creds)
    }

    /// Atomically snapshots any previous [`AccountCredentials`] for `creds.namespace` and stores
    /// the replacement credentials in a single serialized critical section.
    pub(crate) fn store_account_returning_previous(
        &self,
        creds: &AccountCredentials,
    ) -> Result<Option<AccountCredentials>, StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let dto = AccountCredentialsDto::from_domain(creds);
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let _flock = self.lock_file_exclusive()?;
                let prev = match self.load_account_locked(&creds.namespace) {
                    Ok(c) => Some(c),
                    Err(StorageError::SecretNotFound(_)) => None,
                    Err(e) => return Err(e),
                };
                let json = Zeroizing::new(
                    serde_json::to_vec(&dto)
                        .map_err(|e| StorageError::VaultCorrupted(e.to_string()))?,
                );
                let user = self.keyring_user("account", creds.namespace.as_str());
                let entry = keyring::Entry::new(KEYRING_SERVICE, &user)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
                entry
                    .set_secret(&json)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
                self.keyring_index_add(creds.namespace.as_str())?;
                Ok(prev)
            }
            SecretBackendKind::EncryptedFile => {
                let _flock = self.lock_file_exclusive()?;
                let mut vault = self.read_or_init_vault()?;
                let prev = vault
                    .accounts
                    .get(creds.namespace.as_str())
                    .cloned()
                    .map(AccountCredentialsDto::into_domain)
                    .transpose()?;
                vault
                    .accounts
                    .insert(creds.namespace.as_str().to_string(), dto);
                self.write_vault(&vault)?;
                Ok(prev)
            }
        }
    }

    pub(crate) fn restore_account(
        &self,
        namespace: &Namespace,
        prev: Option<AccountCredentials>,
    ) -> Result<(), StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        match prev {
            Some(c) => self.store_account_locked(&c),
            None => self.delete_account_locked(namespace),
        }
    }

    fn store_account_locked(&self, creds: &AccountCredentials) -> Result<(), StorageError> {
        let dto = AccountCredentialsDto::from_domain(creds);
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let _flock = self.lock_file_exclusive()?;
                let json = Zeroizing::new(
                    serde_json::to_vec(&dto)
                        .map_err(|e| StorageError::VaultCorrupted(e.to_string()))?,
                );
                let user = self.keyring_user("account", creds.namespace.as_str());
                let entry = keyring::Entry::new(KEYRING_SERVICE, &user)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
                entry
                    .set_secret(&json)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
                self.keyring_index_add(creds.namespace.as_str())?;
                Ok(())
            }
            SecretBackendKind::EncryptedFile => {
                let _flock = self.lock_file_exclusive()?;
                let mut vault = self.read_or_init_vault()?;
                vault
                    .accounts
                    .insert(creds.namespace.as_str().to_string(), dto);
                self.write_vault(&vault)
            }
        }
    }

    /// Loads [`AccountCredentials`] for `namespace`.
    pub fn load_account(&self, namespace: &Namespace) -> Result<AccountCredentials, StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.load_account_locked(namespace)
    }

    fn load_account_locked(
        &self,
        namespace: &Namespace,
    ) -> Result<AccountCredentials, StorageError> {
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let user = self.keyring_user("account", namespace.as_str());
                let entry = keyring::Entry::new(KEYRING_SERVICE, &user)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
                match entry.get_secret() {
                    Ok(bytes) => {
                        let bytes = Zeroizing::new(bytes);
                        let dto: AccountCredentialsDto = serde_json::from_slice(&bytes)
                            .map_err(|e| StorageError::VaultCorrupted(e.to_string()))?;
                        dto.into_domain()
                    }
                    Err(keyring::Error::NoEntry) => {
                        Err(StorageError::SecretNotFound(namespace.to_string()))
                    }
                    Err(e) => Err(StorageError::SecretStoreUnavailable(e.to_string())),
                }
            }
            SecretBackendKind::EncryptedFile => {
                let _flock = self.lock_file_shared()?;
                let vault = self.read_existing_vault_or_not_found(namespace)?;
                let dto = vault
                    .accounts
                    .get(namespace.as_str())
                    .ok_or_else(|| StorageError::SecretNotFound(namespace.to_string()))?;
                dto.clone().into_domain()
            }
        }
    }

    /// Deletes [`AccountCredentials`] for `namespace`.
    pub fn delete_account(&self, namespace: &Namespace) -> Result<(), StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.delete_account_locked(namespace)
    }

    pub(crate) fn delete_account_returning_previous(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<AccountCredentials>, StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let _flock = self.lock_file_exclusive()?;
                let prev = match self.load_account_locked(namespace) {
                    Ok(c) => Some(c),
                    Err(StorageError::SecretNotFound(_)) => None,
                    Err(e) => return Err(e),
                };
                let user = self.keyring_user("account", namespace.as_str());
                let entry = keyring::Entry::new(KEYRING_SERVICE, &user)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
                match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => {}
                    Err(e) => return Err(StorageError::SecretStoreUnavailable(e.to_string())),
                }
                self.keyring_index_remove(namespace.as_str())?;
                Ok(prev)
            }
            SecretBackendKind::EncryptedFile => {
                let _flock = self.lock_file_exclusive()?;
                if !vault_path_exists_or_symlink(&self.vault_path)? {
                    return Ok(None);
                }
                let mut vault = self.read_or_init_vault()?;
                let prev = vault
                    .accounts
                    .remove(namespace.as_str())
                    .map(AccountCredentialsDto::into_domain)
                    .transpose()?;
                if prev.is_some() {
                    self.write_vault(&vault)?;
                }
                Ok(prev)
            }
        }
    }

    fn delete_account_locked(&self, namespace: &Namespace) -> Result<(), StorageError> {
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let _flock = self.lock_file_exclusive()?;
                let user = self.keyring_user("account", namespace.as_str());
                let entry = keyring::Entry::new(KEYRING_SERVICE, &user)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
                match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => {}
                    Err(e) => return Err(StorageError::SecretStoreUnavailable(e.to_string())),
                }
                self.keyring_index_remove(namespace.as_str())?;
                Ok(())
            }
            SecretBackendKind::EncryptedFile => {
                let _flock = self.lock_file_exclusive()?;
                if !vault_path_exists_or_symlink(&self.vault_path)? {
                    return Ok(());
                }
                let mut vault = self.read_or_init_vault()?;
                vault.accounts.remove(namespace.as_str());
                self.write_vault(&vault)
            }
        }
    }

    /// Lists all namespaces that currently have stored account credentials.
    pub fn list_account_namespaces(&self) -> Result<Vec<Namespace>, StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let _flock = self.lock_file_shared()?;
                let list = self.keyring_index_list()?;
                let mut out = Vec::with_capacity(list.len());
                for item in list {
                    out.push(Namespace::new(&item)?);
                }
                Ok(out)
            }
            SecretBackendKind::EncryptedFile => {
                let _flock = self.lock_file_shared()?;
                if !vault_path_exists_or_symlink(&self.vault_path)? {
                    return Ok(Vec::new());
                }
                let vault = self.read_or_init_vault()?;
                let mut out = Vec::with_capacity(vault.accounts.len());
                for key in vault.accounts.keys() {
                    out.push(Namespace::new(key)?);
                }
                Ok(out)
            }
        }
    }

    /// Stores a `tdl-serve` bearer token scoped to `namespace`.
    pub fn store_serve_token(
        &self,
        namespace: &Namespace,
        token: &ServeAuthToken,
    ) -> Result<(), StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let user = self.keyring_user("serve_token", namespace.as_str());
                let entry = keyring::Entry::new(KEYRING_SERVICE, &user)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
                entry
                    .set_password(token.as_str())
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))
            }
            SecretBackendKind::EncryptedFile => {
                let _flock = self.lock_file_exclusive()?;
                let mut vault = self.read_or_init_vault()?;
                vault
                    .serve_tokens
                    .insert(namespace.as_str().to_string(), token.as_str().to_string());
                self.write_vault(&vault)
            }
        }
    }

    /// Loads a `tdl-serve` bearer token scoped to `namespace`.
    pub fn load_serve_token(&self, namespace: &Namespace) -> Result<ServeAuthToken, StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let user = self.keyring_user("serve_token", namespace.as_str());
                let entry = keyring::Entry::new(KEYRING_SERVICE, &user)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
                match entry.get_password() {
                    Ok(pw) => ServeAuthToken::new(pw),
                    Err(keyring::Error::NoEntry) => {
                        Err(StorageError::SecretNotFound(namespace.to_string()))
                    }
                    Err(e) => Err(StorageError::SecretStoreUnavailable(e.to_string())),
                }
            }
            SecretBackendKind::EncryptedFile => {
                let _flock = self.lock_file_shared()?;
                let vault = self.read_existing_vault_or_not_found(namespace)?;
                let raw = vault
                    .serve_tokens
                    .get(namespace.as_str())
                    .ok_or_else(|| StorageError::SecretNotFound(namespace.to_string()))?;
                ServeAuthToken::new(raw.clone())
            }
        }
    }

    /// Deletes a `tdl-serve` bearer token scoped to `namespace`.
    pub fn delete_serve_token(&self, namespace: &Namespace) -> Result<(), StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.delete_serve_token_locked(namespace)
    }

    fn delete_serve_token_locked(&self, namespace: &Namespace) -> Result<(), StorageError> {
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let user = self.keyring_user("serve_token", namespace.as_str());
                let entry = keyring::Entry::new(KEYRING_SERVICE, &user)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
                match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                    Err(e) => Err(StorageError::SecretStoreUnavailable(e.to_string())),
                }
            }
            SecretBackendKind::EncryptedFile => {
                let _flock = self.lock_file_exclusive()?;
                if !vault_path_exists_or_symlink(&self.vault_path)? {
                    return Ok(());
                }
                let mut vault = self.read_or_init_vault()?;
                vault.serve_tokens.remove(namespace.as_str());
                self.write_vault(&vault)
            }
        }
    }

    /// Purges both account credentials and serve auth tokens for `namespace`.
    pub fn purge_namespace(&self, namespace: &Namespace) -> Result<(), StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                self.delete_account_locked(namespace)?;
                self.delete_serve_token_locked(namespace)?;
                Ok(())
            }
            SecretBackendKind::EncryptedFile => {
                let _flock = self.lock_file_exclusive()?;
                if !vault_path_exists_or_symlink(&self.vault_path)? {
                    return Ok(());
                }
                let mut vault = self.read_or_init_vault()?;
                vault.accounts.remove(namespace.as_str());
                vault.serve_tokens.remove(namespace.as_str());
                self.write_vault(&vault)
            }
        }
    }

    fn keyring_user(&self, kind: &str, ns: &str) -> String {
        format!("{kind}:{ns}:{}", self.dir_hash16)
    }

    fn keyring_index_list(&self) -> Result<Vec<String>, StorageError> {
        let user = format!("index:{}", self.dir_hash16);
        let entry = keyring::Entry::new(KEYRING_SERVICE, &user)
            .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
        match entry.get_password() {
            Ok(json) => serde_json::from_str(&json)
                .map_err(|e| StorageError::VaultCorrupted(format!("corrupt keyring index: {e}"))),
            Err(keyring::Error::NoEntry) => Ok(Vec::new()),
            Err(e) => Err(StorageError::SecretStoreUnavailable(e.to_string())),
        }
    }

    fn keyring_index_add(&self, ns: &str) -> Result<(), StorageError> {
        let mut list = self.keyring_index_list()?;
        if !list.iter().any(|x| x == ns) {
            list.push(ns.to_string());
            list.sort();
            let user = format!("index:{}", self.dir_hash16);
            let entry = keyring::Entry::new(KEYRING_SERVICE, &user)
                .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
            let json = serde_json::to_string(&list)
                .map_err(|e| StorageError::VaultCorrupted(e.to_string()))?;
            entry
                .set_password(&json)
                .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
        }
        Ok(())
    }

    fn keyring_index_remove(&self, ns: &str) -> Result<(), StorageError> {
        let mut list = self.keyring_index_list()?;
        let orig_len = list.len();
        list.retain(|x| x != ns);
        if list.len() != orig_len {
            let user = format!("index:{}", self.dir_hash16);
            let entry = keyring::Entry::new(KEYRING_SERVICE, &user)
                .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
            if list.is_empty() {
                match entry.delete_credential() {
                    Ok(()) | Err(keyring::Error::NoEntry) => {}
                    Err(e) => return Err(StorageError::SecretStoreUnavailable(e.to_string())),
                }
            } else {
                let json = serde_json::to_string(&list)
                    .map_err(|e| StorageError::VaultCorrupted(e.to_string()))?;
                entry
                    .set_password(&json)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
            }
        }
        Ok(())
    }
}
