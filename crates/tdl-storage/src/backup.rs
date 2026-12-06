use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Serialize};
use tdl_core::{AppProfile, Namespace};
use tdl_protocol::SnapshotUpdatesState;
use zeroize::{Zeroize as _, Zeroizing};

use crate::error::StorageError;
use crate::fs_sec::{atomic_write_user_file, symlink_metadata_stable};
use crate::handle::StorageHandle;
use crate::models::{CachedPeerRecord, DcEndpointRecord, NamespaceRecord};
use crate::queries::{query_all_namespaces, query_dc_endpoints, query_peers, query_updates_state};
use crate::secrets::{
    AccountCredentials, SecretStore, decode_auth_keys_b64, derive_argon2_key, encode_auth_keys_b64,
    run_secret_blocking,
};
use crate::writer::{PreparedNamespaceImport, PreparedSessionMeta};

/// Native backup JSON bundle format version.
pub const BACKUP_BUNDLE_VERSION: u32 = 1;

/// Default hard cap on uncompressed `.backup.tdln` archive payload (64 MiB).
pub const MAX_BACKUP_UNCOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Header magic written at byte 0 of encrypted `.backup.tdln.enc` archives.
const ENCRYPTED_BACKUP_MAGIC: &[u8; 8] = b"TDLNBK01";
const LEGACY_ENCRYPTED_BACKUP_MAGIC: &[u8; 8] = b"TDLBK1\0\0";
const ENCRYPTED_BACKUP_HEADER_LEN: usize = 8 + 32 + 12; // magic(8) + salt(32) + nonce(12)
const ENCRYPTED_BACKUP_TAG_LEN: usize = 16;

/// Returns `true` if `prefix` matches the encrypted `.backup.tdln.enc` magic (or legacy `TDLBK1\0\0`).
pub fn has_encrypted_backup_magic(prefix: &[u8; 8]) -> bool {
    prefix == ENCRYPTED_BACKUP_MAGIC || prefix == LEGACY_ENCRYPTED_BACKUP_MAGIC
}

/// Options controlling `.backup.tdln` / `.backup.tdln.enc` archive creation.
#[derive(Clone, Default)]
pub struct BackupOptions {
    /// Optional passphrase producing an `Argon2id` + `ChaCha20Poly1305` encrypted `.backup.tdln.enc` envelope.
    pub passphrase: Option<Zeroizing<String>>,
    /// Zstd compression level (`0` uses zstd default `3`; `1..=22` explicit).
    pub compression_level: i32,
}

impl fmt::Debug for BackupOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackupOptions")
            .field("encrypted", &self.passphrase.is_some())
            .field("compression_level", &self.compression_level)
            .finish()
    }
}

/// Summary of namespaces, sessions, and peers restored by [`BackupManager::import_bundle`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverReport {
    pub namespaces_imported: Vec<Namespace>,
    pub sessions_imported: usize,
    pub peers_imported: usize,
}

/// Native TDL Next JSON backup bundle serialized inside `.backup.tdln` / `.backup.tdln.enc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceBackupBundle {
    pub version: u32,
    pub namespaces: BTreeMap<String, NamespaceBackupEntry>,
}

/// Full per-namespace snapshot combining [`crate::NamespaceRecord`], [`AccountCredentials`],
/// DC endpoints, updates state, and cached peers.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceBackupEntry {
    pub app_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_password: Option<String>,
    pub home_dc: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_name: Option<String>,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub dc_auth_keys_b64: BTreeMap<i32, String>,
    #[serde(default)]
    pub dc_endpoints: Vec<DcEndpointRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updates_state: Option<SnapshotUpdatesState>,
    #[serde(default)]
    pub peers: Vec<CachedPeerRecord>,
}

impl fmt::Debug for NamespaceBackupEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key_dcs: Vec<i32> = self.dc_auth_keys_b64.keys().copied().collect();
        f.debug_struct("NamespaceBackupEntry")
            .field("app_kind", &self.app_kind)
            .field("api_id", &self.api_id)
            .field("app_hash", &self.app_hash.as_ref().map(|_| "[REDACTED]"))
            .field(
                "proxy_password",
                &self.proxy_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field("home_dc", &self.home_dc)
            .field("user_id", &self.user_id)
            .field("username", &self.username)
            .field("first_name", &self.first_name)
            .field("last_name", &self.last_name)
            .field("is_bot", &self.is_bot)
            .field("dc_auth_key_dcs", &key_dcs)
            .field("dc_endpoints_count", &self.dc_endpoints.len())
            .field("has_updates_state", &self.updates_state.is_some())
            .field("peers_count", &self.peers.len())
            .finish()
    }
}

impl Drop for NamespaceBackupEntry {
    fn drop(&mut self) {
        if let Some(ref mut hash) = self.app_hash {
            hash.zeroize();
        }
        if let Some(ref mut pw) = self.proxy_password {
            pw.zeroize();
        }
        for v in self.dc_auth_keys_b64.values_mut() {
            v.zeroize();
        }
    }
}

/// Native `.backup.tdln` / `.backup.tdln.enc` exporter, importer, and archive codec.
#[derive(Debug, Clone, Copy, Default)]
pub struct BackupManager;

impl BackupManager {
    /// Parses and validates a UTF-8 JSON [`NamespaceBackupBundle`].
    pub fn parse_bundle_json(json_bytes: &[u8]) -> Result<NamespaceBackupBundle, StorageError> {
        let bundle: NamespaceBackupBundle = serde_json::from_slice(json_bytes)
            .map_err(|e| StorageError::BackupFormat(format!("invalid backup JSON: {e}")))?;
        if bundle.version != BACKUP_BUNDLE_VERSION {
            return Err(StorageError::BackupFormat(format!(
                "unsupported backup bundle version {} (expected {})",
                bundle.version, BACKUP_BUNDLE_VERSION
            )));
        }
        Ok(bundle)
    }

    /// Serializes a [`NamespaceBackupBundle`] into UTF-8 JSON bytes.
    pub fn encode_bundle_json(bundle: &NamespaceBackupBundle) -> Result<Vec<u8>, StorageError> {
        if bundle.version != BACKUP_BUNDLE_VERSION {
            return Err(StorageError::BackupFormat(format!(
                "unsupported backup bundle version {} (expected {})",
                bundle.version, BACKUP_BUNDLE_VERSION
            )));
        }
        serde_json::to_vec(bundle)
            .map_err(|e| StorageError::BackupFormat(format!("failed to encode backup JSON: {e}")))
    }

    /// Reads a `.backup.tdln` (raw zstd) or encrypted `.backup.tdln.enc` archive
    /// with strict bounded zstd decompression (`max_uncompressed_bytes`).
    pub fn read_backup(
        path: &Path,
        passphrase: Option<&str>,
        max_uncompressed_bytes: usize,
    ) -> Result<NamespaceBackupBundle, StorageError> {
        let meta = symlink_metadata_stable(path)?;
        if meta.file_type().is_symlink() {
            return Err(StorageError::UnsafePath(format!(
                "refusing symlink at '{}'",
                path.display()
            )));
        }
        if !meta.is_file() {
            return Err(StorageError::BackupFormat(format!(
                "backup '{}' is not a regular file",
                path.display()
            )));
        }

        let cap_bytes = max_uncompressed_bytes.min(MAX_BACKUP_UNCOMPRESSED_BYTES);
        let mut file = File::open(path)?;
        let mut prefix = [0u8; 8];
        let mut n = 0usize;
        while n < prefix.len() {
            match file.read(&mut prefix[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }

        if n == 8 && has_encrypted_backup_magic(&prefix) {
            let pass = passphrase
                .filter(|s| !s.is_empty())
                .ok_or(StorageError::BackupAuthFailed)?;
            let total_hdr_rest = ENCRYPTED_BACKUP_HEADER_LEN - prefix.len();
            let max_encrypted_rest =
                (total_hdr_rest + zstd::compress_bound(cap_bytes) + ENCRYPTED_BACKUP_TAG_LEN)
                    .max(cap_bytes + 1024);
            let mut rest = Vec::new();
            file.by_ref()
                .take((max_encrypted_rest as u64).saturating_add(1))
                .read_to_end(&mut rest)?;
            if rest.len() > max_encrypted_rest {
                return Err(StorageError::BackupTooLarge {
                    limit_bytes: cap_bytes,
                });
            }
            if rest.len() < total_hdr_rest + ENCRYPTED_BACKUP_TAG_LEN {
                return Err(StorageError::BackupAuthFailed);
            }
            let salt = &rest[0..32];
            let nonce_bytes = &rest[32..44];
            let ciphertext = &rest[44..];
            let key = derive_argon2_key(pass.as_bytes(), salt)?;
            let cipher = ChaCha20Poly1305::new(&Key::from(*key));
            let mut nonce_arr = [0u8; 12];
            nonce_arr.copy_from_slice(nonce_bytes);
            let nonce = Nonce::from(nonce_arr);
            let aad = encrypted_backup_aad(&prefix, salt);
            let compressed = Zeroizing::new(
                cipher
                    .decrypt(
                        &nonce,
                        Payload {
                            msg: ciphertext,
                            aad: &aad,
                        },
                    )
                    .map_err(|_| StorageError::BackupAuthFailed)?,
            );
            decompress_bounded_zstd(std::io::Cursor::new(&compressed[..]), cap_bytes)
        } else {
            file.seek(SeekFrom::Start(0))?;
            decompress_bounded_zstd(file, cap_bytes)
        }
    }

    /// Writes a backup archive atomically with `0o600` permissions (`0o700` parent dir).
    /// The uncompressed JSON must fit within the reader's [`MAX_BACKUP_UNCOMPRESSED_BYTES`] limit.
    pub fn write_backup(
        bundle: &NamespaceBackupBundle,
        dst: &Path,
        options: &BackupOptions,
    ) -> Result<(), StorageError> {
        let json = Zeroizing::new(Self::encode_bundle_json(bundle)?);
        if json.len() > MAX_BACKUP_UNCOMPRESSED_BYTES {
            return Err(StorageError::BackupTooLarge {
                limit_bytes: MAX_BACKUP_UNCOMPRESSED_BYTES,
            });
        }
        let level = if options.compression_level == 0 {
            3
        } else {
            options.compression_level.clamp(1, 22)
        };
        let compressed = Zeroizing::new(
            zstd::bulk::compress(&json, level)
                .map_err(|e| StorageError::Io(format!("zstd compression failed: {e}")))?,
        );

        if let Some(ref pass) = options.passphrase {
            if pass.trim().is_empty() {
                return Err(StorageError::BackupAuthFailed);
            }
            let mut salt = [0u8; 32];
            let mut nonce_bytes = [0u8; 12];
            getrandom::fill(&mut salt)
                .map_err(|e| StorageError::Io(format!("CSPRNG failed: {e}")))?;
            getrandom::fill(&mut nonce_bytes)
                .map_err(|e| StorageError::Io(format!("CSPRNG failed: {e}")))?;
            let key = derive_argon2_key(pass.as_bytes(), &salt)?;
            let cipher = ChaCha20Poly1305::new(&Key::from(*key));
            let nonce = Nonce::from(nonce_bytes);
            let aad = encrypted_backup_aad(ENCRYPTED_BACKUP_MAGIC, &salt);
            let ciphertext = cipher
                .encrypt(
                    &nonce,
                    Payload {
                        msg: &compressed,
                        aad: &aad,
                    },
                )
                .map_err(|_| StorageError::BackupAuthFailed)?;

            let mut out = Vec::with_capacity(ENCRYPTED_BACKUP_HEADER_LEN + ciphertext.len());
            out.extend_from_slice(ENCRYPTED_BACKUP_MAGIC);
            out.extend_from_slice(&salt);
            out.extend_from_slice(&nonce_bytes);
            out.extend_from_slice(&ciphertext);
            atomic_write_user_file(dst, &out)
        } else {
            atomic_write_user_file(dst, &compressed)
        }
    }

    /// Exports all namespaces from SQLite + [`SecretStore`] into a [`NamespaceBackupBundle`].
    pub async fn export_bundle(
        storage: &StorageHandle,
        secrets: &SecretStore,
    ) -> Result<NamespaceBackupBundle, StorageError> {
        let namespaces = storage
            .read_snapshot(|conn| {
                let mut rows = Vec::new();
                for record in query_all_namespaces(conn)? {
                    let ns = record.namespace.to_string();
                    let dc_endpoints = query_dc_endpoints(conn, &ns)?;
                    let updates_state = query_updates_state(conn, &ns)?;
                    let peers = query_peers(conn, &ns)?;
                    rows.push((record, dc_endpoints, updates_state, peers));
                }
                Ok(rows)
            })
            .await?;
        let ns_list: Vec<Namespace> = namespaces
            .iter()
            .map(|(record, ..)| record.namespace.clone())
            .collect();
        let secrets_export = secrets.clone();
        let mut creds_by_ns = run_secret_blocking(move || {
            let mut loaded = BTreeMap::new();
            for ns in ns_list {
                match secrets_export.load_account(&ns) {
                    Ok(c) => {
                        loaded.insert(ns, c);
                    }
                    Err(StorageError::SecretNotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(loaded)
        })
        .await?;

        let mut entries = BTreeMap::new();

        for (ns_rec, dc_endpoints, updates_state, peers) in namespaces {
            let ns = &ns_rec.namespace;
            let creds_opt = creds_by_ns.remove(ns);

            let mut dc_auth_keys_b64 = BTreeMap::new();
            let mut app_hash = None;
            let mut proxy_password = None;
            let mut api_id = ns_rec.api_id;
            let mut user_id = ns_rec.user_id;

            if let Some(ref creds) = creds_opt {
                if api_id.is_none() && creds.app_id > 0 {
                    api_id = Some(creds.app_id);
                }
                if user_id.is_none() {
                    user_id = creds.user_id;
                }
                if !creds.app_hash.trim().is_empty() {
                    app_hash = Some(creds.app_hash.as_str().to_string());
                }
                proxy_password = creds
                    .proxy_password
                    .as_ref()
                    .map(|p| p.as_str().to_string());
                dc_auth_keys_b64 = encode_auth_keys_b64(&creds.dc_auth_keys);
            }

            entries.insert(
                ns.to_string(),
                NamespaceBackupEntry {
                    app_kind: ns_rec.app_kind,
                    api_id,
                    app_hash,
                    proxy_password,
                    home_dc: ns_rec.home_dc,
                    user_id,
                    username: ns_rec.username,
                    first_name: ns_rec.first_name,
                    last_name: ns_rec.last_name,
                    is_bot: ns_rec.is_bot,
                    dc_auth_keys_b64,
                    dc_endpoints,
                    updates_state,
                    peers,
                },
            );
        }

        Ok(NamespaceBackupBundle {
            version: BACKUP_BUNDLE_VERSION,
            namespaces: entries,
        })
    }

    /// Validates and imports a backup into SQLite and the [`SecretStore`]. Once started,
    /// applying the import or rolling back its secret writes continues even if the caller
    /// stops waiting.
    ///
    /// Stages and validates all entries in memory before mutating either [`SecretStore`] or SQLite,
    /// rolling back [`SecretStore`] snapshots on any SQLite failure.
    pub async fn import_bundle(
        storage: &StorageHandle,
        secrets: &SecretStore,
        bundle: &NamespaceBackupBundle,
        now_ms: i64,
    ) -> Result<RecoverReport, StorageError> {
        let staged = stage_bundle_import(bundle)?;
        let storage = storage.clone();
        let secrets = secrets.clone();
        let rt = tokio::runtime::Handle::current();
        run_secret_blocking(move || {
            let mut report = RecoverReport::default();
            let mut rollback_snapshots: Vec<(Namespace, Option<AccountCredentials>)> = Vec::new();
            let mut prepared_items: Vec<PreparedNamespaceImport> = Vec::with_capacity(staged.len());

            for item in staged {
                let namespace = item.namespace;
                report.peers_imported += item.peers.len();
                report.namespaces_imported.push(namespace.clone());
                let prepared = if let Some(creds) = item.credentials {
                    match secrets.store_account_returning_previous(&creds) {
                        Ok(prev) => rollback_snapshots.push((namespace.clone(), prev)),
                        Err(e) => {
                            rollback_secrets(&secrets, rollback_snapshots);
                            return Err(e);
                        }
                    }
                    report.sessions_imported += 1;
                    PreparedNamespaceImport::WithSession {
                        session: PreparedSessionMeta {
                            app_kind: item.app_kind,
                            api_id: item.api_id,
                            home_dc: item.home_dc,
                            user_id: item.user_id,
                            username: item.username,
                            first_name: item.first_name,
                            last_name: item.last_name,
                            is_bot: item.is_bot,
                            overwrite_profile_fields: true,
                            secret_ref: secrets.secret_ref_for(&namespace),
                            dc_endpoints: item.dc_endpoints,
                            updates_state: item.updates_state.unwrap_or_default(),
                        },
                        namespace,
                        peers: item.peers,
                    }
                } else {
                    match secrets.delete_account_returning_previous(&namespace) {
                        Ok(prev) => {
                            if prev.is_some() {
                                rollback_snapshots.push((namespace.clone(), prev));
                            }
                        }
                        Err(e) => {
                            rollback_secrets(&secrets, rollback_snapshots);
                            return Err(e);
                        }
                    }
                    PreparedNamespaceImport::WithoutSession {
                        record: NamespaceRecord {
                            namespace,
                            app_kind: item.app_kind,
                            api_id: item.api_id,
                            home_dc: item.home_dc,
                            user_id: item.user_id,
                            username: item.username,
                            first_name: item.first_name,
                            last_name: item.last_name,
                            is_bot: item.is_bot,
                            secret_ref: None,
                            created_at_ms: now_ms,
                            updated_at_ms: now_ms,
                        },
                        dc_endpoints: item.dc_endpoints,
                        peers: item.peers,
                        updates_state: item.updates_state,
                    }
                };
                prepared_items.push(prepared);
            }

            // Keep the writer reply and rollback with the blocking vault writes on cancellation.
            if let Err(err) = rt.block_on(storage.import_prepared_atomic(prepared_items, now_ms)) {
                rollback_secrets(&secrets, rollback_snapshots);
                return Err(err);
            }
            Ok(report)
        })
        .await
    }
}

struct StagedNamespaceImport {
    namespace: Namespace,
    app_kind: String,
    api_id: Option<i32>,
    home_dc: i32,
    user_id: Option<i64>,
    username: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    is_bot: bool,
    credentials: Option<AccountCredentials>,
    dc_endpoints: Vec<DcEndpointRecord>,
    peers: Vec<CachedPeerRecord>,
    updates_state: Option<SnapshotUpdatesState>,
}

fn stage_bundle_import(
    bundle: &NamespaceBackupBundle,
) -> Result<Vec<StagedNamespaceImport>, StorageError> {
    if bundle.version != BACKUP_BUNDLE_VERSION {
        return Err(StorageError::BackupFormat(format!(
            "unsupported backup bundle version {} (expected {})",
            bundle.version, BACKUP_BUNDLE_VERSION
        )));
    }

    let mut staged = Vec::with_capacity(bundle.namespaces.len());
    for (ns_name, entry) in &bundle.namespaces {
        let namespace = Namespace::new(ns_name)?;
        if entry.home_dc <= 0 {
            return Err(StorageError::BackupFormat(format!(
                "invalid home_dc {} for namespace '{namespace}'",
                entry.home_dc
            )));
        }

        let context = format!(" for namespace '{namespace}'");
        for ep in &entry.dc_endpoints {
            ep.parse_addrs(&context, StorageError::BackupFormat)?;
        }

        let has_secrets = !entry.dc_auth_keys_b64.is_empty()
            || entry.app_hash.is_some()
            || entry.proxy_password.is_some();

        let (app_kind, api_id, credentials) =
            resolve_profile_and_credentials(&namespace, entry, has_secrets)?;

        staged.push(StagedNamespaceImport {
            namespace,
            app_kind,
            api_id,
            home_dc: entry.home_dc,
            user_id: entry.user_id,
            username: entry.username.clone(),
            first_name: entry.first_name.clone(),
            last_name: entry.last_name.clone(),
            is_bot: entry.is_bot,
            credentials,
            dc_endpoints: entry.dc_endpoints.clone(),
            peers: entry.peers.clone(),
            updates_state: entry.updates_state.clone(),
        });
    }

    Ok(staged)
}

fn resolve_profile_and_credentials(
    namespace: &Namespace,
    entry: &NamespaceBackupEntry,
    has_secrets: bool,
) -> Result<(String, Option<i32>, Option<AccountCredentials>), StorageError> {
    let profile = match entry.app_kind.as_str() {
        kind @ ("builtin" | "desktop") => {
            if let Some(id) = entry.api_id
                && id <= 0
            {
                return Err(StorageError::BackupFormat(format!(
                    "invalid api_id {id} for {kind} namespace '{namespace}'"
                )));
            }
            if kind == "builtin" {
                AppProfile::builtin()
            } else {
                AppProfile::desktop()
            }
        }
        "custom" => {
            let id = entry.api_id.ok_or_else(|| {
                StorageError::BackupFormat(format!(
                    "custom namespace '{namespace}' requires api_id"
                ))
            })?;
            if has_secrets {
                let hash = entry.app_hash.as_deref().ok_or_else(|| {
                    StorageError::BackupFormat(format!(
                        "custom namespace '{namespace}' with credentials requires app_hash"
                    ))
                })?;
                AppProfile::custom(id, hash)?
            } else {
                if id <= 0 {
                    return Err(StorageError::BackupFormat(format!(
                        "api_id must be positive for namespace '{namespace}', got {id}"
                    )));
                }
                let hash = entry
                    .app_hash
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("placeholder");
                AppProfile::custom(id, hash)?
            }
        }
        other => {
            return Err(StorageError::BackupFormat(format!(
                "unsupported app_kind '{other}' for namespace '{namespace}'"
            )));
        }
    };

    let app_kind = profile.kind_label().to_string();
    let api_id = entry.api_id.or_else(|| Some(profile.api_id()));

    if !has_secrets {
        return Ok((app_kind, api_id, None));
    }

    let dc_auth_keys = decode_auth_keys_b64(
        &entry.dc_auth_keys_b64,
        &format!(" in namespace '{namespace}'"),
        StorageError::BackupFormat,
    )?;

    let app_hash = Zeroizing::new(
        entry
            .app_hash
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| profile.api_hash())
            .to_string(),
    );
    let app_id = entry
        .api_id
        .filter(|&id| id > 0)
        .unwrap_or_else(|| profile.api_id());
    let proxy_password = entry
        .proxy_password
        .as_ref()
        .map(|pw| Zeroizing::new(pw.clone()));

    Ok((
        app_kind.clone(),
        Some(app_id),
        Some(AccountCredentials {
            namespace: namespace.clone(),
            user_id: entry.user_id,
            app_id,
            app_hash,
            app_kind,
            dc_auth_keys,
            proxy_password,
        }),
    ))
}

fn encrypted_backup_aad(magic: &[u8; 8], salt: &[u8]) -> [u8; 40] {
    let mut aad = [0u8; 40];
    aad[..8].copy_from_slice(magic);
    aad[8..].copy_from_slice(salt);
    aad
}

fn rollback_secrets(
    secrets: &SecretStore,
    snapshots: Vec<(Namespace, Option<AccountCredentials>)>,
) {
    for (ns, prev) in snapshots.into_iter().rev() {
        if let Err(rb_err) = secrets.restore_account(&ns, prev) {
            tracing::warn!(
                %ns,
                error = %rb_err,
                "failed to roll back SecretStore after import_bundle failure"
            );
        }
    }
}

fn decompress_bounded_zstd<R: Read>(
    reader: R,
    max_bytes: usize,
) -> Result<NamespaceBackupBundle, StorageError> {
    let decoder = zstd::stream::Decoder::new(reader)
        .map_err(|e| StorageError::BackupFormat(format!("invalid zstd stream: {e}")))?;
    let mut buf = Zeroizing::new(Vec::new());
    decoder
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| StorageError::BackupFormat(format!("zstd decompression failed: {e}")))?;
    if buf.len() > max_bytes {
        return Err(StorageError::BackupTooLarge {
            limit_bytes: max_bytes,
        });
    }
    BackupManager::parse_bundle_json(&buf)
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::task::Poll;
    use std::time::Duration;

    use super::*;
    use crate::SecretBackendMode;
    use crate::fs_sec::open_secure_rw;

    #[tokio::test]
    async fn canceled_import_finishes_vault_and_sqlite_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open_in_dir(dir.path())
            .await
            .expect("open storage");
        let secrets = SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly)
            .expect("open vault");
        let lock = open_secure_rw(&dir.path().join("vault.lock")).expect("open lock file");
        lock.lock().expect("hold vault lock");
        let ns = Namespace::new("restored").expect("namespace");
        let bundle = BackupManager::parse_bundle_json(
            br#"{
            "version": 1,
            "namespaces": {
                "restored": {
                    "app_kind": "custom", "api_id": 123456, "app_hash": "fixture-hash", "home_dc": 1
                }
            }
        }"#,
        )
        .expect("parse fixture");
        let mut import = Box::pin(BackupManager::import_bundle(
            &storage, &secrets, &bundle, 100,
        ));
        poll_fn(|cx| {
            assert!(
                import.as_mut().poll(cx).is_pending(),
                "vault lock must block import"
            );
            Poll::Ready(())
        })
        .await;
        drop(import);
        lock.unlock().expect("release vault lock");
        let committed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(record) = storage.get_namespace(&ns).await.expect("read namespace") {
                    break record;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let creds = secrets.load_account(&ns).expect("background vault write");
        let record = committed
            .expect("SQLite must commit after the vault write despite the canceled caller");
        assert_eq!(record.api_id, Some(creds.app_id));
        assert_eq!(record.secret_ref, Some(secrets.secret_ref_for(&ns)));
        storage.shutdown().await.expect("shutdown");
    }

    #[test]
    fn write_backup_preserves_parent_dir_mode_and_allows_symlinked_parent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_dir = dir.path().join("exports");
        std::fs::create_dir(&out_dir).expect("mkdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&out_dir, std::fs::Permissions::from_mode(0o755))
                .expect("chmod 755");
        }
        let bundle = BackupManager::parse_bundle_json(br#"{"version": 1, "namespaces": {}}"#)
            .expect("bundle");
        let opts = BackupOptions::default();
        let dst = out_dir.join("out.backup.tdln");
        BackupManager::write_backup(&bundle, &dst, &opts).expect("write backup");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let parent_mode = std::fs::metadata(&out_dir)
                .expect("parent meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(parent_mode, 0o755, "parent dir mode must not be tightened");
            let file_mode = std::fs::metadata(&dst)
                .expect("file meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "backup file must remain 0600");

            let sym_dir = dir.path().join("tmp-link");
            std::os::unix::fs::symlink(&out_dir, &sym_dir).expect("symlink dir");
            let sym_dst = sym_dir.join("via-symlink.backup.tdln");
            BackupManager::write_backup(&bundle, &sym_dst, &opts)
                .expect("symlinked ancestor dir must be allowed");

            let sym_file = out_dir.join("target-link.backup.tdln");
            std::os::unix::fs::symlink(&dst, &sym_file).expect("symlink file");
            assert!(
                BackupManager::write_backup(&bundle, &sym_file, &opts).is_err(),
                "symlink at target file must still be rejected"
            );
        }
    }
}
