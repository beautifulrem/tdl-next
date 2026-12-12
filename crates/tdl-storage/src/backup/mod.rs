mod codec;

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use tdl_core::{AppProfile, Namespace};
use tdl_protocol::SnapshotUpdatesState;
use zeroize::{Zeroize as _, Zeroizing};

use codec::validate_bundle_version;
pub use codec::{BACKUP_BUNDLE_VERSION, MAX_BACKUP_UNCOMPRESSED_BYTES, has_encrypted_backup_magic};

use crate::error::StorageError;
use crate::handle::StorageHandle;
use crate::models::{CachedPeerRecord, DcEndpointRecord, NamespaceRecord};
use crate::queries::{query_all_namespaces, query_dc_endpoints, query_peers, query_updates_state};
use crate::secrets::{
    AccountCredentials, ExclusiveSecretGuard, SecretStore, decode_auth_keys_b64,
    encode_auth_keys_b64, run_secret_blocking,
};
use crate::writer::{PreparedNamespaceImport, PreparedSessionMeta};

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
    /// Exports all namespaces from SQLite + [`SecretStore`] into a [`NamespaceBackupBundle`].
    pub async fn export_bundle(
        storage: &StorageHandle,
        secrets: &SecretStore,
    ) -> Result<NamespaceBackupBundle, StorageError> {
        let storage = storage.clone();
        let secrets_export = secrets.clone();
        let (namespaces, mut creds_by_ns) = run_secret_blocking(move || {
            let sec = secrets_export.lock_shared()?;
            let namespaces = storage.read_snapshot_blocking(|conn| {
                let mut rows = Vec::new();
                for record in query_all_namespaces(conn)? {
                    let ns = record.namespace.to_string();
                    let dc_endpoints = query_dc_endpoints(conn, &ns)?;
                    let updates_state = query_updates_state(conn, &ns)?;
                    let peers = query_peers(conn, &ns)?;
                    rows.push((record, dc_endpoints, updates_state, peers));
                }
                Ok(rows)
            })?;
            let mut loaded = BTreeMap::new();
            for (record, ..) in &namespaces {
                match sec.load_account(&record.namespace) {
                    Ok(c) => {
                        loaded.insert(record.namespace.clone(), c);
                    }
                    Err(StorageError::SecretNotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok((namespaces, loaded))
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
            let sec = secrets.lock_exclusive()?;
            let mut report = RecoverReport::default();
            let mut rollback_snapshots: Vec<(
                Namespace,
                Option<crate::secrets::PreviousAccountPayload>,
            )> = Vec::new();
            let mut prepared_items: Vec<PreparedNamespaceImport> = Vec::with_capacity(staged.len());

            for item in staged {
                let namespace = item.namespace;
                report.peers_imported += item.peers.len();
                report.namespaces_imported.push(namespace.clone());
                let prepared = if let Some(creds) = item.credentials {
                    let (auth_keys_replaced, preserved_prior_auth_keys) =
                        match sec.store_account_returning_previous(&creds) {
                            Ok(prev) => {
                                let replaced = prev
                                    .as_ref()
                                    .is_some_and(|p| p.auth_keys_replaced_by(&creds));
                                let preserved = prev
                                    .as_ref()
                                    .is_some_and(|p| p.auth_keys_preserved_by(&creds));
                                rollback_snapshots.push((namespace.clone(), prev));
                                (replaced, preserved)
                            }
                            Err(e) => {
                                rollback_secrets(&sec, rollback_snapshots);
                                return Err(e);
                            }
                        };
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
                            mode: crate::writer::SessionWrite::Restore,
                            auth_keys_replaced,
                            preserved_prior_auth_keys,
                            secret_ref: secrets.secret_ref_for(&namespace),
                            dc_endpoints: item.dc_endpoints,
                            updates_state: item.updates_state.unwrap_or_default(),
                        },
                        namespace,
                        peers: item.peers,
                    }
                } else {
                    match sec.delete_account_returning_previous(&namespace) {
                        Ok(prev) => {
                            if prev.is_some() {
                                rollback_snapshots.push((namespace.clone(), prev));
                            }
                        }
                        Err(e) => {
                            rollback_secrets(&sec, rollback_snapshots);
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
                rollback_secrets(&sec, rollback_snapshots);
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
    validate_bundle_version(bundle.version)?;

    let mut staged = Vec::with_capacity(bundle.namespaces.len());
    for (ns_name, entry) in &bundle.namespaces {
        let namespace = Namespace::new(ns_name).map_err(|e| {
            StorageError::BackupFormat(format!("invalid namespace '{ns_name}': {e}"))
        })?;
        if entry.home_dc <= 0 {
            return Err(StorageError::BackupFormat(format!(
                "invalid home_dc {} for namespace '{namespace}'",
                entry.home_dc
            )));
        }

        let context = format!(" for namespace '{namespace}'");
        let mut seen_dc_ids = HashSet::with_capacity(entry.dc_endpoints.len());
        for ep in &entry.dc_endpoints {
            if ep.dc_id == 0 || ep.dc_id == i32::MIN {
                return Err(StorageError::BackupFormat(format!(
                    "invalid dc_id {}{context}",
                    ep.dc_id
                )));
            }
            if !seen_dc_ids.insert(ep.dc_id) {
                return Err(StorageError::BackupFormat(format!(
                    "duplicate dc_id {}{context}",
                    ep.dc_id
                )));
            }
            let addrs = ep.parse_addrs(&context, StorageError::BackupFormat)?;
            if ep.dc_id < 0 && addrs.has_primary_addr() {
                return Err(StorageError::BackupFormat(format!(
                    "negative dc_id {} cannot carry primary addresses{context}",
                    ep.dc_id
                )));
            }
        }
        let mut seen_peers = HashSet::with_capacity(entry.peers.len());
        for peer in &entry.peers {
            if !seen_peers.insert((peer.kind, peer.id)) {
                return Err(StorageError::BackupFormat(format!(
                    "duplicate peer {:?} {}{context}",
                    peer.kind, peer.id
                )));
            }
        }
        if let Some(ref updates_state) = entry.updates_state {
            let mut seen_channels = HashSet::with_capacity(updates_state.channels.len());
            for ch in &updates_state.channels {
                if !seen_channels.insert(ch.id) {
                    return Err(StorageError::BackupFormat(format!(
                        "duplicate channel_id {} in updates_state{context}",
                        ch.id
                    )));
                }
            }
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
            if id <= 0 {
                return Err(StorageError::BackupFormat(format!(
                    "api_id must be positive for namespace '{namespace}', got {id}"
                )));
            }
            if has_secrets {
                let hash = entry.app_hash.as_deref().ok_or_else(|| {
                    StorageError::BackupFormat(format!(
                        "custom namespace '{namespace}' with credentials requires app_hash"
                    ))
                })?;
                AppProfile::custom(id, hash).map_err(|e| {
                    StorageError::BackupFormat(format!(
                        "invalid custom profile for namespace '{namespace}': {e}"
                    ))
                })?
            } else {
                return Ok(("custom".to_string(), Some(id), None));
            }
        }
        other => {
            return Err(StorageError::BackupFormat(format!(
                "unsupported app_kind '{other}' for namespace '{namespace}'"
            )));
        }
    };

    let app_kind = profile.kind_label().to_string();
    let app_id = entry.api_id.unwrap_or_else(|| profile.api_id());

    if !has_secrets {
        return Ok((app_kind, Some(app_id), None));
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

fn rollback_secrets(
    sec: &ExclusiveSecretGuard<'_>,
    snapshots: Vec<(Namespace, Option<crate::secrets::PreviousAccountPayload>)>,
) {
    for (ns, prev) in snapshots.into_iter().rev() {
        if let Err(rb_err) = sec.restore_account(&ns, prev) {
            tracing::warn!(
                %ns,
                error = %rb_err,
                "failed to roll back SecretStore after import_bundle failure"
            );
        }
    }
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

    #[tokio::test]
    async fn import_bundle_rejects_duplicate_keys_before_mutating_secrets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open_in_dir(dir.path())
            .await
            .expect("open storage");
        let secrets = SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly)
            .expect("open vault");
        let ns = Namespace::default();

        let dup_dc_ep = DcEndpointRecord {
            dc_id: 2,
            ipv4: "149.154.167.50:443".to_string(),
            ipv6: "[::]:0".to_string(),
            media_only_addr: None,
            cdn_addr: None,
        };
        let mut dup_dc_entry = NamespaceBackupEntry {
            app_kind: "desktop".to_string(),
            api_id: Some(AppProfile::desktop().api_id()),
            home_dc: 2,
            user_id: Some(42),
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
            dc_endpoints: vec![dup_dc_ep.clone(), dup_dc_ep],
            peers: Vec::new(),
            updates_state: None,
            app_hash: None,
            dc_auth_keys_b64: BTreeMap::from([(
                2,
                encode_auth_keys_b64(&BTreeMap::from([(2, Zeroizing::new([0x11; 256]))]))[&2]
                    .clone(),
            )]),
            proxy_password: None,
        };
        let dup_dc_bundle = NamespaceBackupBundle {
            version: BACKUP_BUNDLE_VERSION,
            namespaces: BTreeMap::from([(ns.to_string(), dup_dc_entry.clone())]),
        };
        let err = BackupManager::import_bundle(&storage, &secrets, &dup_dc_bundle, 100)
            .await
            .expect_err("duplicate dc_id must fail");
        assert!(matches!(err, StorageError::BackupFormat(_)), "got: {err:?}");
        assert!(matches!(
            secrets.load_account(&ns),
            Err(StorageError::SecretNotFound(_))
        ));

        dup_dc_entry.dc_endpoints.truncate(1);
        dup_dc_entry.updates_state = Some(SnapshotUpdatesState {
            channels: vec![
                tdl_protocol::SnapshotChannelState { id: 99, pts: 1 },
                tdl_protocol::SnapshotChannelState { id: 99, pts: 2 },
            ],
            ..SnapshotUpdatesState::default()
        });
        let dup_ch_bundle = NamespaceBackupBundle {
            version: BACKUP_BUNDLE_VERSION,
            namespaces: BTreeMap::from([(ns.to_string(), dup_dc_entry.clone())]),
        };
        let err = BackupManager::import_bundle(&storage, &secrets, &dup_ch_bundle, 100)
            .await
            .expect_err("duplicate channel_id must fail");
        assert!(matches!(err, StorageError::BackupFormat(_)), "got: {err:?}");
        assert!(matches!(
            secrets.load_account(&ns),
            Err(StorageError::SecretNotFound(_))
        ));

        let peer = CachedPeerRecord {
            kind: tdl_protocol::PeerIdKind::User,
            id: 42,
            access_hash: None,
            bot: None,
            is_self: None,
            username: None,
            title: None,
            phone: None,
            contacts_hash: None,
        };
        dup_dc_entry.peers = vec![peer.clone(), peer];
        dup_dc_entry.updates_state = None;
        let dup_peer_bundle = NamespaceBackupBundle {
            version: BACKUP_BUNDLE_VERSION,
            namespaces: BTreeMap::from([(ns.to_string(), dup_dc_entry)]),
        };
        let err = BackupManager::import_bundle(&storage, &secrets, &dup_peer_bundle, 100)
            .await
            .expect_err("duplicate peer must fail");
        assert!(matches!(err, StorageError::BackupFormat(_)), "got: {err:?}");
        assert!(matches!(
            secrets.load_account(&ns),
            Err(StorageError::SecretNotFound(_))
        ));
        storage.shutdown().await.expect("shutdown");
    }
}
