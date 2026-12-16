use std::collections::BTreeMap;

use tdl_storage::{
    BACKUP_BUNDLE_VERSION, NamespaceBackupBundle, NamespaceBackupEntry, SecretBackendMode,
    SecretStore, StorageHandle,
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
