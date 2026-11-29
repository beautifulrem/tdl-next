use std::collections::{BTreeMap, HashMap};

use tdl_core::{AppProfile, Namespace};
use tdl_protocol::{
    PeerIdKind, SessionSnapshot, SnapshotDcOption, SnapshotPeer, SnapshotUpdatesState,
    encode_hex_lower,
};
use zeroize::Zeroizing;

use super::{AccountCredentials, SecretStore, decode_hex_256_zeroizing, run_secret_blocking};
use crate::error::StorageError;
use crate::handle::StorageHandle;
use crate::models::{CachedPeerRecord, DcEndpointRecord};
use crate::writer::PreparedSessionMeta;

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

    let app_kind = StorageHandle::app_kind_label(app_profile).to_string();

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
    let mut media_only_endpoints = HashMap::new();
    let mut cdn_endpoints = HashMap::new();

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

        let auth_key_hex = creds
            .dc_auth_keys
            .get(&ep.dc_id)
            .map(|k| encode_hex_lower(&k[..]));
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
        let secret_ref = secrets.secret_ref_for(namespace);
        let secrets_store = secrets.clone();
        let prev_creds =
            run_secret_blocking(move || secrets_store.store_account_returning_previous(&creds))
                .await?;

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
            secret_ref,
            dc_endpoints: meta.dc_endpoints,
            updates_state: meta.updates_state,
        };

        if let Err(err) = self
            .save_session_split_atomic(namespace, prepared, meta.peers, now_ms)
            .await
        {
            let secrets_rb = secrets.clone();
            let ns_rb = namespace.clone();
            if let Err(rb_err) =
                run_secret_blocking(move || secrets_rb.restore_account(&ns_rb, prev_creds)).await
            {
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
        let secrets_load = secrets.clone();
        let ns_load = namespace.clone();
        let creds = match run_secret_blocking(move || secrets_load.load_account(&ns_load)).await {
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
        let secrets_purge = secrets.clone();
        let ns_purge = namespace.clone();
        run_secret_blocking(move || secrets_purge.purge_namespace(&ns_purge)).await?;
        self.delete_namespace(namespace).await?;
        Ok(())
    }
}
