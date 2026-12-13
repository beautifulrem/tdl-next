use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

use tdl_core::{AppProfile, Namespace};
use tdl_protocol::{
    SessionSnapshot, SnapshotDcOption, SnapshotPeer, SnapshotUpdatesState, decode_hex_256,
    encode_hex_lower,
};
use zeroize::Zeroizing;

use super::{AccountCredentials, SecretStore, run_secret_blocking};
use crate::error::StorageError;
use crate::handle::StorageHandle;
use crate::models::{CachedPeerRecord, DcEndpointRecord, NamespaceRecord, SessionRevision};
use crate::queries::query_session_revision;
use crate::queries::{
    query_all_namespaces, query_dc_endpoints, query_namespace, query_peers, query_updates_state,
};
use crate::writer::{PreparedSessionMeta, SessionWrite};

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
            .bound_accounts([&record])?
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
        let mut prepared = PreparedSessionMeta {
            app_kind: creds.app_kind.clone(),
            api_id: Some(creds.app_id),
            home_dc: meta.home_dc,
            user_id: creds.user_id,
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
            mode: SessionWrite::Refresh,
            auth_keys_replaced: false,
            preserved_prior_auth_keys: false,
            secret_ref: secrets.secret_ref_for(namespace),
            dc_endpoints: meta.dc_endpoints,
            updates_state: meta.updates_state,
        };
        if let Some(login) = login {
            prepared.mode = SessionWrite::Login;
            prepared.username = login.username;
            prepared.first_name = login.first_name;
            prepared.last_name = login.last_name;
            prepared.is_bot = login.is_bot;
        }

        let storage = self.clone();
        let secrets = secrets.clone();
        let namespace = namespace.clone();
        let rt = tokio::runtime::Handle::current();
        run_secret_blocking(move || {
            let sec = secrets.lock_exclusive()?;
            // Recheck under the same lock as restore and logout before touching any
            // existing credentials. The writer also checks the owner in the transaction.
            if prepared.mode == SessionWrite::Login {
                storage.check_login_locked(&sec.read, &namespace)?;
            }
            let prev_creds = sec.store_account_returning_previous(&creds)?;
            prepared.auth_keys_replaced = prev_creds
                .as_ref()
                .is_some_and(|prev| prev.auth_keys_replaced_by(&creds));
            prepared.preserved_prior_auth_keys = prev_creds
                .as_ref()
                .is_some_and(|prev| prev.auth_keys_preserved_by(&creds));
            if let Err(err) = rt.block_on(
                storage.save_session_split_atomic(&namespace, prepared, meta.peers, now_ms),
            ) {
                if let Err(rb_err) = sec.restore_account(&namespace, prev_creds) {
                    tracing::warn!(
                        %namespace,
                        error = %rb_err,
                        "failed to roll back SecretStore after save_session_split SQLite error"
                    );
                }
                return Err(err);
            }
            storage.read_snapshot_blocking(|conn| query_session_revision(conn, &namespace))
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
            let Some(creds) = sec.bound_accounts([&record])?.remove(&ns_load) else {
                return Ok((None, revision));
            };
            let snapshot = rehydrate_session_snapshot(&creds, meta)?;
            Ok((Some((snapshot, creds)), revision))
        })
        .await
    }

    /// Lists the profiles with a matching home DC key in the active store.
    pub async fn list_session_profiles(
        &self,
        secrets: &SecretStore,
    ) -> Result<Vec<NamespaceRecord>, StorageError> {
        let storage = self.clone();
        let (secrets, _cancel_wait) = secrets.scoped_lock_wait();
        run_secret_blocking(move || {
            let sec = secrets.lock_shared()?;
            let mut records = storage.read_snapshot_blocking(query_all_namespaces)?;
            records.retain(|rec| {
                rec.secret_ref.as_ref() == Some(&secrets.secret_ref_for(&rec.namespace))
            });
            let accounts = sec.bound_accounts(&records)?;
            records.retain(|rec| {
                accounts
                    .get(&rec.namespace)
                    .is_some_and(|c| c.has_home_dc_key(rec.home_dc))
            });
            Ok(records)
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
        self.purge_namespace(secrets, revision.namespace.clone(), Some(revision))
            .await
    }

    /// Purges a namespace's credentials from [`SecretStore`] and cascades its SQLite metadata.
    /// Once started, the storage changes continue even if the caller stops waiting.
    pub async fn purge_namespace_all(
        &self,
        secrets: &SecretStore,
        namespace: &Namespace,
    ) -> Result<(), StorageError> {
        self.purge_namespace(secrets, namespace.clone(), None).await
    }

    async fn purge_namespace(
        &self,
        secrets: &SecretStore,
        namespace: Namespace,
        expected: Option<SessionRevision>,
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
                let prev = sec.purge_namespace_returning_previous(&namespace)?;
                if let Err(err) = rt.block_on(storage_inner.delete_namespace_unlocked(&namespace)) {
                    if let Err(rb_err) = sec.restore_namespace_secrets(&namespace, prev) {
                        tracing::warn!(
                            %namespace,
                            error = %rb_err,
                            "failed to roll back SecretStore after purge_namespace_all SQLite error"
                        );
                    }
                    return Err(err);
                }
                Ok(())
            })
            .await
        })
        .await
        .map_err(|e| StorageError::Io(format!("purge namespace task panicked: {e}")))?
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::task::Poll;
    use std::time::Duration;

    use super::*;
    use crate::{SecretBackendMode, ServeAuthToken, fs_sec::open_secure_rw};

    async fn drop_pending(future: impl Future) {
        let mut future = std::pin::pin!(future);
        poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    async fn wait_for_namespace(
        storage: &StorageHandle,
        ns: &Namespace,
        exists: bool,
    ) -> Result<(), tokio::time::error::Elapsed> {
        tokio::time::timeout(Duration::from_secs(5), async {
            while storage
                .get_namespace(ns)
                .await
                .expect("read namespace")
                .is_some()
                != exists
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
    }

    #[tokio::test]
    async fn canceled_split_session_save_commits_sqlite_metadata() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open_in_dir(dir.path())
            .await
            .expect("storage");
        let secrets =
            SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("vault");
        let ns = Namespace::default();
        let profile = AppProfile::desktop();
        let snapshot = tdl_protocol::TdlSession::new(1).export_snapshot();
        let lock = open_secure_rw(&dir.path().join("vault.lock")).expect("open lock");
        lock.lock().expect("hold lock");
        drop_pending(storage.save_session_split_with_proxy(
            &secrets,
            &ns,
            &profile,
            (Some(123), None),
            &snapshot,
            100,
        ))
        .await;
        lock.unlock().expect("unlock");
        let committed = wait_for_namespace(&storage, &ns, true).await;
        assert_eq!(
            secrets
                .load_account(&ns)
                .expect("background vault write")
                .user_id,
            Some(123)
        );
        committed.expect("SQLite write must outlive the caller");
        storage.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn canceled_split_session_purge_removes_sqlite_metadata() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open_in_dir(dir.path())
            .await
            .expect("storage");
        let secrets =
            SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("vault");
        let ns = Namespace::default();
        let profile = AppProfile::desktop();
        let snapshot = tdl_protocol::TdlSession::new(1).export_snapshot();
        storage
            .save_session_split_with_proxy(
                &secrets,
                &ns,
                &profile,
                (Some(123), None),
                &snapshot,
                100,
            )
            .await
            .expect("seed namespace");
        let lock = open_secure_rw(&dir.path().join("vault.lock")).expect("open lock");
        lock.lock().expect("hold lock");
        drop_pending(storage.purge_namespace_all(&secrets, &ns)).await;
        lock.unlock().expect("unlock");
        let committed = wait_for_namespace(&storage, &ns, false).await;
        assert!(matches!(
            secrets.load_account(&ns),
            Err(StorageError::SecretNotFound(_))
        ));
        committed.expect("SQLite purge must outlive the caller");
        storage.shutdown().await.expect("shutdown");
    }

    #[test]
    fn rehydrate_preserves_auth_keys_without_dc_endpoint_rows() {
        let mut dc_auth_keys = BTreeMap::new();
        dc_auth_keys.insert(2, Zeroizing::new([0xAB; 256]));
        let creds = AccountCredentials {
            namespace: Namespace::default(),
            user_id: None,
            app_id: 123,
            app_hash: Zeroizing::new("hash".to_string()),
            app_kind: "desktop".to_string(),
            dc_auth_keys,
            proxy_password: None,
        };
        let meta = SessionNonSecretMetadata {
            home_dc: 2,
            dc_endpoints: Vec::new(),
            updates_state: SnapshotUpdatesState::default(),
            peers: Vec::new(),
        };
        let snap = rehydrate_session_snapshot(&creds, meta).expect("rehydrate");
        assert_eq!(snap.dc_options.len(), 1);
        assert_eq!(snap.dc_options[0].id, 2);
        assert!(snap.dc_options[0].auth_key_hex.is_some());
    }

    #[tokio::test]
    async fn purge_namespace_all_rolls_back_secrets_when_sqlite_delete_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open_in_dir(dir.path())
            .await
            .expect("storage");
        let secrets =
            SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("vault");
        let ns = Namespace::default();
        let profile = AppProfile::desktop();
        let snapshot = tdl_protocol::TdlSession::new(2).export_snapshot();
        storage
            .save_session_split_with_proxy(
                &secrets,
                &ns,
                &profile,
                (Some(777), None),
                &snapshot,
                100,
            )
            .await
            .expect("seed namespace");
        let serve_token = ServeAuthToken::generate().expect("generate serve token");
        secrets
            .store_serve_token(&ns, &serve_token)
            .expect("store serve token");

        let stale_handle = storage.clone();
        storage.shutdown().await.expect("shutdown writer");

        let err = stale_handle
            .purge_namespace_all(&secrets, &ns)
            .await
            .expect_err("purge must fail once writer is shut down");
        assert!(matches!(err, StorageError::ActorClosed), "got: {err:?}");
        assert_eq!(
            secrets.load_account(&ns).expect("account restored").user_id,
            Some(777)
        );
        assert_eq!(
            secrets.load_serve_token(&ns).expect("serve token restored"),
            serve_token
        );
    }

    #[tokio::test]
    async fn concurrent_split_save_and_rehydrate_never_observe_torn_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open_in_dir(dir.path())
            .await
            .expect("storage");
        let secrets =
            SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("vault");
        let ns = Namespace::default();
        let profile = AppProfile::desktop();

        let make_snap = |dc: i32, byte: u8| {
            let mut snap = tdl_protocol::TdlSession::new(dc).export_snapshot();
            for opt in &mut snap.dc_options {
                if opt.id == dc {
                    opt.auth_key_hex = Some(encode_hex_lower(&[byte; 256]));
                }
            }
            snap
        };
        let snap1 = make_snap(1, 0x11);
        let snap2 = make_snap(2, 0x22);
        storage
            .save_session_split_with_proxy(&secrets, &ns, &profile, (Some(101), None), &snap1, 1)
            .await
            .expect("seed");

        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_done = std::sync::Arc::clone(&done);
        let reader_storage = storage.clone();
        let reader_secrets = secrets.clone();
        let reader_ns = ns.clone();
        let reader = tokio::spawn(async move {
            let mut reads = 0usize;
            while !reader_done.load(std::sync::atomic::Ordering::Acquire) || reads < 5 {
                let (snap, creds) = reader_storage
                    .load_session_rehydrated(&reader_secrets, &reader_ns)
                    .await
                    .expect("rehydrate")
                    .expect("namespace must remain visible");
                let expected_uid = match snap.home_dc {
                    1 => Some(101),
                    2 => Some(202),
                    other => panic!("unexpected home_dc {other}"),
                };
                assert_eq!(
                    creds.user_id, expected_uid,
                    "SQLite home_dc={} disagreed with SecretStore user_id={:?}",
                    snap.home_dc, creds.user_id
                );
                reads += 1;
            }
        });

        for step in 0..16 {
            let (uid, snap) = if step % 2 == 0 {
                (202, &snap2)
            } else {
                (101, &snap1)
            };
            storage
                .save_session_split_with_proxy(
                    &secrets,
                    &ns,
                    &profile,
                    (Some(uid), None),
                    snap,
                    10 + step,
                )
                .await
                .expect("save");
        }
        done.store(true, std::sync::atomic::Ordering::Release);
        reader.await.expect("reader join");
        storage.shutdown().await.expect("shutdown");
    }

    #[test]
    fn rehydrate_and_export_bundle_do_not_deadlock_on_two_blocking_threads() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");
        rt.block_on(async {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut opts = crate::StorageOptions::in_data_dir(dir.path());
            opts.writer_queue_capacity = 16;
            let storage = StorageHandle::open(opts).await.expect("storage");
            let secrets =
                SecretStore::open(dir.path(), SecretBackendMode::EncryptedFileOnly).expect("vault");
            let ns = Namespace::default();
            let profile = AppProfile::desktop();
            let snap = tdl_protocol::TdlSession::new(2).export_snapshot();
            storage
                .save_session_split_with_proxy(&secrets, &ns, &profile, (Some(42), None), &snap, 1)
                .await
                .expect("save");

            let loaded = tokio::time::timeout(
                Duration::from_secs(5),
                storage.load_session_rehydrated(&secrets, &ns),
            )
            .await
            .expect("load_session_rehydrated must not deadlock")
            .expect("load ok")
            .expect("session present");
            assert_eq!(loaded.1.user_id, Some(42));

            let bundle = tokio::time::timeout(
                Duration::from_secs(5),
                crate::BackupManager::export_bundle(&storage, &secrets),
            )
            .await
            .expect("export_bundle must not deadlock")
            .expect("export ok");
            assert!(bundle.namespaces.contains_key("default"));

            // Stress concurrent async pooled reads + paired rehydrate/export + mark_chunk_done +
            // save_session_split + purge_namespace_all on max_blocking_threads(2) with a tight
            // writer queue (16) to guard against AB-BA blocking-pool deadlocks.
            let ns_purge = Namespace::new("purge_target").expect("ns");
            storage
                .save_session_split_with_proxy(
                    &secrets,
                    &ns_purge,
                    &profile,
                    (Some(99), None),
                    &snap,
                    2,
                )
                .await
                .expect("seed purge ns");
            let mut tasks = Vec::new();
            for i in 0..16u64 {
                let t = tdl_core::TransferTask::new(
                    ns.clone(),
                    tdl_core::TransferKind::Download,
                    4096,
                    10 + i as i64,
                );
                storage.upsert_task(&t).await.expect("upsert task");
                tasks.push(t.id);
            }
            let stress = async {
                let mut set = tokio::task::JoinSet::new();
                for _ in 0..8 {
                    let s = storage.clone();
                    set.spawn(async move {
                        s.list_namespaces().await.expect("list_namespaces");
                    });
                }
                for _ in 0..2 {
                    let s = storage.clone();
                    let sec = secrets.clone();
                    let n = ns.clone();
                    set.spawn(async move {
                        s.load_session_rehydrated(&sec, &n)
                            .await
                            .expect("rehydrate");
                    });
                }
                for tid in tasks {
                    let s = storage.clone();
                    set.spawn(async move {
                        s.mark_chunk_done(tid, 4096, 0, 4096, None, 100)
                            .await
                            .expect("mark_chunk_done");
                    });
                }
                {
                    let s = storage.clone();
                    let sec = secrets.clone();
                    let n = ns.clone();
                    let p = profile.clone();
                    let sn = snap.clone();
                    set.spawn(async move {
                        s.save_session_split_with_proxy(&sec, &n, &p, (Some(42), None), &sn, 200)
                            .await
                            .expect("save_session_split");
                    });
                }
                {
                    let s = storage.clone();
                    let sec = secrets.clone();
                    let n = ns_purge.clone();
                    set.spawn(async move {
                        s.purge_namespace_all(&sec, &n).await.expect("purge");
                    });
                }
                while let Some(res) = set.join_next().await {
                    res.expect("stress task panicked");
                }
            };
            tokio::time::timeout(Duration::from_secs(10), stress)
                .await
                .expect("concurrent blocking-pool stress must not deadlock");

            storage.shutdown().await.expect("shutdown");
        });
    }
}
