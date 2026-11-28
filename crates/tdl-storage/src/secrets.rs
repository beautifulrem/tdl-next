use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tdl_core::{AppProfile, Namespace};
use tdl_protocol::{
    PeerIdKind, SessionSnapshot, SnapshotDcOption, SnapshotPeer, SnapshotUpdatesState,
};
use tempfile::NamedTempFile;
use zeroize::{Zeroize, Zeroizing};

use crate::error::StorageError;
use crate::fs_sec::{
    atomic_write_secure, enforce_secure_file, ensure_secure_dir, open_secure_rw,
    reject_symlink_entry, sync_dir, verify_strict_existing_file,
};
use crate::handle::StorageHandle;
use crate::models::{CachedPeerRecord, DcEndpointRecord};
use crate::writer::PreparedSessionMeta;

const KEYRING_SERVICE: &str = "tdl-next";
const VAULT_FILE_NAME: &str = "vault.enc";
const VAULT_KEY_FILE_NAME: &str = "vault.key";
const VAULT_LOCK_FILE_NAME: &str = "vault.lock";
const VAULT_MAGIC: &[u8; 8] = b"TDLVLT01";

static VAULT_LOCKS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

fn global_vault_lock(canon_dir: &Path) -> Arc<Mutex<()>> {
    let map = VAULT_LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut guard = map.lock().unwrap_or_else(|p| p.into_inner());
    Arc::clone(
        guard
            .entry(canon_dir.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}
const KDF_KEY_FILE_HKDF: u8 = 1;
const KDF_ARGON2ID_PASSPHRASE: u8 = 2;
const VAULT_HEADER_LEN: usize = 8 + 1 + 32 + 12; // magic(8) + kdf(1) + salt(32) + nonce(12)

/// Secret storage backend selection policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SecretBackendMode {
    /// Use OS keychain when available and not disabled by headless/sandbox env vars;
    /// otherwise fall back to `ChaCha20Poly1305` `0o600` encrypted vault.
    #[default]
    Auto,
    /// Require OS keychain (fail if unavailable).
    KeyringOnly,
    /// Force the local `ChaCha20Poly1305` `0o600` encrypted vault file.
    EncryptedFileOnly,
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
    pub vault_path: Option<PathBuf>,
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
    /// Wraps an explicit non-empty bearer token.
    pub fn new(token: impl Into<String>) -> Result<Self, StorageError> {
        let raw = Zeroizing::new(token.into());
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
        getrandom::fill(bytes.as_mut())
            .map_err(|e| StorageError::SecretStoreUnavailable(format!("CSPRNG failed: {e}")))?;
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

/// Non-secret session metadata split out of [`SessionSnapshot`] for SQLite persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionNonSecretMetadata {
    pub home_dc: i32,
    pub dc_endpoints: Vec<DcEndpointRecord>,
    pub updates_state: SnapshotUpdatesState,
    pub peers: Vec<CachedPeerRecord>,
}

/// Splits a [`SessionSnapshot`] into secret [`AccountCredentials`] (for [`SecretStore`])
/// and non-secret [`SessionNonSecretMetadata`] (for SQLite), guaranteeing zero `auth_key`
/// material touches SQLite or logs.
pub fn split_session_snapshot(
    namespace: Namespace,
    app_profile: &AppProfile,
    user_id: Option<i64>,
    proxy_password: Option<Zeroizing<String>>,
    snapshot: &SessionSnapshot,
) -> Result<(AccountCredentials, SessionNonSecretMetadata), StorageError> {
    let mut dc_auth_keys: BTreeMap<i32, Zeroizing<[u8; 256]>> = BTreeMap::new();
    let mut endpoint_map: BTreeMap<i32, DcEndpointRecord> = BTreeMap::new();

    for dc in &snapshot.dc_options {
        if let Some(ref hex) = dc.auth_key_hex {
            let key = decode_hex_256_zeroizing(hex)?;
            dc_auth_keys.insert(dc.id, key);
        }
        endpoint_map.insert(
            dc.id,
            DcEndpointRecord {
                dc_id: dc.id,
                ipv4: dc.ipv4.to_string(),
                ipv6: dc.ipv6.to_string(),
                media_only_addr: snapshot
                    .media_only_endpoints
                    .get(&dc.id)
                    .map(ToString::to_string),
                cdn_addr: snapshot.cdn_endpoints.get(&dc.id).map(ToString::to_string),
            },
        );
    }

    for (&dc_id, addr) in &snapshot.media_only_endpoints {
        endpoint_map
            .entry(dc_id)
            .and_modify(|e| e.media_only_addr = Some(addr.to_string()))
            .or_insert_with(|| DcEndpointRecord {
                dc_id,
                ipv4: "0.0.0.0:0".to_string(),
                ipv6: "[::]:0".to_string(),
                media_only_addr: Some(addr.to_string()),
                cdn_addr: None,
            });
    }

    for (&dc_id, addr) in &snapshot.cdn_endpoints {
        endpoint_map
            .entry(dc_id)
            .and_modify(|e| e.cdn_addr = Some(addr.to_string()))
            .or_insert_with(|| DcEndpointRecord {
                dc_id,
                ipv4: "0.0.0.0:0".to_string(),
                ipv6: "[::]:0".to_string(),
                media_only_addr: None,
                cdn_addr: Some(addr.to_string()),
            });
    }

    let app_kind = match app_profile {
        AppProfile::Builtin { .. } => "builtin",
        AppProfile::Desktop { .. } => "desktop",
        AppProfile::Custom { .. } => "custom",
    }
    .to_string();

    let creds = AccountCredentials {
        namespace,
        user_id,
        app_id: app_profile.api_id(),
        app_hash: Zeroizing::new(app_profile.api_hash().to_string()),
        app_kind,
        dc_auth_keys,
        proxy_password,
    };

    let peers = snapshot
        .peers
        .iter()
        .map(|p| CachedPeerRecord {
            kind: p.kind,
            id: p.id,
            access_hash: p.access_hash,
            bot: p.bot,
            is_self: p.is_self,
            username: None,
            title: None,
            phone: None,
            contacts_hash: None,
        })
        .collect();

    let meta = SessionNonSecretMetadata {
        home_dc: snapshot.home_dc,
        dc_endpoints: endpoint_map.into_values().collect(),
        updates_state: snapshot.updates_state.clone(),
        peers,
    };

    Ok((creds, meta))
}

/// Rehydrates a [`SessionSnapshot`] by combining secret `auth_key`s from [`SecretStore`]
/// with non-secret metadata from SQLite.
pub fn rehydrate_session_snapshot(
    creds: &AccountCredentials,
    meta: SessionNonSecretMetadata,
) -> Result<SessionSnapshot, StorageError> {
    let mut dc_options = Vec::new();
    let mut media_only_endpoints = std::collections::HashMap::new();
    let mut cdn_endpoints = std::collections::HashMap::new();

    for ep in meta.dc_endpoints {
        let ipv4: std::net::SocketAddrV4 = ep.ipv4.parse().map_err(|e| {
            StorageError::DatabaseCorrupted(format!(
                "invalid DC {} ipv4 '{}': {e}",
                ep.dc_id, ep.ipv4
            ))
        })?;
        let ipv6: std::net::SocketAddrV6 = ep.ipv6.parse().map_err(|e| {
            StorageError::DatabaseCorrupted(format!(
                "invalid DC {} ipv6 '{}': {e}",
                ep.dc_id, ep.ipv6
            ))
        })?;
        if let Some(ref m_addr) = ep.media_only_addr {
            let parsed = m_addr.parse().map_err(|e| {
                StorageError::DatabaseCorrupted(format!(
                    "invalid DC {} media_only addr '{}': {e}",
                    ep.dc_id, m_addr
                ))
            })?;
            media_only_endpoints.insert(ep.dc_id, parsed);
        }
        if let Some(ref c_addr) = ep.cdn_addr {
            let parsed = c_addr.parse().map_err(|e| {
                StorageError::DatabaseCorrupted(format!(
                    "invalid DC {} cdn addr '{}': {e}",
                    ep.dc_id, c_addr
                ))
            })?;
            cdn_endpoints.insert(ep.dc_id, parsed);
        }

        let auth_key_hex = creds.dc_auth_keys.get(&ep.dc_id).map(|k| encode_hex_256(k));
        let has_addr = !ipv4.ip().is_unspecified() && ipv4.port() != 0
            || !ipv6.ip().is_unspecified() && ipv6.port() != 0;
        if has_addr || auth_key_hex.is_some() {
            dc_options.push(SnapshotDcOption {
                id: ep.dc_id,
                ipv4,
                ipv6,
                auth_key_hex,
            });
        }
    }

    let peers = meta
        .peers
        .into_iter()
        .filter(|p| {
            matches!(
                p.kind,
                PeerIdKind::User | PeerIdKind::Chat | PeerIdKind::Channel
            ) && !(p.id == 0 && p.access_hash.is_none() && p.contacts_hash.is_some())
        })
        .map(|p| SnapshotPeer {
            id: p.id,
            kind: p.kind,
            access_hash: p.access_hash,
            bot: p.bot,
            is_self: p.is_self,
        })
        .collect();

    Ok(SessionSnapshot {
        home_dc: meta.home_dc,
        dc_options,
        updates_state: meta.updates_state,
        peers,
        media_only_endpoints,
        cdn_endpoints,
    })
}

impl StorageHandle {
    /// Persists a [`SessionSnapshot`] securely across [`SecretStore`] (auth keys & `app_hash`)
    /// and SQLite (DC endpoints without keys, peers, updates state, namespace metadata).
    pub async fn save_session_split(
        &self,
        secrets: &SecretStore,
        namespace: &Namespace,
        app_profile: &AppProfile,
        user_id: Option<i64>,
        snapshot: &SessionSnapshot,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        self.save_session_split_with_proxy(
            secrets,
            namespace,
            app_profile,
            (user_id, None),
            snapshot,
            now_ms,
        )
        .await
    }

    /// Persists a [`SessionSnapshot`] alongside optional `user_id` and `proxy_password`.
    pub async fn save_session_split_with_proxy(
        &self,
        secrets: &SecretStore,
        namespace: &Namespace,
        app_profile: &AppProfile,
        account_ctx: (Option<i64>, Option<Zeroizing<String>>),
        snapshot: &SessionSnapshot,
        now_ms: i64,
    ) -> Result<(), StorageError> {
        let (user_id, proxy_password) = account_ctx;
        let (creds, meta) = split_session_snapshot(
            namespace.clone(),
            app_profile,
            user_id,
            proxy_password,
            snapshot,
        )?;
        let prev_creds = secrets.store_account_returning_previous(&creds)?;

        let prepared = PreparedSessionMeta {
            app_kind: Self::app_kind_label(app_profile).to_string(),
            api_id: Some(app_profile.api_id()),
            home_dc: meta.home_dc,
            user_id,
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
            overwrite_profile_fields: false,
            secret_ref: secrets.secret_ref_for(namespace),
            dc_endpoints: meta.dc_endpoints,
            updates_state: meta.updates_state,
        };

        if let Err(err) = self
            .save_session_split_atomic(namespace, prepared, meta.peers, now_ms)
            .await
        {
            if let Err(rb_err) = secrets.restore_account(namespace, prev_creds) {
                tracing::warn!(
                    %namespace,
                    error = %rb_err,
                    "failed to roll back SecretStore after save_session_split SQLite error"
                );
            }
            return Err(err);
        }
        Ok(())
    }

    /// Loads and rehydrates a [`SessionSnapshot`] and [`AccountCredentials`] from SQLite + [`SecretStore`].
    pub async fn load_session_rehydrated(
        &self,
        secrets: &SecretStore,
        namespace: &Namespace,
    ) -> Result<Option<(SessionSnapshot, AccountCredentials)>, StorageError> {
        let Some(ns_rec) = self.get_namespace(namespace).await? else {
            return Ok(None);
        };
        let creds = match secrets.load_account(namespace) {
            Ok(c) => c,
            Err(StorageError::SecretNotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let dc_endpoints = self.list_dc_endpoints(namespace).await?;
        let updates_state = self
            .load_updates_state(namespace)
            .await?
            .unwrap_or_default();
        let peers = self.list_peers(namespace).await?;

        let meta = SessionNonSecretMetadata {
            home_dc: ns_rec.home_dc,
            dc_endpoints,
            updates_state,
            peers,
        };
        let snapshot = rehydrate_session_snapshot(&creds, meta)?;
        Ok(Some((snapshot, creds)))
    }

    /// Purges a namespace's credentials from [`SecretStore`] and cascades its SQLite metadata.
    pub async fn purge_namespace_all(
        &self,
        secrets: &SecretStore,
        namespace: &Namespace,
    ) -> Result<(), StorageError> {
        secrets.purge_namespace(namespace)?;
        self.delete_namespace(namespace).await?;
        Ok(())
    }
}

/// Namespace-scoped secret store backed by OS keychain (`keyring 4.2` `v1`) with an explicit
/// `ChaCha20Poly1305` `0o600`/`0o700` encrypted vault fallback for headless/sandboxed environments.
#[derive(Clone)]
pub struct SecretStore {
    canon_dir: PathBuf,
    dir_hash16: String,
    vault_path: PathBuf,
    vault_key_path: PathBuf,
    vault_lock_path: PathBuf,
    lock: Arc<Mutex<()>>,
    status: SecretBackendStatus,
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

        // Fail closed immediately if vault files are symlinks or expose group/world permissions.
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

    fn lock_file_exclusive(&self) -> Result<File, StorageError> {
        let file = open_secure_rw(&self.vault_lock_path)?;
        file.lock()?;
        Ok(file)
    }

    fn lock_file_shared(&self) -> Result<File, StorageError> {
        let file = open_secure_rw(&self.vault_lock_path)?;
        file.lock_shared()?;
        Ok(file)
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

    fn read_existing_vault_or_not_found(
        &self,
        ns: &Namespace,
    ) -> Result<VaultPayload, StorageError> {
        if !vault_path_exists_or_symlink(&self.vault_path)? {
            return Err(StorageError::SecretNotFound(ns.to_string()));
        }
        self.read_or_init_vault()
    }

    fn read_or_init_vault(&self) -> Result<VaultPayload, StorageError> {
        ensure_secure_dir(&self.canon_dir)?;
        if !vault_path_exists_or_symlink(&self.vault_path)? {
            return Ok(VaultPayload::default());
        }
        verify_strict_existing_file(&self.vault_path)?;
        let raw = std::fs::read(&self.vault_path)?;
        if raw.len() < VAULT_HEADER_LEN + 16 {
            return Err(StorageError::VaultCorrupted(
                "vault file truncated".to_string(),
            ));
        }
        if &raw[0..8] != VAULT_MAGIC {
            return Err(StorageError::VaultCorrupted(
                "invalid vault header magic".to_string(),
            ));
        }
        let kdf_kind = raw[8];
        let salt = &raw[9..41];
        let nonce_bytes = &raw[41..53];
        let ciphertext = &raw[53..];

        let key = match kdf_kind {
            KDF_KEY_FILE_HKDF => self.derive_key_from_keyfile(salt)?,
            KDF_ARGON2ID_PASSPHRASE => {
                let pass = read_vault_passphrase()?.ok_or_else(|| {
                    StorageError::VaultCorrupted(
                        "vault requires TDL_VAULT_PASSPHRASE to unlock".to_string(),
                    )
                })?;
                derive_argon2_key(pass.as_bytes(), salt)?
            }
            other => {
                return Err(StorageError::VaultCorrupted(format!(
                    "unsupported vault KDF version {other}"
                )));
            }
        };

        let aad = self.vault_aad(&raw[0..41]);
        let cipher = ChaCha20Poly1305::new(&Key::from(*key));
        let mut nonce_arr = [0u8; 12];
        nonce_arr.copy_from_slice(nonce_bytes);
        let nonce = Nonce::from(nonce_arr);
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(
                    &nonce,
                    Payload {
                        msg: ciphertext,
                        aad: &aad,
                    },
                )
                .map_err(|_| {
                    StorageError::VaultCorrupted(
                        "vault AEAD authentication failed (corrupted or wrong key)".to_string(),
                    )
                })?,
        );
        let payload: VaultPayload = serde_json::from_slice(&plaintext)
            .map_err(|e| StorageError::VaultCorrupted(format!("corrupt vault JSON: {e}")))?;
        Ok(payload)
    }

    fn write_vault(&self, payload: &VaultPayload) -> Result<(), StorageError> {
        ensure_secure_dir(&self.canon_dir)?;
        reject_symlink_entry(&self.vault_path)?;

        let mut salt = [0u8; 32];
        let mut nonce_bytes = [0u8; 12];
        getrandom::fill(&mut salt)
            .map_err(|e| StorageError::SecretStoreUnavailable(format!("CSPRNG failed: {e}")))?;
        getrandom::fill(&mut nonce_bytes)
            .map_err(|e| StorageError::SecretStoreUnavailable(format!("CSPRNG failed: {e}")))?;

        let (kdf_kind, key) = if let Some(pass) = read_vault_passphrase()? {
            (
                KDF_ARGON2ID_PASSPHRASE,
                derive_argon2_key(pass.as_bytes(), &salt)?,
            )
        } else {
            (
                KDF_KEY_FILE_HKDF,
                self.load_or_create_keyfile_derived(&salt)?,
            )
        };

        let mut header_prefix = Vec::with_capacity(41);
        header_prefix.extend_from_slice(VAULT_MAGIC);
        header_prefix.push(kdf_kind);
        header_prefix.extend_from_slice(&salt);
        let aad = self.vault_aad(&header_prefix);

        let plaintext = Zeroizing::new(
            serde_json::to_vec(payload)
                .map_err(|e| StorageError::VaultCorrupted(format!("serialize vault: {e}")))?,
        );

        let cipher = ChaCha20Poly1305::new(&Key::from(*key));
        let nonce = Nonce::from(nonce_bytes);
        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| StorageError::VaultCorrupted("vault encryption failed".to_string()))?;

        let mut out = Vec::with_capacity(VAULT_HEADER_LEN + ciphertext.len());
        out.extend_from_slice(&header_prefix);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);

        atomic_write_secure(&self.vault_path, &out)?;
        Ok(())
    }

    fn derive_key_from_keyfile(&self, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, StorageError> {
        if !vault_path_exists_or_symlink(&self.vault_key_path)? {
            return Err(StorageError::VaultCorrupted(
                "vault.key missing while vault.enc exists".to_string(),
            ));
        }
        verify_strict_existing_file(&self.vault_key_path)?;
        let raw = Zeroizing::new(std::fs::read(&self.vault_key_path)?);
        if raw.len() != 32 {
            return Err(StorageError::VaultCorrupted(format!(
                "invalid vault.key length {} (expected 32)",
                raw.len()
            )));
        }
        hkdf_expand_vault_key(&raw, salt)
    }

    fn load_or_create_keyfile_derived(
        &self,
        salt: &[u8],
    ) -> Result<Zeroizing<[u8; 32]>, StorageError> {
        if vault_path_exists_or_symlink(&self.vault_key_path)? {
            return self.derive_key_from_keyfile(salt);
        }
        let mut master = Zeroizing::new([0u8; 32]);
        getrandom::fill(master.as_mut())
            .map_err(|e| StorageError::SecretStoreUnavailable(format!("CSPRNG failed: {e}")))?;
        ensure_secure_dir(&self.canon_dir)?;
        reject_symlink_entry(&self.vault_key_path)?;
        let mut tmp = NamedTempFile::new_in(&self.canon_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        tmp.write_all(master.as_ref())?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(&self.vault_key_path) {
            Ok(_) => {
                enforce_secure_file(&self.vault_key_path)?;
                sync_dir(&self.canon_dir);
                hkdf_expand_vault_key(master.as_ref(), salt)
            }
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {
                drop(e);
                self.derive_key_from_keyfile(salt)
            }
            Err(e) => Err(StorageError::Io(e.error.to_string())),
        }
    }

    fn vault_aad(&self, header_prefix: &[u8]) -> Vec<u8> {
        let mut aad = Vec::with_capacity(header_prefix.len() + self.dir_hash16.len() + 16);
        aad.extend_from_slice(b"tdl-storage-vault-v1:");
        aad.extend_from_slice(self.dir_hash16.as_bytes());
        aad.extend_from_slice(header_prefix);
        aad
    }
}

fn vault_path_exists_or_symlink(path: &Path) -> Result<bool, StorageError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StorageError::UnsafePath(format!(
                    "refusing symlink at '{}'",
                    path.display()
                )));
            }
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(StorageError::Io(e.to_string())),
    }
}

fn resolve_backend(
    mode: SecretBackendMode,
    vault_path: &Path,
) -> Result<SecretBackendStatus, StorageError> {
    if mode == SecretBackendMode::EncryptedFileOnly {
        return Ok(SecretBackendStatus {
            active_backend: SecretBackendKind::EncryptedFile,
            keyring_probe_ok: false,
            reason: Some("configured for encrypted file vault".to_string()),
            vault_path: Some(vault_path.to_path_buf()),
        });
    }

    let disabled_by_env = std::env::var("TDL_DISABLE_KEYRING")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);

    // Crucial for headless/sandboxed E2E environments on BOTH Linux and macOS:
    // an explicitly empty `DBUS_SESSION_BUS_ADDRESS=""` disables OS keyring usage.
    let empty_dbus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| v.is_empty());

    if (disabled_by_env || empty_dbus) && mode == SecretBackendMode::Auto {
        let reason = if disabled_by_env {
            "TDL_DISABLE_KEYRING is set".to_string()
        } else {
            "DBUS_SESSION_BUS_ADDRESS is empty (headless sandbox)".to_string()
        };
        return Ok(SecretBackendStatus {
            active_backend: SecretBackendKind::EncryptedFile,
            keyring_probe_ok: false,
            reason: Some(reason),
            vault_path: Some(vault_path.to_path_buf()),
        });
    }

    let probe_err = match keyring::Entry::store_status() {
        Err(err) => Some(err.to_string()),
        Ok(()) => match keyring::Entry::new(KEYRING_SERVICE, "__tdl_keyring_probe__") {
            Ok(entry) => match entry.get_password() {
                Ok(_) | Err(keyring::Error::NoEntry) => None,
                Err(err) => Some(err.to_string()),
            },
            Err(err) => Some(err.to_string()),
        },
    };
    match probe_err {
        None => Ok(SecretBackendStatus {
            active_backend: SecretBackendKind::OsKeyring,
            keyring_probe_ok: true,
            reason: None,
            vault_path: None,
        }),
        Some(err) => {
            if mode == SecretBackendMode::KeyringOnly {
                return Err(StorageError::SecretStoreUnavailable(err));
            }
            Ok(SecretBackendStatus {
                active_backend: SecretBackendKind::EncryptedFile,
                keyring_probe_ok: false,
                reason: Some(format!("OS keyring unavailable: {err}")),
                vault_path: Some(vault_path.to_path_buf()),
            })
        }
    }
}

fn read_vault_passphrase() -> Result<Option<Zeroizing<String>>, StorageError> {
    match std::env::var("TDL_VAULT_PASSPHRASE") {
        Ok(val) if !val.is_empty() => Ok(Some(Zeroizing::new(val))),
        _ => Ok(None),
    }
}

fn hkdf_expand_vault_key(ikm: &[u8], salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, StorageError> {
    let hk = Hkdf::<Sha256>::new(Some(salt), ikm);
    let mut okm = Zeroizing::new([0u8; 32]);
    hk.expand(b"tdl-storage-vault-v1", okm.as_mut())
        .map_err(|_| StorageError::VaultCorrupted("HKDF expansion failed".to_string()))?;
    Ok(okm)
}

pub(crate) fn derive_argon2_key(
    passphrase: &[u8],
    salt: &[u8],
) -> Result<Zeroizing<[u8; 32]>, StorageError> {
    let params = Params::new(19_456, 2, 1, Some(32))
        .map_err(|e| StorageError::VaultCorrupted(format!("argon2 params error: {e}")))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = Zeroizing::new([0u8; 32]);
    argon2
        .hash_password_into(passphrase, salt, out.as_mut())
        .map_err(|e| StorageError::VaultCorrupted(format!("argon2id KDF failed: {e}")))?;
    Ok(out)
}

fn compute_dir_hash16(canon_dir: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(canon_dir.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut s = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[derive(Default, Serialize, Deserialize)]
struct VaultPayload {
    accounts: BTreeMap<String, AccountCredentialsDto>,
    serve_tokens: BTreeMap<String, String>,
}

impl Drop for VaultPayload {
    fn drop(&mut self) {
        for val in self.serve_tokens.values_mut() {
            val.zeroize();
        }
        self.accounts.clear();
        self.serve_tokens.clear();
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct AccountCredentialsDto {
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
    fn from_domain(creds: &AccountCredentials) -> Self {
        let mut dc_auth_keys_b64 = BTreeMap::new();
        for (&dc_id, key) in &creds.dc_auth_keys {
            dc_auth_keys_b64.insert(dc_id, STANDARD.encode(key.as_ref()));
        }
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

    fn into_domain(self) -> Result<AccountCredentials, StorageError> {
        let namespace = Namespace::new(&self.namespace)?;
        let mut dc_auth_keys = BTreeMap::new();
        for (&dc_id, b64) in &self.dc_auth_keys_b64 {
            let decoded = Zeroizing::new(
                STANDARD
                    .decode(b64)
                    .map_err(|e| StorageError::VaultCorrupted(format!("bad auth_key b64: {e}")))?,
            );
            if decoded.len() != 256 {
                return Err(StorageError::VaultCorrupted(format!(
                    "auth_key for DC {dc_id} has length {} (expected 256)",
                    decoded.len()
                )));
            }
            let mut arr = Zeroizing::new([0u8; 256]);
            arr.copy_from_slice(&decoded);
            dc_auth_keys.insert(dc_id, arr);
        }
        Ok(AccountCredentials {
            namespace,
            user_id: self.user_id,
            app_id: self.app_id,
            app_hash: Zeroizing::new(self.app_hash.clone()),
            app_kind: self.app_kind.clone(),
            dc_auth_keys,
            proxy_password: self
                .proxy_password
                .as_ref()
                .map(|p| Zeroizing::new(p.clone())),
        })
    }
}

pub(crate) fn encode_hex_256(bytes: &[u8; 256]) -> String {
    let mut s = String::with_capacity(512);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

pub(crate) fn decode_hex_256_zeroizing(hex: &str) -> Result<Zeroizing<[u8; 256]>, StorageError> {
    if hex.len() != 512 {
        return Err(StorageError::VaultCorrupted(format!(
            "auth_key hex length {} != 512",
            hex.len()
        )));
    }
    let mut out = Zeroizing::new([0u8; 256]);
    for (i, slot) in out.iter_mut().enumerate() {
        let pair = &hex[i * 2..i * 2 + 2];
        *slot = u8::from_str_radix(pair, 16)
            .map_err(|e| StorageError::VaultCorrupted(format!("invalid auth_key hex: {e}")))?;
    }
    Ok(out)
}
