use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

use tdl_core::{AppProfile, Namespace};
use tdl_protocol::{
    SessionSnapshot, SnapshotDcOption, SnapshotPeer, SnapshotUpdatesState, decode_hex_256,
    encode_hex_lower,
};
use zeroize::Zeroizing;

use super::{AccountCredentials, AccountScope, PriorAuthKeys, SecretStore, run_secret_blocking};
use crate::error::StorageError;
use crate::handle::StorageHandle;
use crate::models::{CachedPeerRecord, DcEndpointRecord, NamespaceRecord, SessionRevision};
use crate::queries::query_session_revision;
use crate::queries::{
    query_all_namespaces, query_dc_endpoints, query_namespace, query_peers, query_updates_state,
};
use crate::writer::{PreparedSession, SessionWrite};

/// Non-secret session metadata split out of [`SessionSnapshot`] for SQLite persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionNonSecretMetadata {
    home_dc: i32,
    dc_endpoints: Vec<DcEndpointRecord>,
    updates_state: SnapshotUpdatesState,
    peers: Vec<CachedPeerRecord>,
}

/// Splits a [`SessionSnapshot`] into secret [`AccountCredentials`] (for [`SecretStore`])
/// and non-secret [`SessionNonSecretMetadata`] (for SQLite), guaranteeing zero `auth_key`
/// material touches SQLite or logs.
fn split_session_snapshot(
    namespace: Namespace,
    app_profile: &AppProfile,
    user_id: Option<i64>,
    proxy_password: Option<Zeroizing<String>>,
    snapshot: &SessionSnapshot,
) -> Result<(AccountCredentials, SessionNonSecretMetadata), StorageError> {
    if snapshot.home_dc <= 0 {
        return Err(StorageError::Domain(tdl_core::CoreError::InvalidConfig(
            format!(
                "invalid non-positive home_dc {} for namespace '{namespace}'",
                snapshot.home_dc
            ),
        )));
    }
    let mut dc_auth_keys: BTreeMap<i32, Zeroizing<[u8; 256]>> = BTreeMap::new();
    let mut endpoint_map: BTreeMap<i32, DcEndpointRecord> = BTreeMap::new();

    let endpoint = |dc_id, ipv4: String, ipv6: String| DcEndpointRecord {
        dc_id,
        ipv4,
        ipv6,
        media_only_addr: None,
        cdn_addr: None,
    };
    for dc in &snapshot.dc_options {
        if dc.id <= 0 {
            return Err(StorageError::Domain(tdl_core::CoreError::InvalidConfig(
                format!(
                    "invalid non-positive DC id {} in session snapshot for namespace '{namespace}'",
                    dc.id
                ),
            )));
        }
        if let Some(ref hex) = dc.auth_key_hex {
            let key = decode_hex_256(hex).ok_or_else(|| {
                StorageError::VaultCorrupted(format!(
                    "invalid 512-char auth_key hex for DC {}",
                    dc.id
                ))
            })?;
            dc_auth_keys.insert(dc.id, key);
        }
        endpoint_map.insert(
            dc.id,
            endpoint(dc.id, dc.ipv4.to_string(), dc.ipv6.to_string()),
        );
    }
    // A DC that only has a media-only or CDN address gets unspecified regular addresses.
    let unspecified = |dc_id| endpoint(dc_id, "0.0.0.0:0".to_string(), "[::]:0".to_string());
    for (&dc_id, addr) in &snapshot.media_only_endpoints {
        if dc_id == 0 || dc_id == i32::MIN {
            return Err(StorageError::Domain(tdl_core::CoreError::InvalidConfig(
                format!("invalid media_only endpoint DC id {dc_id} for namespace '{namespace}'"),
            )));
        }
        endpoint_map
            .entry(dc_id)
            .or_insert_with(|| unspecified(dc_id))
            .media_only_addr = Some(addr.to_string());
    }
    for (&dc_id, addr) in &snapshot.cdn_endpoints {
        if dc_id == 0 || dc_id == i32::MIN {
            return Err(StorageError::Domain(tdl_core::CoreError::InvalidConfig(
                format!("invalid cdn endpoint DC id {dc_id} for namespace '{namespace}'"),
            )));
        }
        endpoint_map
            .entry(dc_id)
            .or_insert_with(|| unspecified(dc_id))
            .cdn_addr = Some(addr.to_string());
    }

    let app_kind = app_profile.kind_label().to_string();

    let creds = AccountCredentials {
        namespace,
        user_id,
        app_id: app_profile.api_id(),
        app_hash: Zeroizing::new(app_profile.api_hash().to_string()),
        app_kind,
        dc_auth_keys,
        proxy_password,
    };

    let peers = snapshot.peers.iter().map(CachedPeerRecord::from).collect();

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
fn rehydrate_session_snapshot(
    creds: &AccountCredentials,
    meta: SessionNonSecretMetadata,
) -> Result<SessionSnapshot, StorageError> {
    if meta.home_dc <= 0 {
        return Err(StorageError::DatabaseCorrupted(format!(
            "invalid non-positive home_dc {} for namespace '{}'",
            meta.home_dc, creds.namespace
        )));
    }
    let mut dc_options = Vec::new();
    let mut seen_dcs = HashSet::new();
    let mut media_only_endpoints = HashMap::new();
    let mut cdn_endpoints = HashMap::new();

    for ep in meta.dc_endpoints {
        if ep.dc_id == 0 || ep.dc_id == i32::MIN {
            return Err(StorageError::DatabaseCorrupted(format!(
                "invalid dc_id {} in dc_endpoints for namespace '{}'",
                ep.dc_id, creds.namespace
            )));
        }
        seen_dcs.insert(ep.dc_id);
        let addrs = ep.parse_addrs("", StorageError::DatabaseCorrupted)?;
        if ep.dc_id < 0 && addrs.has_primary_addr() {
            return Err(StorageError::DatabaseCorrupted(format!(
                "negative dc_id {} cannot carry primary addresses in dc_endpoints for namespace '{}'",
                ep.dc_id, creds.namespace
            )));
        }
        let (ipv4, ipv6) = (addrs.ipv4, addrs.ipv6);
        if let Some(addr) = addrs.media_only {
            media_only_endpoints.insert(ep.dc_id, addr);
        }
        if let Some(addr) = addrs.cdn {
            cdn_endpoints.insert(ep.dc_id, addr);
        }

        let auth_key_hex = creds
            .dc_auth_keys
            .get(&ep.dc_id)
            .map(|k| encode_hex_lower(&k[..]));
        if addrs.has_primary_addr() || auth_key_hex.is_some() {
            dc_options.push(SnapshotDcOption {
                id: ep.dc_id,
                ipv4,
                ipv6,
                auth_key_hex,
            });
        }
    }

    // Preserve any auth keys whose DC has no explicit endpoint row in SQLite (e.g. a backup
    // imported with keys and empty `dc_endpoints`); `TdlSession::from_snapshot` merges them onto
    // the default DC endpoints.
    for (&dc_id, key) in &creds.dc_auth_keys {
        if !seen_dcs.contains(&dc_id) {
            dc_options.push(SnapshotDcOption {
                id: dc_id,
                ipv4: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
                ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
                auth_key_hex: Some(encode_hex_lower(&key[..])),
            });
        }
    }

    let peers = meta
        .peers
        .into_iter()
        .filter(|p| !(p.id == 0 && p.access_hash.is_none() && p.contacts_hash.is_some()))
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
    /// Refuses to replace an existing session or a reserved user profile during login.
    pub async fn ensure_login_available(
        &self,
        secrets: &SecretStore,
        namespace: &Namespace,
    ) -> Result<(), StorageError> {
        let storage = self.clone();
        let (secrets, _cancel_wait) = secrets.scoped_lock_wait();
        let namespace = namespace.clone();
        run_secret_blocking(move || {
            let sec = secrets.lock_shared()?;
            storage.check_login_locked(&sec, &namespace)
        })
        .await
    }

    fn check_login_locked(
        &self,
        sec: &super::store::SharedSecretGuard<'_>,
        ns: &Namespace,
    ) -> Result<(), StorageError> {
        let Some(record) =
            self.read_snapshot_blocking(|conn| query_namespace(conn, ns.as_str()))?
        else {
            return Ok(());
        };
        // A backup can contain a usable home DC key before the user ID is known.
        let signed_in = sec
            .bound_accounts([&record], AccountScope::Active)?
            .get(ns)
            .is_some_and(|creds| creds.has_home_dc_key(record.home_dc));
        if record.user_id.is_some() && !signed_in {
            return Err(tdl_core::CoreError::InvalidConfig(format!(
                "namespace '{ns}' has a saved profile without credentials; use a different namespace or run `tdln logout` first"
            )).into());
        }
        SessionWrite::Login.check_occupied(ns, signed_in)
    }

    /// Persists a [`SessionSnapshot`] alongside optional `user_id` and `proxy_password`.
    /// Once started, the storage changes continue even if the caller stops waiting.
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

        self.persist_session(secrets, namespace, creds, meta, None, now_ms)
            .await
            .map(drop)
    }

    /// Writes the profile and credentials for a newly authorized session. A login
    /// cannot replace an account that was saved while authorization was pending.
    pub async fn save_new_login(
        &self,
        secrets: &SecretStore,
        namespace: &Namespace,
        app_profile: &AppProfile,
        account_ctx: (tdl_protocol::AuthOutcome, Option<Zeroizing<String>>),
        snapshot: &SessionSnapshot,
        now_ms: i64,
    ) -> Result<SessionRevision, StorageError> {
        let (profile, proxy_password) = account_ctx;
        let (creds, meta) = split_session_snapshot(
            namespace.clone(),
            app_profile,
            Some(profile.user_id),
            proxy_password,
            snapshot,
        )?;
        self.persist_session(secrets, namespace, creds, meta, Some(profile), now_ms)
            .await
    }

    async fn persist_session(
        &self,
        secrets: &SecretStore,
        namespace: &Namespace,
        creds: AccountCredentials,
        meta: SessionNonSecretMetadata,
        login: Option<tdl_protocol::AuthOutcome>,
        now_ms: i64,
    ) -> Result<SessionRevision, StorageError> {
        let mut record = NamespaceRecord::new(
            namespace.clone(),
            &creds.app_kind,
            Some(creds.app_id),
            meta.home_dc,
            now_ms,
        );
        record.user_id = creds.user_id;
        record.secret_ref = Some(secrets.secret_ref_for(namespace));
        let mode = if let Some(login) = login {
            record.username = login.username;
            record.first_name = login.first_name;
            record.last_name = login.last_name;
            record.is_bot = login.is_bot;
            SessionWrite::Login
        } else {
            SessionWrite::Refresh
        };

        let storage = self.clone();
        let secrets = secrets.clone();
        let rt = tokio::runtime::Handle::current();
        run_secret_blocking(move || {
            let sec = secrets.lock_exclusive()?;
            // The writer also checks the owner in the transaction.
            if mode == SessionWrite::Login {
                storage.check_login_locked(&sec.read, &record.namespace)?;
            }
            let prev = sec.store_account_returning_previous(&creds)?;
            let session = PreparedSession {
                record,
                mode,
                prior_keys: prev
                    .as_ref()
                    .map_or(PriorAuthKeys::Absent, |old| old.compare_keys(&creds)),
                dc_endpoints: meta.dc_endpoints,
                updates_state: Some(meta.updates_state),
                peers: meta.peers,
            };
            rt.block_on(storage.save_session_split_atomic(session))
                .map_err(|err| {
                    err.with_secret_rollback(sec.restore_account(&creds.namespace, prev))
                })
        })
        .await
    }

    /// Loads and rehydrates a [`SessionSnapshot`] and [`AccountCredentials`] from SQLite + [`SecretStore`].
    pub async fn load_session_rehydrated(
        &self,
        secrets: &SecretStore,
        namespace: &Namespace,
    ) -> Result<Option<(SessionSnapshot, AccountCredentials)>, StorageError> {
        Ok(self.load_session_with_revision(secrets, namespace).await?.0)
    }

    /// Read the revision and session together while the shared credential lock is held.
    pub async fn load_session_with_revision(
        &self,
        secrets: &SecretStore,
        namespace: &Namespace,
    ) -> Result<
        (
            Option<(SessionSnapshot, AccountCredentials)>,
            SessionRevision,
        ),
        StorageError,
    > {
        let storage = self.clone();
        let (secrets_load, _cancel_wait) = secrets.scoped_lock_wait();
        let ns_load = namespace.clone();
        run_secret_blocking(move || {
            let sec = secrets_load.lock_shared()?;
            let ns_str = ns_load.to_string();
            let (meta, revision) = storage.read_snapshot_blocking(|conn| {
                let revision = query_session_revision(conn, &ns_load)?;
                let Some(ns_rec) = query_namespace(conn, &ns_str)? else {
                    return Ok((None, revision));
                };
                let metadata = SessionNonSecretMetadata {
                    home_dc: ns_rec.home_dc,
                    dc_endpoints: query_dc_endpoints(conn, &ns_str)?,
                    updates_state: query_updates_state(conn, &ns_str)?.unwrap_or_default(),
                    peers: query_peers(conn, &ns_str)?,
                };
                Ok((Some((ns_rec, metadata)), revision))
            })?;
            let Some((record, meta)) = meta else {
                return Ok((None, revision));
            };
            let Some(creds) = sec
                .bound_accounts([&record], AccountScope::Active)?
                .remove(&ns_load)
            else {
                return Ok((None, revision));
            };
            let snapshot = rehydrate_session_snapshot(&creds, meta)?;
            Ok((Some((snapshot, creds)), revision))
        })
        .await
    }

    /// Lists profiles with a readable home DC key in their bound store.
    pub async fn list_session_profiles(
        &self,
        secrets: &SecretStore,
    ) -> Result<Vec<NamespaceRecord>, StorageError> {
        let (profiles, warnings) = self.list_session_profiles_with_warnings(secrets).await?;
        for warning in warnings {
            tracing::warn!("{warning}");
        }
        Ok(profiles)
    }

    /// Lists readable profiles and reports unavailable stores without exposing credentials.
    pub async fn list_session_profiles_with_warnings(
        &self,
        secrets: &SecretStore,
    ) -> Result<(Vec<NamespaceRecord>, Vec<String>), StorageError> {
        let storage = self.clone();
        let (secrets, _cancel_wait) = secrets.scoped_lock_wait();
        run_secret_blocking(move || {
            let sec = secrets.lock_shared()?;
            let mut records = storage.read_snapshot_blocking(query_all_namespaces)?;
            let mut warnings = Vec::new();
            let accounts = sec.bound_accounts(&records, AccountScope::List(&mut warnings))?;
            records.retain(|rec| {
                accounts
                    .get(&rec.namespace)
                    .is_some_and(|c| c.has_home_dc_key(rec.home_dc))
            });
            Ok((records, warnings))
        })
        .await
    }

    /// Read the displayed profiles and their session revisions in the same
    /// SQLite snapshot, so a confirmation can refer to the exact row shown.
    pub async fn list_namespaces_with_revisions(
        &self,
    ) -> Result<Vec<(NamespaceRecord, SessionRevision)>, StorageError> {
        let storage = self.clone();
        run_secret_blocking(move || {
            storage.read_snapshot_blocking(|conn| {
                query_all_namespaces(conn)?
                    .into_iter()
                    .map(|record| {
                        let revision = query_session_revision(conn, &record.namespace)?;
                        Ok((record, revision))
                    })
                    .collect()
            })
        })
        .await
    }

    /// Capture a namespace's revision before contacting the remote service.
    pub async fn session_revision(
        &self,
        namespace: &Namespace,
    ) -> Result<SessionRevision, StorageError> {
        let namespace = namespace.clone();
        self.inner
            .read_pool
            .query(move |conn| query_session_revision(conn, &namespace))
            .await
    }

    /// Remove the original session only if no login or restore has replaced it.
    pub async fn purge_session(
        &self,
        secrets: &SecretStore,
        revision: SessionRevision,
    ) -> Result<(), StorageError> {
        self.purge_namespace(secrets, revision.namespace.clone(), Some(revision), false)
            .await
    }

    /// Clears a stale profile only if its revision still matches and the secret
    /// store confirms that no account is present under the same exclusive lock.
    pub async fn purge_empty_profile(
        &self,
        secrets: &SecretStore,
        revision: SessionRevision,
    ) -> Result<(), StorageError> {
        self.purge_namespace(secrets, revision.namespace.clone(), Some(revision), true)
            .await
    }

    /// Purges a namespace's credentials from [`SecretStore`] and cascades its SQLite metadata.
    /// Once started, the storage changes continue even if the caller stops waiting.
    pub async fn purge_namespace_all(
        &self,
        secrets: &SecretStore,
        namespace: &Namespace,
    ) -> Result<(), StorageError> {
        self.purge_namespace(secrets, namespace.clone(), None, false)
            .await
    }

    async fn purge_namespace(
        &self,
        secrets: &SecretStore,
        namespace: Namespace,
        expected: Option<SessionRevision>,
        require_empty: bool,
    ) -> Result<(), StorageError> {
        let storage = self.clone();
        let secrets = secrets.clone();
        let rt = tokio::runtime::Handle::current();
        tokio::spawn(async move {
            // Acquire `ns_sync` before claiming a blocking thread so `mark_chunk_done`
            // (which holds `ns_sync.read()` across `read_pool.query`) cannot AB-BA deadlock
            // with Tokio's blocking pool.
            let _ns_guard = storage.write_ns_sync().await;
            let storage_inner = storage.clone();
            run_secret_blocking(move || {
                let sec = secrets.lock_exclusive()?;
                if let Some(expected) = expected {
                    let actual = storage_inner.read_snapshot_blocking(|conn| {
                        if let Some(record) = query_namespace(conn, namespace.as_str())? {
                            secrets.check_store_reference(&record)?;
                        }
                        query_session_revision(conn, &namespace)
                    })?;
                    if expected != actual {
                        return Err(tdl_core::CoreError::InvalidConfig(format!(
                            "session for namespace '{namespace}' changed during logout; local state was preserved"
                        )).into());
                    }
                }
                // A keyring can become available again without a SQLite revision change.
                if require_empty {
                    match sec.read.load_account(&namespace) {
                        // A stored serve token belongs to a separate service.
                        // With no account to remove, only the stale SQLite rows need cleanup.
                        Err(StorageError::SecretNotFound(_)) => {
                            return rt.block_on(storage_inner.delete_namespace_unlocked(&namespace));
                        }
                        Err(err) => return Err(err),
                        Ok(_) => return Err(tdl_core::CoreError::InvalidConfig(format!(
                            "credentials exist for namespace '{namespace}'. Refresh the account list before continuing"
                        )).into()),
                    }
                }
                let prev = sec.purge_namespace_returning_previous(&namespace)?;
                rt.block_on(storage_inner.delete_namespace_unlocked(&namespace))
                    .map_err(|err| err.with_secret_rollback(sec.restore_namespace_secrets(&namespace, prev)))
            })
            .await
        })
        .await
        .map_err(|e| StorageError::Io(format!("purge namespace task panicked: {e}")))?
    }
}

#[cfg(test)]
mod tests;
