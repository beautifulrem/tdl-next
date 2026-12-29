mod codec;
mod quarantine;

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tdl_core::{AppProfile, Namespace};
use tdl_protocol::SnapshotUpdatesState;
use zeroize::{Zeroize as _, Zeroizing};

use codec::validate_bundle_version;
pub use codec::{BACKUP_BUNDLE_VERSION, MAX_BACKUP_UNCOMPRESSED_BYTES, has_encrypted_backup_magic};
pub use quarantine::{QuarantineDir, check_sqlite_file_header};

use crate::error::StorageError;
use crate::handle::StorageHandle;
use crate::models::{CachedPeerRecord, DcEndpointRecord, NamespaceRecord};
use crate::queries::{query_all_namespaces, query_dc_endpoints, query_peers, query_updates_state};
use crate::secrets::{
    AccountCredentials, AccountScope, PreviousAccountPayload, PriorAuthKeys, SecretStore,
    decode_auth_keys_b64, encode_auth_keys_b64, run_secret_blocking,
};
use crate::writer::{PreparedSession, SessionWrite};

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quarantined_paths: Vec<PathBuf>,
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
        let (secrets_export, _cancel_wait) = secrets.scoped_lock_wait();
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
            let loaded = sec.bound_accounts(
                namespaces.iter().map(|(record, ..)| record),
                AccountScope::Backup,
            )?;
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

    /// Validates all entries in a [`NamespaceBackupBundle`] in memory without opening or
    /// modifying local SQLite or secret stores.
    pub fn validate_bundle(bundle: &NamespaceBackupBundle) -> Result<(), StorageError> {
        stage_bundle_import(bundle, 0).map(|_| ())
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
        Self::import_bundle_with_quarantine(storage, secrets, bundle, now_ms, None).await
    }

    /// Like [`Self::import_bundle`], and when `quarantine` is `Some`, quarantines a corrupted
    /// local `EncryptedFile` vault (and corrupt `vault.key` if keyfile validation fails) under
    /// the exclusive `vault.lock` before importing.
    pub async fn import_bundle_with_quarantine(
        storage: &StorageHandle,
        secrets: &SecretStore,
        bundle: &NamespaceBackupBundle,
        now_ms: i64,
        quarantine: Option<QuarantineDir>,
    ) -> Result<RecoverReport, StorageError> {
        let staged = stage_bundle_import(bundle, now_ms)?;
        let storage = storage.clone();
        let secrets = secrets.clone();
        let rt = tokio::runtime::Handle::current();
        run_secret_blocking(move || {
            let sec = secrets.lock_exclusive()?;
            let mut quarantine = quarantine;
            if let Some(ref mut q) = quarantine {
                sec.quarantine_corrupt_vault_if_needed(q)?;
            }
            let mut report = RecoverReport::default();
            let mut rollback_snapshots = Vec::with_capacity(staged.len());
            // The blocking job keeps the lock until the writer replies and any
            // compensating writes have finished, even when the caller cancels.
            let apply = || {
                let mut sessions = Vec::with_capacity(staged.len());
                for StagedNamespaceImport {
                    mut session,
                    credentials,
                } in staged
                {
                    let record = &mut session.record;
                    let ns = &record.namespace;
                    if let Some(creds) = credentials {
                        let prev = sec.store_account_returning_previous(&creds)?;
                        if let Some(old) = &prev {
                            session.prior_keys = old.compare_keys(&creds);
                        }
                        rollback_snapshots.push((ns.clone(), prev));
                        record.secret_ref = Some(secrets.secret_ref_for(ns));
                        if creds.has_home_dc_key(record.home_dc) {
                            report.sessions_imported += 1;
                        }
                    } else if let Some(prev) = sec.delete_account_returning_previous(ns)? {
                        rollback_snapshots.push((ns.clone(), Some(prev)));
                    }
                    report.peers_imported += session.peers.len();
                    report.namespaces_imported.push(ns.clone());
                    sessions.push(session);
                }
                rt.block_on(storage.import_prepared_atomic(sessions))
            };
            apply().map_err(|err| {
                err.with_secret_rollback(rollback_secrets(rollback_snapshots, |ns, prev| {
                    sec.restore_account(ns, prev)
                }))
            })?;
            if let Some(q) = quarantine {
                report.quarantined_paths = q.into_paths();
            }
            Ok(report)
        })
        .await
    }
}

struct StagedNamespaceImport {
    session: PreparedSession,
    credentials: Option<AccountCredentials>,
}

type RollbackSnapshot = (Namespace, Option<PreviousAccountPayload>);

fn stage_bundle_import(
    bundle: &NamespaceBackupBundle,
    now_ms: i64,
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

        let mut record = NamespaceRecord::new(namespace, app_kind, api_id, entry.home_dc, now_ms);
        record.user_id = entry.user_id;
        record.username.clone_from(&entry.username);
        record.first_name.clone_from(&entry.first_name);
        record.last_name.clone_from(&entry.last_name);
        record.is_bot = entry.is_bot;
        // Restore an empty updates state for credential-backed accounts. A
        // metadata-only entry with no state must clear any previous state.
        let updates_state = entry.updates_state.clone().or_else(|| {
            credentials
                .as_ref()
                .map(|_| SnapshotUpdatesState::default())
        });
        staged.push(StagedNamespaceImport {
            session: PreparedSession {
                record,
                mode: SessionWrite::Restore,
                prior_keys: PriorAuthKeys::Absent,
                dc_endpoints: entry.dc_endpoints.clone(),
                peers: entry.peers.clone(),
                updates_state,
            },
            credentials,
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
    snapshots: Vec<RollbackSnapshot>,
    mut restore_account: impl FnMut(
        &Namespace,
        Option<PreviousAccountPayload>,
    ) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let mut result = Ok(());
    for (ns, prev) in snapshots.into_iter().rev() {
        // Always restore every namespace, even if an earlier restore failed.
        let restore = restore_account(&ns, prev).inspect_err(|err| {
            tracing::warn!(%ns, error = %err, "failed to restore account after import error");
        });
        result = result.and(restore);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_attempts_every_namespace_in_reverse_order_and_reports_first_failure() {
        let snapshots =
            ["one", "two", "three"].map(|name| (Namespace::new(name).expect("namespace"), None));
        let mut restored = Vec::new();
        let result = rollback_secrets(Vec::from(snapshots), |ns, _| {
            restored.push(ns.to_string());
            match ns.as_str() {
                "one" => Ok(()),
                _ => Err(StorageError::Io(ns.to_string())),
            }
        });
        assert_eq!(restored, ["three", "two", "one"]);
        assert_eq!(result, Err(StorageError::Io("three".into())));
    }
}
