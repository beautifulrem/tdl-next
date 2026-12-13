use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::Duration;

use tdl_core::Namespace;
use tokio_util::sync::{CancellationToken, DropGuard};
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
use crate::models::NamespaceRecord;

struct VaultFileLock(File);

impl Drop for VaultFileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Unvalidated prior backend payload captured for rollback without blocking recovery on
/// corrupted existing entries.
pub(crate) enum PreviousAccountPayload {
    Vault(AccountCredentialsDto),
    Keyring(Zeroizing<Vec<u8>>),
}

impl PreviousAccountPayload {
    pub(crate) fn auth_keys_replaced_by(&self, next: &AccountCredentials) -> bool {
        match self {
            Self::Vault(dto) => dto.auth_keys_replaced_by(next),
            Self::Keyring(bytes) => serde_json::from_slice::<AccountCredentialsDto>(bytes)
                .map_or(true, |dto| dto.auth_keys_replaced_by(next)),
        }
    }

    pub(crate) fn auth_keys_preserved_by(&self, next: &AccountCredentials) -> bool {
        match self {
            Self::Vault(dto) => dto.auth_keys_preserved_by(next),
            Self::Keyring(bytes) => serde_json::from_slice::<AccountCredentialsDto>(bytes)
                .is_ok_and(|dto| dto.auth_keys_preserved_by(next)),
        }
    }
}

enum PreviousServeTokenPayload {
    Vault(SecretString),
    Keyring(Zeroizing<String>),
}

#[derive(Default)]
pub(crate) struct PurgedNamespaceSecrets {
    account: Option<PreviousAccountPayload>,
    serve_token: Option<PreviousServeTokenPayload>,
}

/// Holds `SecretStore`'s in-process mutex and exclusive `vault.lock` across a paired
/// `SecretStore` + SQLite critical section (mutation, SQLite commit, and rollback on error).
pub(crate) struct ExclusiveSecretGuard<'a> {
    // Reuse the read operations without reacquiring either lock.
    pub(super) read: SharedSecretGuard<'a>,
}

impl ExclusiveSecretGuard<'_> {
    pub(crate) fn store_account_returning_previous(
        &self,
        creds: &AccountCredentials,
    ) -> Result<Option<PreviousAccountPayload>, StorageError> {
        self.read.store.store_account_inner(creds, true)
    }

    pub(crate) fn delete_account_returning_previous(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<PreviousAccountPayload>, StorageError> {
        self.read.store.delete_account_inner(namespace, true)
    }

    pub(crate) fn restore_account(
        &self,
        namespace: &Namespace,
        prev: Option<PreviousAccountPayload>,
    ) -> Result<(), StorageError> {
        self.read.store.restore_account_inner(namespace, prev)
    }

    pub(crate) fn purge_namespace_returning_previous(
        &self,
        namespace: &Namespace,
    ) -> Result<PurgedNamespaceSecrets, StorageError> {
        self.read
            .store
            .purge_namespace_returning_previous_inner(namespace)
    }

    pub(crate) fn restore_namespace_secrets(
        &self,
        namespace: &Namespace,
        prev: PurgedNamespaceSecrets,
    ) -> Result<(), StorageError> {
        self.read
            .store
            .restore_namespace_secrets_inner(namespace, prev)
    }
}

/// Reads under a shared or exclusive lock so readers never observe torn cross-store state.
/// Drop releases `vault.lock` before the in-process mutex.
pub(crate) struct SharedSecretGuard<'a> {
    store: &'a SecretStore,
    _flock: VaultFileLock,
    _mutex: std::sync::MutexGuard<'a, ()>,
}

impl SharedSecretGuard<'_> {
    pub(crate) fn load_account(
        &self,
        namespace: &Namespace,
    ) -> Result<AccountCredentials, StorageError> {
        self.store.load_account_inner(namespace)
    }

    /// Join only credentials bound to this store and profile. A metadata-only
    /// restore deliberately leaves no reference, even if an older vault exists.
    pub(crate) fn bound_accounts<'a>(
        &self,
        records: impl IntoIterator<Item = &'a NamespaceRecord>,
    ) -> Result<BTreeMap<Namespace, AccountCredentials>, StorageError> {
        let mut loaded = BTreeMap::new();
        let mut vault = None;
        for record in records {
            let ns = &record.namespace;
            if record.secret_ref.is_none() {
                continue;
            }
            self.store.check_store_reference(record)?;
            let creds = match self.store.status.active_backend {
                SecretBackendKind::OsKeyring => match self.load_account(ns) {
                    Ok(c) => c,
                    Err(StorageError::SecretNotFound(_)) => continue,
                    Err(e) => return Err(e),
                },
                SecretBackendKind::EncryptedFile => {
                    // Decrypt the vault only once for a list or backup.
                    if vault.is_none() {
                        vault = Some(match self.store.read_existing_vault_or_not_found(ns) {
                            Ok(payload) => payload.accounts,
                            Err(StorageError::SecretNotFound(_)) => BTreeMap::new(),
                            Err(e) => return Err(e),
                        });
                    }
                    let Some(dto) = vault.as_mut().and_then(|v| v.remove(ns.as_str())) else {
                        continue;
                    };
                    dto.into_domain()?
                }
            };
            if creds.namespace != *ns
                || record
                    .user_id
                    .zip(creds.user_id)
                    .is_some_and(|(a, b)| a != b)
            {
                return Err(StorageError::SecretStoreUnavailable(format!(
                    "credentials do not match the saved profile for namespace '{ns}'"
                )));
            }
            loaded.insert(ns.clone(), creds);
        }
        Ok(loaded)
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
    lock_cancel: Option<CancellationToken>,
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

        let status = resolve_backend(mode)?;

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
            lock_cancel: None,
            status,
        })
    }

    /// Interrupt lock acquisition on shutdown. Once both locks are held, a
    /// credential write and its SQLite commit or rollback run to completion.
    #[must_use]
    pub fn with_lock_cancellation(mut self, cancel: CancellationToken) -> Self {
        self.lock_cancel = Some(cancel);
        self
    }

    /// Returns a store clone and a guard for its lock waits. Dropping the guard
    /// interrupts pending lock acquisition on this clone, preserving sibling
    /// requests and any writes already running under the lock.
    #[must_use]
    pub fn scoped_lock_wait(&self) -> (Self, DropGuard) {
        let cancel = self
            .lock_cancel
            .as_ref()
            .map(CancellationToken::child_token)
            .unwrap_or_default();
        (
            self.clone().with_lock_cancellation(cancel.clone()),
            cancel.drop_guard(),
        )
    }

    fn lock_vault(
        &self,
        shared: bool,
    ) -> Result<(VaultFileLock, MutexGuard<'_, ()>), StorageError> {
        let Some(cancel) = &self.lock_cancel else {
            let mutex = self.lock.lock().unwrap_or_else(|p| p.into_inner());
            let file = open_secure_rw(&self.vault_lock_path)?;
            if shared {
                file.lock_shared()?;
            } else {
                file.lock()?;
            }
            return Ok((VaultFileLock(file), mutex));
        };
        // These calls run on a blocking thread. A blocking OS lock would
        // prevent the runtime from stopping even after the future is gone.
        while !cancel.is_cancelled() {
            let mutex = match self.lock.try_lock() {
                Ok(guard) => Some(guard),
                Err(TryLockError::Poisoned(err)) => Some(err.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            };
            if let Some(mutex) = mutex {
                let file = open_secure_rw(&self.vault_lock_path)?;
                let result = if shared {
                    file.try_lock_shared()
                } else {
                    file.try_lock()
                };
                match result {
                    Ok(()) if cancel.is_cancelled() => break,
                    Ok(()) => return Ok((VaultFileLock(file), mutex)),
                    Err(std::fs::TryLockError::WouldBlock) => {}
                    Err(std::fs::TryLockError::Error(err)) => return Err(err.into()),
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Err(StorageError::Io("credential lock wait canceled".into()))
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

    pub(super) fn check_store_reference(
        &self,
        record: &NamespaceRecord,
    ) -> Result<(), StorageError> {
        let ns = &record.namespace;
        if let Some(reference) = &record.secret_ref
            && reference != &self.secret_ref_for(ns)
        {
            return Err(StorageError::SecretStoreUnavailable(format!(
                "namespace '{ns}' belongs to a different credential store. Select the original store or recover a backup"
            )));
        }
        Ok(())
    }

    /// Acquires `SecretStore`'s exclusive in-process and cross-process locks for a paired
    /// `SecretStore` + SQLite transaction.
    pub(crate) fn lock_exclusive(&self) -> Result<ExclusiveSecretGuard<'_>, StorageError> {
        let (flock, mutex) = self.lock_vault(false)?;
        Ok(ExclusiveSecretGuard {
            read: SharedSecretGuard {
                store: self,
                _flock: flock,
                _mutex: mutex,
            },
        })
    }

    /// Acquires `SecretStore`'s in-process mutex and shared cross-process lock for a consistent
    /// SQLite snapshot + `SecretStore` read.
    pub(crate) fn lock_shared(&self) -> Result<SharedSecretGuard<'_>, StorageError> {
        let (flock, mutex) = self.lock_vault(true)?;
        Ok(SharedSecretGuard {
            store: self,
            _flock: flock,
            _mutex: mutex,
        })
    }

    /// Stores or updates [`AccountCredentials`] for `creds.namespace`.
    pub fn store_account(&self, creds: &AccountCredentials) -> Result<(), StorageError> {
        let _guard = self.lock_exclusive()?;
        self.store_account_inner(creds, false).map(|_| ())
    }

    fn restore_account_inner(
        &self,
        namespace: &Namespace,
        prev: Option<PreviousAccountPayload>,
    ) -> Result<(), StorageError> {
        match prev {
            Some(PreviousAccountPayload::Vault(dto)) => {
                let mut vault = self.read_or_init_vault()?;
                vault.accounts.insert(namespace.as_str().to_string(), dto);
                self.write_vault(&vault)
            }
            Some(PreviousAccountPayload::Keyring(bytes)) => {
                Self::keyring_set_secret(
                    &self.keyring_user("account", namespace.as_str()),
                    &bytes,
                )?;
                self.keyring_index_add(namespace.as_str())
            }
            None => self.delete_account_inner(namespace, false).map(|_| ()),
        }
    }

    fn load_keyring_account_raw(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, StorageError> {
        let entry = Self::keyring_entry(&self.keyring_user("account", namespace.as_str()))?;
        match entry.get_secret() {
            Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(StorageError::SecretStoreUnavailable(e.to_string())),
        }
    }

    fn load_keyring_serve_token_raw(
        &self,
        namespace: &Namespace,
    ) -> Result<Option<Zeroizing<String>>, StorageError> {
        let entry = Self::keyring_entry(&self.keyring_user("serve_token", namespace.as_str()))?;
        match entry.get_password() {
            Ok(pw) => Ok(Some(Zeroizing::new(pw))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(StorageError::SecretStoreUnavailable(e.to_string())),
        }
    }

    fn store_account_inner(
        &self,
        creds: &AccountCredentials,
        return_prev: bool,
    ) -> Result<Option<PreviousAccountPayload>, StorageError> {
        if let Some(&dc_id) = creds.dc_auth_keys.keys().find(|&&dc_id| dc_id <= 0) {
            return Err(StorageError::Domain(tdl_core::CoreError::InvalidConfig(
                format!(
                    "invalid non-positive DC id {dc_id} for auth_key in namespace '{}'",
                    creds.namespace
                ),
            )));
        }
        let dto = AccountCredentialsDto::from_domain(creds);
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let prev_raw = self.load_keyring_account_raw(&creds.namespace)?;
                let json = Zeroizing::new(
                    serde_json::to_vec(&dto)
                        .map_err(|e| StorageError::VaultCorrupted(e.to_string()))?,
                );
                let account_user = self.keyring_user("account", creds.namespace.as_str());
                Self::keyring_set_secret(&account_user, &json)?;
                if let Err(err) = self.keyring_index_add(creds.namespace.as_str()) {
                    match &prev_raw {
                        Some(old) => {
                            let _ = Self::keyring_set_secret(&account_user, old);
                        }
                        None => {
                            let _ = Self::keyring_delete_entry(&account_user);
                        }
                    }
                    return Err(err);
                }
                Ok(return_prev
                    .then_some(prev_raw)
                    .flatten()
                    .map(PreviousAccountPayload::Keyring))
            }
            SecretBackendKind::EncryptedFile => {
                let mut vault = self.read_or_init_vault()?;
                let prev = if return_prev {
                    vault
                        .accounts
                        .get(creds.namespace.as_str())
                        .cloned()
                        .map(PreviousAccountPayload::Vault)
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
        self.lock_shared()?.load_account(namespace)
    }

    fn load_account_inner(
        &self,
        namespace: &Namespace,
    ) -> Result<AccountCredentials, StorageError> {
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let Some(bytes) = self.load_keyring_account_raw(namespace)? else {
                    return Err(StorageError::SecretNotFound(namespace.to_string()));
                };
                let dto: AccountCredentialsDto = serde_json::from_slice(&bytes)
                    .map_err(|e| StorageError::VaultCorrupted(e.to_string()))?;
                dto.into_domain()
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

    fn delete_account_inner(
        &self,
        namespace: &Namespace,
        return_prev: bool,
    ) -> Result<Option<PreviousAccountPayload>, StorageError> {
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let prev_raw = self.load_keyring_account_raw(namespace)?;
                let account_user = self.keyring_user("account", namespace.as_str());
                Self::keyring_delete_entry(&account_user)?;
                if let Err(err) = self.keyring_index_remove(namespace.as_str()) {
                    if let Some(old) = &prev_raw {
                        let _ = Self::keyring_set_secret(&account_user, old);
                    }
                    return Err(err);
                }
                Ok(return_prev
                    .then_some(prev_raw)
                    .flatten()
                    .map(PreviousAccountPayload::Keyring))
            }
            SecretBackendKind::EncryptedFile => {
                if !path_exists_non_symlink(&self.vault_path)? {
                    return Ok(None);
                }
                let mut vault = self.read_or_init_vault()?;
                let removed = vault.accounts.remove(namespace.as_str());
                let had_entry = removed.is_some();
                let prev = return_prev
                    .then_some(removed)
                    .flatten()
                    .map(PreviousAccountPayload::Vault);
                if had_entry {
                    self.write_vault(&vault)?;
                }
                Ok(prev)
            }
        }
    }

    /// Lists all namespaces that currently have stored account credentials.
    pub fn list_account_namespaces(&self) -> Result<Vec<Namespace>, StorageError> {
        let _guard = self.lock_shared()?;
        let (source, raw_names) = match self.status.active_backend {
            SecretBackendKind::OsKeyring => ("keyring index", self.keyring_index_list()?),
            SecretBackendKind::EncryptedFile => {
                if !path_exists_non_symlink(&self.vault_path)? {
                    return Ok(Vec::new());
                }
                (
                    "vault account",
                    self.read_or_init_vault()?.accounts.into_keys().collect(),
                )
            }
        };
        raw_names
            .iter()
            .map(|raw| {
                Namespace::new(raw).map_err(|e| {
                    StorageError::VaultCorrupted(format!("corrupt {source} namespace '{raw}': {e}"))
                })
            })
            .collect()
    }

    /// Stores a `tdl-serve` bearer token scoped to `namespace`.
    pub fn store_serve_token(
        &self,
        namespace: &Namespace,
        token: &ServeAuthToken,
    ) -> Result<(), StorageError> {
        let _guard = self.lock_exclusive()?;
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => Self::keyring_set_password(
                &self.keyring_user("serve_token", namespace.as_str()),
                token.as_str(),
            ),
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

    /// Atomically loads or creates the `tdl-serve` bearer token scoped to `namespace`.
    pub fn load_or_create_serve_token(
        &self,
        namespace: &Namespace,
    ) -> Result<ServeAuthToken, StorageError> {
        let _guard = self.lock_exclusive()?;
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                if let Some(raw) = self.load_keyring_serve_token_raw(namespace)? {
                    return ServeAuthToken::from_zeroizing(raw);
                }
                let token = ServeAuthToken::generate()?;
                Self::keyring_set_password(
                    &self.keyring_user("serve_token", namespace.as_str()),
                    token.as_str(),
                )?;
                Ok(token)
            }
            SecretBackendKind::EncryptedFile => {
                let mut vault = self.read_or_init_vault()?;
                if let Some(raw) = vault.serve_tokens.remove(namespace.as_str()) {
                    return ServeAuthToken::from_zeroizing(raw.into_zeroizing());
                }
                let token = ServeAuthToken::generate()?;
                vault.serve_tokens.insert(
                    namespace.as_str().to_string(),
                    SecretString::new(token.as_str().to_string()),
                );
                self.write_vault(&vault)?;
                Ok(token)
            }
        }
    }

    /// Loads a `tdl-serve` bearer token scoped to `namespace`.
    pub fn load_serve_token(&self, namespace: &Namespace) -> Result<ServeAuthToken, StorageError> {
        let _guard = self.lock_shared()?;
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let raw = self
                    .load_keyring_serve_token_raw(namespace)?
                    .ok_or_else(|| StorageError::SecretNotFound(namespace.to_string()))?;
                ServeAuthToken::from_zeroizing(raw)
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
    /// raw payloads so a caller can roll back if a subsequent SQLite transaction fails without
    /// ever blocking recovery on corrupted entries. Caller must hold [`ExclusiveSecretGuard`].
    fn purge_namespace_returning_previous_inner(
        &self,
        namespace: &Namespace,
    ) -> Result<PurgedNamespaceSecrets, StorageError> {
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let prev_token = self
                    .load_keyring_serve_token_raw(namespace)?
                    .map(PreviousServeTokenPayload::Keyring);
                let prev_account = self.delete_account_inner(namespace, true)?;
                if let Err(err) = Self::keyring_delete_entry(
                    &self.keyring_user("serve_token", namespace.as_str()),
                ) {
                    if let Some(account) = prev_account {
                        let _ = self.restore_account_inner(namespace, Some(account));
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
                    .map(PreviousAccountPayload::Vault);
                let prev_token = vault
                    .serve_tokens
                    .remove(namespace.as_str())
                    .map(PreviousServeTokenPayload::Vault);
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

    fn restore_namespace_secrets_inner(
        &self,
        namespace: &Namespace,
        prev: PurgedNamespaceSecrets,
    ) -> Result<(), StorageError> {
        if prev.account.is_none() && prev.serve_token.is_none() {
            return Ok(());
        }
        match self.status.active_backend {
            SecretBackendKind::OsKeyring => {
                let mut first_err: Option<StorageError> = None;
                if let Some(account) = prev.account
                    && let Err(err) = self.restore_account_inner(namespace, Some(account))
                {
                    first_err = Some(err);
                }
                if let Some(PreviousServeTokenPayload::Keyring(pw)) = prev.serve_token
                    && let Err(err) = Self::keyring_set_password(
                        &self.keyring_user("serve_token", namespace.as_str()),
                        &pw,
                    )
                    && first_err.is_none()
                {
                    first_err = Some(err);
                }
                match first_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
            SecretBackendKind::EncryptedFile => {
                let mut vault = self.read_or_init_vault()?;
                if let Some(PreviousAccountPayload::Vault(dto)) = prev.account {
                    vault.accounts.insert(namespace.as_str().to_string(), dto);
                }
                if let Some(PreviousServeTokenPayload::Vault(tok)) = prev.serve_token {
                    vault
                        .serve_tokens
                        .insert(namespace.as_str().to_string(), tok);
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

    fn keyring_set_secret(user: &str, bytes: &[u8]) -> Result<(), StorageError> {
        Self::keyring_entry(user)?
            .set_secret(bytes)
            .map_err(|e| StorageError::SecretStoreUnavailable(e.to_string()))
    }

    fn keyring_set_password(user: &str, password: &str) -> Result<(), StorageError> {
        Self::keyring_entry(user)?
            .set_password(password)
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
        Self::keyring_set_password(&user, &json)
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Barrier;

    use super::*;

    #[test]
    fn canceled_vault_waits_leave_the_holder_and_other_readers_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cancel = CancellationToken::new();
        let store = SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly)
            .expect("open")
            .with_lock_cancellation(cancel.clone());
        let held = open_secure_rw(&store.vault_lock_path).expect("open lock");
        held.lock().expect("hold lock");
        let (reader, guard) = store.scoped_lock_wait();
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = store.clone();
        let done = tx.clone();
        let read = std::thread::spawn(move || {
            done.send(reader.lock_shared().is_err())
                .expect("report read");
        });
        let write = std::thread::spawn(move || {
            tx.send(writer.lock_exclusive().is_err())
                .expect("report write");
        });
        drop(guard);
        let stopped = rx.recv_timeout(Duration::from_secs(3));
        assert!(!cancel.is_cancelled());
        cancel.cancel();
        let canceled = rx.recv_timeout(Duration::from_secs(3));
        held.unlock().expect("unlock");
        read.join().expect("read");
        write.join().expect("write");
        assert_eq!(stopped, Ok(true));
        assert_eq!(canceled, Ok(true));
        let other =
            SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("reopen");
        let _lock = other.lock_exclusive().expect("reuse lock");
    }

    #[test]
    fn concurrent_load_or_create_serve_token_is_atomic() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ns = Namespace::default();
        let barrier = Barrier::new(3);
        let (first, second) = std::thread::scope(|scope| {
            let mut handles: Vec<_> = (0..2)
                .map(|_| {
                    let store = SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly)
                        .expect("open");
                    let barrier = &barrier;
                    let ns = &ns;
                    scope.spawn(move || {
                        barrier.wait();
                        store.load_or_create_serve_token(ns).expect("token")
                    })
                })
                .collect();
            barrier.wait();
            (
                handles.remove(0).join().expect("first thread"),
                handles.remove(0).join().expect("second thread"),
            )
        });
        assert_eq!(first, second);
        let store =
            SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("reopen");
        assert_eq!(store.load_serve_token(&ns).expect("load"), first);
    }

    #[test]
    fn oversized_vault_write_preserves_the_existing_vault() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("open");
        let ns = Namespace::default();
        let valid = AccountCredentials {
            namespace: ns.clone(),
            user_id: Some(42),
            app_id: 1,
            app_hash: Zeroizing::new("hash".to_string()),
            app_kind: "builtin".to_string(),
            dc_auth_keys: BTreeMap::from([(1, Zeroizing::new([7u8; 256]))]),
            proxy_password: None,
        };
        store.store_account(&valid).expect("store valid account");

        let mut vault = store.read_or_init_vault().expect("read vault");
        vault
            .accounts
            .get_mut(ns.as_str())
            .expect("account dto")
            .proxy_password = Some("x".repeat(16 * 1024 * 1024));
        let err = store
            .write_vault(&vault)
            .expect_err("oversized vault write must fail");
        assert!(matches!(err, StorageError::VaultCorrupted(_)));
        assert_eq!(
            store.load_account(&ns).expect("load after failed write"),
            valid
        );
    }

    #[test]
    fn corrupt_existing_vault_entry_does_not_block_purge_or_overwrite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("open");
        let ns = Namespace::new("broken").expect("ns");

        // Seed a vault containing a corrupted auth key (bad base64) and an empty serve token.
        let mut vault = store.read_or_init_vault().expect("read empty vault");
        vault.accounts.insert(
            ns.as_str().to_string(),
            AccountCredentialsDto {
                namespace: ns.as_str().to_string(),
                user_id: Some(42),
                app_id: 1,
                app_hash: "hash".to_string(),
                app_kind: "builtin".to_string(),
                dc_auth_keys_b64: BTreeMap::from([(1, "!!!bad-b64!!!".to_string())]),
                proxy_password: None,
            },
        );
        vault
            .serve_tokens
            .insert(ns.as_str().to_string(), SecretString::new("   ".into()));
        store.write_vault(&vault).expect("write corrupt vault");

        // Normal load fails with VaultCorrupted...
        assert!(matches!(
            store.load_account(&ns),
            Err(StorageError::VaultCorrupted(_))
        ));

        // ...but purge_namespace_returning_previous succeeds and allows clean rollback.
        let purged = {
            let guard = store.lock_exclusive().expect("lock exclusive");
            guard
                .purge_namespace_returning_previous(&ns)
                .expect("purge must not fail on corrupt prior entry")
        };
        assert!(matches!(
            store.load_account(&ns),
            Err(StorageError::SecretNotFound(_))
        ));
        {
            let guard = store.lock_exclusive().expect("lock exclusive");
            guard
                .restore_namespace_secrets(&ns, purged)
                .expect("restore raw corrupt entry");
        }
        assert!(matches!(
            store.load_account(&ns),
            Err(StorageError::VaultCorrupted(_))
        ));

        // Overwrite via store_account_returning_previous also recovers the namespace cleanly.
        let replacement = AccountCredentials {
            namespace: ns.clone(),
            user_id: Some(77),
            app_id: 1,
            app_hash: Zeroizing::new("hash".to_string()),
            app_kind: "builtin".to_string(),
            dc_auth_keys: BTreeMap::from([(1, Zeroizing::new([9u8; 256]))]),
            proxy_password: None,
        };
        let prev = {
            let guard = store.lock_exclusive().expect("lock exclusive");
            guard
                .store_account_returning_previous(&replacement)
                .expect("overwrite must not fail on corrupt prior entry")
        };
        assert!(prev.is_some());
        assert_eq!(
            store.load_account(&ns).expect("load fixed").user_id,
            Some(77)
        );
    }
}
