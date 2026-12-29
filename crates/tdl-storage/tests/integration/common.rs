use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tdl_core::AppProfile;
use tdl_protocol::{AuthOutcome, SessionSnapshot, decode_hex_256};
use tdl_storage::{
    BACKUP_BUNDLE_VERSION, CachedPeerRecord, DcEndpointRecord, NamespaceBackupBundle,
    NamespaceBackupEntry, SecretBackendMode, SecretStore, StorageHandle,
};
use zeroize::Zeroizing;

pub(super) async fn open_stores(dir: &std::path::Path) -> (StorageHandle, SecretStore) {
    let storage = StorageHandle::open_in_dir(dir).await.expect("open storage");
    let secrets =
        SecretStore::open(dir, SecretBackendMode::EncryptedFileOnly).expect("open encrypted vault");
    (storage, secrets)
}

pub(super) fn synthetic_auth_key(byte: u8) -> Zeroizing<[u8; 256]> {
    Zeroizing::new([byte; 256])
}

pub(super) fn auth_outcome(user_id: i64) -> AuthOutcome {
    AuthOutcome {
        user_id,
        username: None,
        first_name: None,
        last_name: None,
        is_bot: false,
    }
}

pub(super) fn snapshot_bundle(
    name: &str,
    profile: &AppProfile,
    user_id: Option<i64>,
    snapshot: &SessionSnapshot,
) -> NamespaceBackupBundle {
    let dc_auth_keys_b64 = snapshot
        .dc_options
        .iter()
        .filter_map(|dc| {
            let key = decode_hex_256(dc.auth_key_hex.as_deref()?)?;
            Some((dc.id, STANDARD.encode(&key[..])))
        })
        .collect();
    let dc_endpoints = snapshot
        .dc_options
        .iter()
        .map(|dc| DcEndpointRecord {
            dc_id: dc.id,
            ipv4: dc.ipv4.to_string(),
            ipv6: dc.ipv6.to_string(),
            media_only_addr: snapshot
                .media_only_endpoints
                .get(&dc.id)
                .map(ToString::to_string),
            cdn_addr: snapshot.cdn_endpoints.get(&dc.id).map(ToString::to_string),
        })
        .collect();
    let app_kind = profile.kind_label().to_string();
    let app_hash = (app_kind == "custom").then(|| profile.api_hash().to_string());
    bundle(
        name,
        NamespaceBackupEntry {
            app_kind,
            api_id: Some(profile.api_id()),
            app_hash,
            proxy_password: None,
            home_dc: snapshot.home_dc,
            user_id,
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
            dc_auth_keys_b64,
            dc_endpoints,
            updates_state: Some(snapshot.updates_state.clone()),
            peers: snapshot.peers.iter().map(CachedPeerRecord::from).collect(),
        },
    )
}

pub(super) fn desktop_entry() -> NamespaceBackupEntry {
    NamespaceBackupEntry {
        app_kind: "desktop".into(),
        api_id: Some(2040),
        app_hash: None,
        proxy_password: None,
        home_dc: 2,
        user_id: None,
        username: None,
        first_name: None,
        last_name: None,
        is_bot: false,
        dc_auth_keys_b64: BTreeMap::new(),
        dc_endpoints: Vec::new(),
        updates_state: None,
        peers: Vec::new(),
    }
}

pub(super) fn bundle(name: &str, entry: NamespaceBackupEntry) -> NamespaceBackupBundle {
    NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(name.to_owned(), entry)]),
    }
}
