use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tdl_core::Namespace;
use zeroize::Zeroizing;

use super::vault::{compute_dir_hash16, resolve_backend};
use super::{
    AccountCredentials, AccountCredentialsDto, KEYRING_SERVICE, SecretBackendKind,
    SecretBackendMode, SecretBackendStatus, SecretString, ServeAuthToken, VAULT_FILE_NAME,
    VAULT_KEY_FILE_NAME, VAULT_LOCK_FILE_NAME, global_vault_lock,
};
use crate::error::StorageError;
use crate::fs_sec::{
    ensure_secure_dir, open_secure_rw, path_exists_non_symlink, verify_strict_existing_file,
};

struct VaultFileLock(File);

impl Drop for VaultFileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[derive(Default)]
pub(crate) struct PurgedNamespaceSecrets {
    account: Option<AccountCredentials>,
    serve_token: Option<ServeAuthToken>,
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
            for path in [&vault_path, &vault_key_path, &vault_lock_path] {
                if path_exists_non_symlink(path)? {
                    verify_strict_existing_file(path)?;
                }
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
        let _flock = self.lock_file_exclusive()?;
        self.store_account_inner(creds, false).map(|_| ())
    }

    /// Atomically snapshots any previous [`AccountCredentials`] for `creds.namespace` and stores
    /// the replacement credentials in a single serialized critical section.
    pub(crate) fn store_account_returning_previous(
        &self,
        creds: &AccountCredentials,
    ) -> Result<Option<AccountCredentials>, StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _flock = self.lock_file_exclusive()?;
        self.store_account_inner(creds, true)
    }

    pub(crate) fn restore_account(
        &self,
        namespace: &Namespace,
        prev: Option<AccountCredentials>,
    ) -> Result<(), StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _flock = self.lock_file_exclusive()?;
        match prev {
            Some(c) => self.store_account_inner(&c, false).map(|_| ()),
            None => self.delete_account_inner(namespace, false).map(|_| ()),
        }
    }

    fn store_account_inner(
        &self,
        creds: &AccountCredentials,
        return_prev: bool,
    ) -> Result<Option<AccountCredentials>, StorageError> {
        let dto = AccountCredentialsDto::from_domain(creds);
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let prev = if return_prev {
                    self.load_account_optional_inner(&creds.namespace)?
                } else {
                    None
                };
                let json = Zeroizing::new(
                    serde_json::to_vec(&dto)
                        .map_err(|e| StorageError::VaultCorrupted(e.to_string()))?,
                );
                Self::keyring_entry(&self.keyring_user("account", creds.namespace.as_str()))?
                    .set_secret(&json)
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))?;
                self.keyring_index_add(creds.namespace.as_str())?;
                Ok(prev)
            }
            SecretBackendKind::EncryptedFile => {
                let mut vault = self.read_or_init_vault()?;
                let prev = if return_prev {
                    vault
                        .accounts
                        .get(creds.namespace.as_str())
                        .cloned()
                        .map(AccountCredentialsDto::into_domain)
                        .transpose()?
                } else {
                    None
                };
                vault
                    .accounts
                    .insert(creds.namespace.as_str().to_string(), dto);
                self.write_vault(&vault)?;
                Ok(prev)
            }
        }
    }

    /// Loads [`AccountCredentials`] for `namespace`.
    pub fn load_account(&self, namespace: &Namespace) -> Result<AccountCredentials, StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _flock = self.lock_file_shared()?;
        self.load_account_inner(namespace)
    }

    fn load_account_optional_inner(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<AccountCredentials>, StorageError> {
        match self.load_account_inner(namespace) {
            Ok(c) => Ok(Some(c)),
            Err(StorageError::SecretNotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn load_account_inner(
        &self,
        namespace: &Namespace,
    ) -> Result<AccountCredentials, StorageError> {
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let entry = Self::keyring_entry(&self.keyring_user("account", namespace.as_str()))?;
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
                let mut vault = self.read_existing_vault_or_not_found(namespace)?;
                let dto = vault
                    .accounts
                    .remove(namespace.as_str())
                    .ok_or_else(|| StorageError::SecretNotFound(namespace.to_string()))?;
                dto.into_domain()
            }
        }
    }

    pub(crate) fn delete_account_returning_previous(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<AccountCredentials>, StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _flock = self.lock_file_exclusive()?;
        self.delete_account_inner(namespace, true)
    }

    fn delete_account_inner(
        &self,
        namespace: &Namespace,
        return_prev: bool,
    ) -> Result<Option<AccountCredentials>, StorageError> {
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let prev = if return_prev {
                    self.load_account_optional_inner(namespace)?
                } else {
                    None
                };
                Self::keyring_delete_entry(&self.keyring_user("account", namespace.as_str()))?;
                self.keyring_index_remove(namespace.as_str())?;
                Ok(prev)
            }
            SecretBackendKind::EncryptedFile => {
                if !path_exists_non_symlink(&self.vault_path)? {
                    return Ok(None);
                }
                let mut vault = self.read_or_init_vault()?;
                let removed = vault.accounts.remove(namespace.as_str());
                let had_entry = removed.is_some();
                let prev = if return_prev {
                    removed
                        .map(AccountCredentialsDto::into_domain)
                        .transpose()?
                } else {
                    None
                };
                if had_entry {
                    self.write_vault(&vault)?;
                }
                Ok(prev)
            }
        }
    }

    /// Lists all namespaces that currently have stored account credentials.
    pub fn list_account_namespaces(&self) -> Result<Vec<Namespace>, StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _flock = self.lock_file_shared()?;
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let list = self.keyring_index_list()?;
                Ok(list.iter().map(Namespace::new).collect::<Result<_, _>>()?)
            }
            SecretBackendKind::EncryptedFile => {
                if !path_exists_non_symlink(&self.vault_path)? {
                    return Ok(Vec::new());
                }
                let vault = self.read_or_init_vault()?;
                Ok(vault
                    .accounts
                    .keys()
                    .map(Namespace::new)
                    .collect::<Result<_, _>>()?)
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
        let _flock = self.lock_file_exclusive()?;
        self.store_serve_token_inner(namespace, token)
    }

    fn store_serve_token_inner(
        &self,
        namespace: &Namespace,
        token: &ServeAuthToken,
    ) -> Result<(), StorageError> {
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                Self::keyring_entry(&self.keyring_user("serve_token", namespace.as_str()))?
                    .set_password(token.as_str())
                    .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))
            }
            SecretBackendKind::EncryptedFile => {
                let mut vault = self.read_or_init_vault()?;
                vault.serve_tokens.insert(
                    namespace.as_str().to_string(),
                    SecretString::new(token.as_str().to_string()),
                );
                self.write_vault(&vault)
            }
        }
    }

    /// Loads a `tdl-serve` bearer token scoped to `namespace`.
    pub fn load_serve_token(&self, namespace: &Namespace) -> Result<ServeAuthToken, StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _flock = self.lock_file_shared()?;
        self.load_serve_token_inner(namespace)
    }

    fn load_serve_token_inner(
        &self,
        namespace: &Namespace,
    ) -> Result<ServeAuthToken, StorageError> {
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let entry =
                    Self::keyring_entry(&self.keyring_user("serve_token", namespace.as_str()))?;
                match entry.get_password() {
                    Ok(pw) => ServeAuthToken::new(pw),
                    Err(keyring::Error::NoEntry) => {
                        Err(StorageError::SecretNotFound(namespace.to_string()))
                    }
                    Err(e) => Err(StorageError::SecretStoreUnavailable(e.to_string())),
                }
            }
            SecretBackendKind::EncryptedFile => {
                let mut vault = self.read_existing_vault_or_not_found(namespace)?;
                let raw = vault
                    .serve_tokens
                    .remove(namespace.as_str())
                    .ok_or_else(|| StorageError::SecretNotFound(namespace.to_string()))?;
                ServeAuthToken::from_zeroizing(raw.into_zeroizing())
            }
        }
    }

    /// Purges both account credentials and serve auth tokens for `namespace`, returning any prior
    /// values so a caller can roll back if a subsequent SQLite transaction fails.
    pub(crate) fn purge_namespace_returning_previous(
        &self,
        namespace: &Namespace,
    ) -> Result<PurgedNamespaceSecrets, StorageError> {
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _flock = self.lock_file_exclusive()?;
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let prev_token = match self.load_serve_token_inner(namespace) {
                    Ok(tok) => Some(tok),
                    Err(StorageError::SecretNotFound(_)) => None,
                    Err(err) => return Err(err),
                };
                let prev_account = self.delete_account_inner(namespace, true)?;
                if let Err(err) = Self::keyring_delete_entry(
                    &self.keyring_user("serve_token", namespace.as_str()),
                ) {
                    if let Some(ref account) = prev_account {
                        let _ = self.store_account_inner(account, false);
                    }
                    return Err(err);
                }
                Ok(PurgedNamespaceSecrets {
                    account: prev_account,
                    serve_token: prev_token,
                })
            }
            SecretBackendKind::EncryptedFile => {
                if !path_exists_non_symlink(&self.vault_path)? {
                    return Ok(PurgedNamespaceSecrets::default());
                }
                let mut vault = self.read_or_init_vault()?;
                let prev_account = vault
                    .accounts
                    .remove(namespace.as_str())
                    .map(AccountCredentialsDto::into_domain)
                    .transpose()?;
                let prev_token = vault
                    .serve_tokens
                    .remove(namespace.as_str())
                    .map(|raw| ServeAuthToken::from_zeroizing(raw.into_zeroizing()))
                    .transpose()?;
                if prev_account.is_some() || prev_token.is_some() {
                    self.write_vault(&vault)?;
                }
                Ok(PurgedNamespaceSecrets {
                    account: prev_account,
                    serve_token: prev_token,
                })
            }
        }
    }

    pub(crate) fn restore_namespace_secrets(
        &self,
        namespace: &Namespace,
        prev: PurgedNamespaceSecrets,
    ) -> Result<(), StorageError> {
        if prev.account.is_none() && prev.serve_token.is_none() {
            return Ok(());
        }
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let _flock = self.lock_file_exclusive()?;
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                if let Some(ref account) = prev.account {
                    self.store_account_inner(account, false)?;
                }
                if let Some(ref token) = prev.serve_token {
                    self.store_serve_token_inner(namespace, token)?;
                }
                Ok(())
            }
            SecretBackendKind::EncryptedFile => {
                let mut vault = self.read_or_init_vault()?;
                if let Some(ref account) = prev.account {
                    vault.accounts.insert(
                        namespace.as_str().to_string(),
                        AccountCredentialsDto::from_domain(account),
                    );
                }
                if let Some(ref token) = prev.serve_token {
                    vault.serve_tokens.insert(
                        namespace.as_str().to_string(),
                        SecretString::new(token.as_str().to_string()),
                    );
                }
                self.write_vault(&vault)
            }
        }
    }

    fn keyring_user(&self, kind: &str, ns: &str) -> String {
        format!("{kind}:{ns}:{}", self.dir_hash16)
    }

    fn keyring_index_user(&self) -> String {
        format!("index:{}", self.dir_hash16)
    }

    fn keyring_entry(user: &str) -> Result<keyring::Entry, StorageError> {
        keyring::Entry::new(KEYRING_SERVICE, user)
            .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))
    }

    fn keyring_delete_entry(user: &str) -> Result<(), StorageError> {
        match Self::keyring_entry(user)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(StorageError::SecretStoreUnavailable(e.to_string())),
        }
    }

    fn keyring_index_list(&self) -> Result<Vec<String>, StorageError> {
        let entry = Self::keyring_entry(&self.keyring_index_user())?;
        match entry.get_password() {
            Ok(json) => serde_json::from_str(&json)
                .map_err(|e| StorageError::VaultCorrupted(format!("corrupt keyring index: {e}"))),
            Err(keyring::Error::NoEntry) => Ok(Vec::new()),
            Err(e) => Err(StorageError::SecretStoreUnavailable(e.to_string())),
        }
    }

    fn keyring_index_write(&self, list: &[String]) -> Result<(), StorageError> {
        let user = self.keyring_index_user();
        if list.is_empty() {
            return Self::keyring_delete_entry(&user);
        }
        let json =
            serde_json::to_string(list).map_err(|e| StorageError::VaultCorrupted(e.to_string()))?;
        Self::keyring_entry(&user)?
            .set_password(&json)
            .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))
    }

    fn keyring_index_add(&self, ns: &str) -> Result<(), StorageError> {
        let mut list = self.keyring_index_list()?;
        if !list.iter().any(|x| x == ns) {
            list.push(ns.to_string());
            list.sort();
            self.keyring_index_write(&list)?;
        }
        Ok(())
    }

    fn keyring_index_remove(&self, ns: &str) -> Result<(), StorageError> {
        let mut list = self.keyring_index_list()?;
        let orig_len = list.len();
        list.retain(|x| x != ns);
        if list.len() != orig_len {
            self.keyring_index_write(&list)?;
        }
        Ok(())
    }
}
