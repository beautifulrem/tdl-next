use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use proptest::prelude::*;
use tdl_core::{AppProfile, Namespace};
use tdl_protocol::{
    PeerIdKind, SessionSnapshot, SnapshotChannelState, SnapshotDcOption, SnapshotPeer,
    SnapshotUpdatesState,
};
use tdl_storage::{
    AccountCredentials, BACKUP_BUNDLE_VERSION, BackupManager, BackupOptions, CachedPeerRecord,
    DcEndpointRecord, MAX_BACKUP_UNCOMPRESSED_BYTES, NamespaceBackupEntry, NamespaceRecord,
    SecretBackendKind, SecretBackendMode, SecretStore, ServeAuthToken, StorageError, StorageHandle,
};
use tempfile::tempdir;
use zeroize::Zeroizing;

use super::common::{auth_outcome, bundle, desktop_entry, open_stores, synthetic_auth_key};

mod archive;
mod validation;

// Poll once while the vault is held. The worker must finish even though
// the caller drops its future before the vault lock is released.
async fn drop_pending(dir: &std::path::Path, future: impl Future) {
    let lock = tdl_storage::open_secure_rw(&dir.join("vault.lock")).expect("vault lock");
    lock.lock().expect("hold vault lock");
    {
        let mut future = std::pin::pin!(future);
        std::future::poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }
    lock.unlock().expect("release vault lock");
}

async fn wait_for_namespace(
    storage: &StorageHandle,
    ns: &Namespace,
    exists: bool,
) -> Option<NamespaceRecord> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let row = storage.get_namespace(ns).await.expect("read namespace");
            if row.is_some() == exists {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("SQLite operation must outlive the caller")
}

#[tokio::test]
async fn canceled_import_finishes_vault_and_sqlite_write() {
    let dir = tempdir().expect("tempdir");
    let (storage, secrets) = open_stores(dir.path()).await;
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
    drop_pending(
        dir.path(),
        BackupManager::import_bundle(&storage, &secrets, &bundle, 100),
    )
    .await;
    let record = wait_for_namespace(&storage, &ns, true)
        .await
        .expect("restored namespace");
    let creds = secrets.load_account(&ns).expect("background vault write");
    assert_eq!(record.api_id, Some(creds.app_id));
    assert_eq!(record.secret_ref, Some(secrets.secret_ref_for(&ns)));
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn canceled_split_session_save_commits_sqlite_metadata() {
    let dir = tempdir().expect("tempdir");
    let (storage, secrets) = open_stores(dir.path()).await;
    let ns = Namespace::default();
    let profile = AppProfile::desktop();
    let snapshot = tdl_protocol::TdlSession::new(1).export_snapshot();
    drop_pending(
        dir.path(),
        storage.save_new_login(
            &secrets,
            &ns,
            &profile,
            (auth_outcome(123), None),
            &snapshot,
            100,
        ),
    )
    .await;
    wait_for_namespace(&storage, &ns, true)
        .await
        .expect("saved namespace");
    assert_eq!(
        secrets
            .load_account(&ns)
            .expect("background vault write")
            .user_id,
        Some(123)
    );
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn canceled_split_session_purge_removes_sqlite_metadata() {
    let dir = tempdir().expect("tempdir");
    let (storage, secrets) = open_stores(dir.path()).await;
    let ns = Namespace::default();
    let profile = AppProfile::desktop();
    let snapshot = tdl_protocol::TdlSession::new(1).export_snapshot();
    let rev = storage
        .save_new_login(
            &secrets,
            &ns,
            &profile,
            (auth_outcome(123), None),
            &snapshot,
            100,
        )
        .await
        .expect("seed namespace");
    drop_pending(dir.path(), storage.purge_session(&secrets, rev)).await;
    assert!(wait_for_namespace(&storage, &ns, false).await.is_none());
    assert!(matches!(
        secrets.load_account(&ns),
        Err(StorageError::SecretNotFound(_))
    ));
    storage.shutdown().await.expect("shutdown");
}

/// Bytes of the SQLite main file followed by its WAL, where committed pages live until a
/// checkpoint copies them back.
fn sqlite_file_bytes(db_path: &std::path::Path) -> Vec<u8> {
    let mut bytes = fs::read(db_path).expect("read sqlite bytes");
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    if let Ok(wal_bytes) = fs::read(wal) {
        bytes.extend_from_slice(&wal_bytes);
    }
    bytes
}

#[tokio::test]
async fn profiles_do_not_reuse_credentials_from_another_store_or_owner() {
    let dir = tempdir().expect("tempdir");
    let db = StorageHandle::open_in_dir(dir.path()).await.expect("open");
    let vault = |name| {
        SecretStore::open(&dir.path().join(name), SecretBackendMode::EncryptedFileOnly)
            .expect("vault")
    };
    let first = vault("first");
    let second = vault("second");
    let ns = Namespace::default();
    let creds = |user_id| AccountCredentials {
        namespace: ns.clone(),
        user_id: Some(user_id),
        app_id: 2040,
        app_hash: Zeroizing::new(AppProfile::desktop().api_hash().to_string()),
        app_kind: "desktop".to_owned(),
        dc_auth_keys: BTreeMap::from([(2, synthetic_auth_key(user_id as u8))]),
        proxy_password: None,
    };
    first.store_account(&creds(101)).expect("first session");
    second.store_account(&creds(202)).expect("second session");
    let mut record = NamespaceRecord::new(ns.clone(), "desktop", Some(2040), 2, 100);
    record.secret_ref = Some(second.secret_ref_for(&ns));
    record.user_id = Some(202);
    db.upsert_namespace_profile(record.clone())
        .await
        .expect("profile");
    let (_, valid) = db
        .load_session_with_revision(&second, &ns)
        .await
        .expect("load")
        .0
        .expect("session");
    assert_eq!(valid.user_id, Some(202));
    assert_eq!(
        db.list_session_profiles_with_warnings(&second)
            .await
            .expect("list")
            .0[0]
            .user_id,
        Some(202)
    );
    assert!(
        db.list_session_profiles_with_warnings(&first)
            .await
            .expect("other store")
            .0
            .is_empty()
    );
    let revision = db.session_revision(&ns).await.expect("revision");
    assert!(db.purge_session(&first, revision).await.is_err());
    for user in [101, 202] {
        first.store_account(&creds(user)).expect("other store");
        assert!(db.load_session_with_revision(&first, &ns).await.is_err());
        assert!(BackupManager::export_bundle(&db, &first).await.is_err());
    }
    second.store_account(&creds(101)).expect("stale account");
    assert!(
        db.list_session_profiles_with_warnings(&second)
            .await
            .is_err()
    );
    assert!(db.load_session_with_revision(&second, &ns).await.is_err());
    assert!(BackupManager::export_bundle(&db, &second).await.is_err());
    record.secret_ref = None;
    db.upsert_namespace_profile(record)
        .await
        .expect("metadata only");
    assert!(
        db.load_session_with_revision(&second, &ns)
            .await
            .expect("profile only")
            .0
            .is_none()
    );
    let backup = BackupManager::export_bundle(&db, &second)
        .await
        .expect("metadata backup");
    let entry = &backup.namespaces[ns.as_str()];
    assert_eq!(entry.user_id, Some(202));
    assert!(entry.dc_auth_keys_b64.is_empty());
    assert!(
        db.list_session_profiles_with_warnings(&second)
            .await
            .expect("profiles")
            .0
            .is_empty()
    );
    db.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn secret_store_encrypted_vault_and_session_split_rehydrate_zero_key_in_sqlite() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("vault_dir");
    let secrets = SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly)
        .expect("open encrypted vault");
    assert_eq!(
        secrets.status().active_backend,
        SecretBackendKind::EncryptedFile
    );

    let storage = StorageHandle::open_in_dir(&data_dir)
        .await
        .expect("open storage");

    let ns = Namespace::new("acct_one").expect("ns");
    let auth_key = synthetic_auth_key(0xAB);
    let auth_key_hex: String = auth_key.iter().map(|b| format!("{b:02x}")).collect();

    let mut media_only = std::collections::HashMap::new();
    media_only.insert(2, "149.154.167.52:443".parse::<SocketAddr>().expect("addr"));
    let mut cdn = std::collections::HashMap::new();
    cdn.insert(4, "149.154.167.91:443".parse::<SocketAddr>().expect("addr"));

    let snapshot = SessionSnapshot {
        home_dc: 2,
        dc_options: vec![SnapshotDcOption {
            id: 2,
            ipv4: SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 51), 443),
            ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
            auth_key_hex: Some(auth_key_hex.clone()),
        }],
        updates_state: SnapshotUpdatesState {
            pts: 10,
            qts: 20,
            date: 1_700_000_000,
            seq: 30,
            channels: vec![SnapshotChannelState { id: 777, pts: 88 }],
        },
        peers: vec![SnapshotPeer {
            id: 12345,
            kind: PeerIdKind::User,
            access_hash: Some(998877),
            bot: Some(false),
            is_self: Some(true),
        }],
        media_only_endpoints: media_only,
        cdn_endpoints: cdn,
    };

    let profile = AppProfile::custom(4242, "very_secret_custom_app_hash").expect("profile");
    let proxy_pw = Some(Zeroizing::new("secret_proxy_pw".to_string()));
    storage
        .save_new_login(
            &secrets,
            &ns,
            &profile,
            (auth_outcome(555), proxy_pw),
            &snapshot,
            10_000,
        )
        .await
        .expect("save split");

    let token = ServeAuthToken::generate().expect("gen token");
    secrets.store_serve_token(&ns, &token).expect("store token");
    assert_eq!(secrets.load_serve_token(&ns).expect("load token"), token);

    // Verify Debug redacts all secrets.
    let loaded_creds = secrets.load_account(&ns).expect("load creds");
    let creds_dbg = format!("{loaded_creds:?}");
    assert!(!creds_dbg.contains("very_secret_custom_app_hash"));
    assert!(!creds_dbg.contains("secret_proxy_pw"));
    assert!(!creds_dbg.contains(&auth_key_hex));
    assert!(creds_dbg.contains("[REDACTED]"));
    let tok_dbg = format!("{token:?}");
    assert!(!tok_dbg.contains(token.as_str()));
    assert!(tok_dbg.contains("[REDACTED]"));

    // Assert ZERO auth_key bytes or hex appear in SQLite (main file or WAL) or vault.enc plaintext!
    let db_bytes = sqlite_file_bytes(storage.db_path());
    assert!(
        !db_bytes.windows(256).any(|w| w == auth_key.as_ref()),
        "raw auth_key bytes leaked into SQLite!"
    );
    let db_lossy = String::from_utf8_lossy(&db_bytes);
    assert!(!db_lossy.contains(&auth_key_hex));
    assert!(!db_lossy.contains("very_secret_custom_app_hash"));
    assert!(!db_lossy.contains("secret_proxy_pw"));

    let vault_bytes = fs::read(data_dir.join("vault.enc")).expect("read vault.enc");
    assert!(
        !vault_bytes.windows(256).any(|w| w == auth_key.as_ref()),
        "plaintext auth_key leaked into vault.enc!"
    );

    // Rehydrate SessionSnapshot cleanly.
    let (loaded, revision) = storage
        .load_session_with_revision(&secrets, &ns)
        .await
        .expect("rehydrate");
    let (rehydrated, creds_back) = loaded.expect("session exists");
    assert_eq!(rehydrated.home_dc, 2);
    assert_eq!(
        rehydrated.dc_options[0].auth_key_hex.as_deref(),
        Some(auth_key_hex.as_str())
    );
    assert_eq!(rehydrated.updates_state, snapshot.updates_state);
    assert_eq!(
        rehydrated.media_only_endpoints,
        snapshot.media_only_endpoints
    );
    assert_eq!(rehydrated.cdn_endpoints, snapshot.cdn_endpoints);
    assert_eq!(creds_back.app_id, 4242);

    // Purge namespace cleans everything.
    storage
        .purge_session(&secrets, revision)
        .await
        .expect("purge");
    assert!(matches!(
        secrets.load_account(&ns),
        Err(StorageError::SecretNotFound(_))
    ));
    assert!(matches!(
        secrets.load_serve_token(&ns),
        Err(StorageError::SecretNotFound(_))
    ));
    assert!(storage.get_namespace(&ns).await.expect("ns").is_none());

    storage.shutdown().await.expect("shutdown");
}

#[test]
fn secret_store_rejects_permissive_mode_symlinks_and_corrupt_vault() {
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("sec_vault");
    let store = SecretStore::open(&dir, SecretBackendMode::EncryptedFileOnly).expect("open");
    let ns = Namespace::default();
    let creds = AccountCredentials {
        namespace: ns.clone(),
        user_id: Some(1),
        app_id: 2040,
        app_hash: Zeroizing::new("hash_val".to_string()),
        app_kind: "desktop".to_string(),
        dc_auth_keys: BTreeMap::from([(2, synthetic_auth_key(0x11))]),
        proxy_password: None,
    };
    store.store_account(&creds).expect("store");

    // Corrupt vault.enc -> fails closed.
    let vault_path = dir.join("vault.enc");
    let mut bytes = fs::read(&vault_path).expect("read");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    fs::write(&vault_path, &bytes).expect("tamper");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&vault_path, fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    let err = store
        .load_account(&ns)
        .expect_err("corrupted vault must fail closed");
    assert!(matches!(err, StorageError::VaultCorrupted(_)));

    // Permissive file mode -> fails closed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&vault_path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let err = SecretStore::open(&dir, SecretBackendMode::EncryptedFileOnly)
            .expect_err("0644 vault must be rejected");
        assert!(matches!(err, StorageError::InsecurePermissions { .. }));

        // Symlink vault -> rejected.
        let sym_dir = tmp.path().join("sym_vault");
        fs::create_dir_all(&sym_dir).expect("mkdir");
        let outside = tmp.path().join("outside.enc");
        fs::write(&outside, b"123").expect("write");
        std::os::unix::fs::symlink(&outside, sym_dir.join("vault.enc")).expect("symlink");
        let err = SecretStore::open(&sym_dir, SecretBackendMode::EncryptedFileOnly)
            .expect_err("symlink vault must be rejected");
        assert!(matches!(err, StorageError::UnsafePath(_)));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn proptest_secret_store_roundtrip_and_tamper_fails_closed(
        ns_raw in "[a-zA-Z0-9][a-zA-Z0-9_-]{0,15}",
        app_id in 1i32..100_000,
        app_hash in "[a-f0-9]{8,32}",
        key_seed in any::<u8>(),
        dc_id in 1i32..=5,
        tamper_idx in 0usize..512,
    ) {
        let tmp = tempdir().expect("tempdir");
        let store = SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("open");
        let ns = Namespace::new(&ns_raw).expect("ns");
        let creds = AccountCredentials {
            namespace: ns.clone(),
            user_id: Some(i64::from(app_id)),
            app_id,
            app_hash: Zeroizing::new(app_hash),
            app_kind: "custom".to_string(),
            dc_auth_keys: BTreeMap::from([(dc_id, synthetic_auth_key(key_seed))]),
            proxy_password: Some(Zeroizing::new("pw".to_string())),
        };
        store.store_account(&creds).expect("store");
        let loaded = store.load_account(&ns).expect("load");
        prop_assert_eq!(&loaded, &creds);

        // Mutating any byte in vault.enc must fail closed.
        let vault_path = tmp.path().join("vault.enc");
        let mut raw = fs::read(&vault_path).expect("read");
        let idx = tamper_idx % raw.len();
        raw[idx] ^= 0x01;
        fs::write(&vault_path, &raw).expect("tamper");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&vault_path, fs::Permissions::from_mode(0o600)).expect("chmod");
        }
        prop_assert!(store.load_account(&ns).is_err());
    }

    #[test]
    fn proptest_arbitrary_bytes_never_panic_backup_parser(
        junk in proptest::collection::vec(any::<u8>(), 0..4096),
    ) {
        let _ = BackupManager::parse_bundle_json(&junk);
    }
}
