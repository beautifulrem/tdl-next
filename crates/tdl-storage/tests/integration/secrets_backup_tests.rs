use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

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
    DcEndpointRecord, MAX_BACKUP_UNCOMPRESSED_BYTES, NamespaceBackupBundle, NamespaceBackupEntry,
    NamespaceRecord, SecretBackendKind, SecretBackendMode, SecretStore, ServeAuthToken,
    StorageError, StorageHandle,
};
use tempfile::tempdir;
use zeroize::Zeroizing;

fn synthetic_auth_key(byte: u8) -> Zeroizing<[u8; 256]> {
    Zeroizing::new([byte; 256])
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
        .load_session_rehydrated(&second, &ns)
        .await
        .expect("load")
        .expect("session");
    assert_eq!(valid.user_id, Some(202));
    assert_eq!(
        db.list_session_profiles(&second).await.expect("list")[0].user_id,
        Some(202)
    );
    assert!(
        db.list_session_profiles(&first)
            .await
            .expect("other store")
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
    assert!(db.list_session_profiles(&second).await.is_err());
    assert!(db.load_session_rehydrated(&second, &ns).await.is_err());
    assert!(BackupManager::export_bundle(&db, &second).await.is_err());
    record.secret_ref = None;
    db.upsert_namespace_profile(record)
        .await
        .expect("metadata only");
    assert!(
        db.load_session_rehydrated(&second, &ns)
            .await
            .expect("profile only")
            .is_none()
    );
    let backup = BackupManager::export_bundle(&db, &second)
        .await
        .expect("metadata backup");
    let entry = &backup.namespaces[ns.as_str()];
    assert_eq!(entry.user_id, Some(202));
    assert!(entry.dc_auth_keys_b64.is_empty());
    assert!(
        db.list_session_profiles(&second)
            .await
            .expect("profiles")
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
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &profile,
            (Some(555), proxy_pw),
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
    let (rehydrated, creds_back) = storage
        .load_session_rehydrated(&secrets, &ns)
        .await
        .expect("rehydrate")
        .expect("session exists");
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
        .purge_namespace_all(&secrets, &ns)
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

#[tokio::test]
async fn native_backup_recover_multi_dc_custom_profile_encrypted_and_rollback() {
    let tmp = tempdir().expect("tempdir");
    let src_dir = tmp.path().join("src_store");
    let storage = StorageHandle::open_in_dir(&src_dir)
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&src_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let default_ns = Namespace::default();
    let work_ns = Namespace::new("work").expect("work ns");

    // 1. Seed default namespace with multi-DC auth keys (DC 1, 2, 4), media/cdn endpoints,
    //    profile metadata, updates_state + channel pts, and peers.
    let mut default_rec = NamespaceRecord::new(default_ns.clone(), "desktop", Some(2040), 2, 1_000);
    default_rec.user_id = Some(1001);
    default_rec.username = Some("mockuser".to_string());
    default_rec.first_name = Some("Mock".to_string());
    default_rec.last_name = Some("User".to_string());
    default_rec.is_bot = false;
    default_rec.secret_ref = Some(secrets.secret_ref_for(&default_ns));
    storage
        .upsert_namespace_profile(default_rec)
        .await
        .expect("upsert default profile");

    secrets
        .store_account(&AccountCredentials {
            namespace: default_ns.clone(),
            user_id: Some(1001),
            app_id: 2040,
            app_hash: Zeroizing::new(AppProfile::desktop().api_hash().to_string()),
            app_kind: "desktop".to_string(),
            dc_auth_keys: BTreeMap::from([
                (1, synthetic_auth_key(0x11)),
                (2, synthetic_auth_key(0x22)),
                (4, synthetic_auth_key(0x44)),
            ]),
            proxy_password: None,
        })
        .expect("store default creds");

    storage
        .save_dc_endpoints(
            &default_ns,
            &[
                DcEndpointRecord {
                    dc_id: 1,
                    ipv4: "127.0.0.1:10001".to_string(),
                    ipv6: "[::1]:10001".to_string(),
                    media_only_addr: Some("127.0.0.1:10002".to_string()),
                    cdn_addr: None,
                },
                DcEndpointRecord {
                    dc_id: 2,
                    ipv4: "127.0.0.1:10003".to_string(),
                    ipv6: "[::1]:10003".to_string(),
                    media_only_addr: Some("127.0.0.1:10004".to_string()),
                    cdn_addr: Some("127.0.0.1:10005".to_string()),
                },
                DcEndpointRecord {
                    dc_id: 4,
                    ipv4: "127.0.0.1:10006".to_string(),
                    ipv6: "[::1]:10006".to_string(),
                    media_only_addr: Some("127.0.0.1:10007".to_string()),
                    cdn_addr: None,
                },
            ],
            1_100,
        )
        .await
        .expect("save dc endpoints");

    rusqlite::Connection::open(storage.db_path())
        .expect("open seed connection")
        .execute_batch(
            "PRAGMA busy_timeout = 5000;
             INSERT INTO updates_state (namespace, pts, qts, date, seq, updated_at_ms)
                 VALUES ('default', 55, 6, 1700000000, 9, 1200);
             INSERT INTO channel_updates_state (namespace, channel_id, pts, updated_at_ms)
                 VALUES ('default', 2001, 77, 1200);",
        )
        .expect("seed updates_state");

    storage
        .upsert_peers(
            &default_ns,
            vec![CachedPeerRecord {
                kind: PeerIdKind::Channel,
                id: 2001,
                access_hash: Some(987_654),
                bot: None,
                is_self: None,
                username: Some("testchannel".to_string()),
                title: Some("Test Channel".to_string()),
                phone: None,
                contacts_hash: None,
            }],
            1_300,
        )
        .await
        .expect("upsert peers");

    // 2. Seed work namespace with custom profile, bot flag, and proxy_password.
    let mut work_rec = NamespaceRecord::new(work_ns.clone(), "custom", Some(99_999), 4, 1_400);
    work_rec.user_id = Some(2002);
    work_rec.username = Some("work_bot".to_string());
    work_rec.is_bot = true;
    work_rec.secret_ref = Some(secrets.secret_ref_for(&work_ns));
    storage
        .upsert_namespace_profile(work_rec)
        .await
        .expect("upsert work profile");
    secrets
        .store_account(&AccountCredentials {
            namespace: work_ns.clone(),
            user_id: Some(2002),
            app_id: 99_999,
            app_hash: Zeroizing::new("work_custom_hash".to_string()),
            app_kind: "custom".to_string(),
            dc_auth_keys: BTreeMap::from([(4, synthetic_auth_key(0xAA))]),
            proxy_password: Some(Zeroizing::new("proxy_pw_secret".to_string())),
        })
        .expect("store work creds");

    // 3. Export native bundle and verify Debug redaction.
    let exported = BackupManager::export_bundle(&storage, &secrets)
        .await
        .expect("export bundle");
    assert_eq!(exported.version, BACKUP_BUNDLE_VERSION);
    assert_eq!(exported.namespaces.len(), 2);
    let dbg_str = format!("{exported:?}");
    assert!(!dbg_str.contains("work_custom_hash"));
    assert!(!dbg_str.contains("proxy_pw_secret"));
    assert!(!dbg_str.contains(&STANDARD.encode(synthetic_auth_key(0x22).as_ref())));

    let plain_bak = tmp.path().join("out.backup.tdln");
    BackupManager::write_backup(&exported, &plain_bak, &BackupOptions::default())
        .expect("write plain backup");
    let plain_bytes = fs::read(&plain_bak).expect("read plain backup");
    let fcs = zstd::zstd_safe::get_frame_content_size(&plain_bytes)
        .expect("valid zstd frame header")
        .expect("Frame_Content_Size must be present in .backup.tdln header");
    assert!(fcs > 0, "Frame_Content_Size must be > 0");

    let enc_bak = tmp.path().join("out.backup.tdln.enc");
    fs::write(&enc_bak, b"previous archive").expect("existing encrypted file");
    let next_bak = BackupManager::write_backup_unique(
        &exported,
        &enc_bak,
        &BackupOptions {
            passphrase: Some(Zeroizing::new("correct-horse-battery".to_string())),
            compression_level: 3,
        },
    )
    .expect("write encrypted backup");
    assert_eq!(
        fs::read(&enc_bak).expect("existing file"),
        b"previous archive"
    );
    assert_eq!(next_bak, tmp.path().join("out-1.backup.tdln.enc"));
    let enc_bak = next_bak;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&plain_bak).expect("meta").permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&enc_bak).expect("meta").permissions().mode() & 0o777,
            0o600
        );
    }

    // Wrong passphrase fails closed.
    let err = BackupManager::read_backup(&enc_bak, Some("wrong"), MAX_BACKUP_UNCOMPRESSED_BYTES)
        .expect_err("wrong passphrase must fail");
    assert!(matches!(err, StorageError::BackupAuthFailed));

    // Correct passphrase reads back identically.
    let dec_bundle = BackupManager::read_backup(
        &enc_bak,
        Some("correct-horse-battery"),
        MAX_BACKUP_UNCOMPRESSED_BYTES,
    )
    .expect("read encrypted backup");
    assert_eq!(dec_bundle, exported);

    // 4. Import into a fresh destination store and verify 100% fidelity (all DC keys + profile + peers).
    let dst_dir = tmp.path().join("dst_store");
    let dst_storage = StorageHandle::open_in_dir(&dst_dir)
        .await
        .expect("open dst storage");
    let dst_secrets =
        SecretStore::open(&dst_dir, SecretBackendMode::EncryptedFileOnly).expect("open dst sec");

    let rep = BackupManager::import_bundle(&dst_storage, &dst_secrets, &dec_bundle, 5_000)
        .await
        .expect("import bundle");
    assert_eq!(rep.sessions_imported, 2);
    assert_eq!(rep.peers_imported, 1);
    assert_eq!(
        rep.namespaces_imported,
        vec![default_ns.clone(), work_ns.clone()]
    );

    let (rehydrated, creds) = dst_storage
        .load_session_rehydrated(&dst_secrets, &default_ns)
        .await
        .expect("load default")
        .expect("default present");
    assert_eq!(rehydrated.home_dc, 2);
    assert_eq!(creds.dc_auth_keys.len(), 3);
    assert_eq!(creds.dc_auth_keys[&1], synthetic_auth_key(0x11));
    assert_eq!(creds.dc_auth_keys[&2], synthetic_auth_key(0x22));
    assert_eq!(creds.dc_auth_keys[&4], synthetic_auth_key(0x44));
    let dc2_key_hex: String = synthetic_auth_key(0x22)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        rehydrated
            .dc_options
            .iter()
            .find(|o| o.id == 2)
            .and_then(|o| o.auth_key_hex.as_deref()),
        Some(dc2_key_hex.as_str())
    );
    assert_eq!(rehydrated.updates_state.pts, 55);
    assert_eq!(rehydrated.updates_state.channels.len(), 1);
    assert_eq!(rehydrated.media_only_endpoints.len(), 3);
    assert_eq!(rehydrated.cdn_endpoints.len(), 1);

    let restored_default_rec = dst_storage
        .get_namespace(&default_ns)
        .await
        .expect("get default rec")
        .expect("default rec");
    assert_eq!(restored_default_rec.username.as_deref(), Some("mockuser"));
    assert_eq!(restored_default_rec.first_name.as_deref(), Some("Mock"));
    assert_eq!(restored_default_rec.last_name.as_deref(), Some("User"));
    assert!(!restored_default_rec.is_bot);

    let restored_work_rec = dst_storage
        .get_namespace(&work_ns)
        .await
        .expect("get work rec")
        .expect("work rec");
    assert!(restored_work_rec.is_bot);
    assert_eq!(restored_work_rec.username.as_deref(), Some("work_bot"));
    let work_creds = dst_secrets.load_account(&work_ns).expect("work creds");
    assert_eq!(work_creds.app_kind, "custom");
    assert_eq!(work_creds.app_id, 99_999);
    assert_eq!(work_creds.app_hash.as_str(), "work_custom_hash");
    assert_eq!(
        work_creds.proxy_password.as_ref().map(|p| p.as_str()),
        Some("proxy_pw_secret")
    );
    // The import keeps the custom app hash and the proxy password out of SQLite.
    let dst_db = sqlite_file_bytes(dst_storage.db_path());
    let dst_db = String::from_utf8_lossy(&dst_db);
    assert!(!dst_db.contains("work_custom_hash"));
    assert!(!dst_db.contains("proxy_pw_secret"));

    // 5. Invalid bundle must fail in-memory staging before mutating SQLite or SecretStore!
    let mut bad_bundle = NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::new(),
    };
    bad_bundle.namespaces.insert(
        "new_ns".to_string(),
        NamespaceBackupEntry {
            app_kind: "builtin".to_string(),
            api_id: None,
            app_hash: None,
            proxy_password: None,
            home_dc: 2,
            user_id: Some(777),
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
            dc_auth_keys_b64: BTreeMap::from([(2, STANDARD.encode([0x77u8; 256]))]),
            dc_endpoints: Vec::new(),
            updates_state: None,
            peers: Vec::new(),
        },
    );
    bad_bundle.namespaces.insert(
        "broken_ns".to_string(),
        NamespaceBackupEntry {
            app_kind: "builtin".to_string(),
            api_id: None,
            app_hash: None,
            proxy_password: None,
            home_dc: 2,
            user_id: None,
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
            dc_auth_keys_b64: BTreeMap::from([(2, "!!!not_base64!!!".to_string())]),
            dc_endpoints: Vec::new(),
            updates_state: None,
            peers: Vec::new(),
        },
    );

    let err = BackupManager::import_bundle(&dst_storage, &dst_secrets, &bad_bundle, 9_000)
        .await
        .expect_err("corrupt bundle must fail");
    assert!(matches!(err, StorageError::BackupFormat(_)));
    let new_ns = Namespace::new("new_ns").expect("ns");
    assert!(
        dst_storage
            .get_namespace(&new_ns)
            .await
            .expect("get")
            .is_none(),
        "atomic validation must prevent partial SQLite import"
    );
    assert!(
        matches!(
            dst_secrets.load_account(&new_ns),
            Err(StorageError::SecretNotFound(_))
        ),
        "atomic validation must prevent partial SecretStore mutation"
    );

    storage.shutdown().await.expect("shutdown src");
    dst_storage.shutdown().await.expect("shutdown dst");
}

#[test]
fn backup_writer_rejects_bundles_exceeding_restore_limit() {
    let tmp = tempdir().expect("tempdir");
    let mut bundle = BackupManager::parse_bundle_json(
        br#"{"version":1,"namespaces":{"sample":{"app_kind":"builtin","home_dc":2}}}"#,
    )
    .expect("parse");
    bundle
        .namespaces
        .get_mut("sample")
        .expect("entry")
        .first_name = Some("x".repeat(MAX_BACKUP_UNCOMPRESSED_BYTES));
    let dst = tmp.path().join("huge.backup.tdln");
    let err = BackupManager::write_backup(&bundle, &dst, &BackupOptions::default())
        .expect_err("oversized bundle");
    assert!(matches!(
        err,
        StorageError::BackupTooLarge {
            limit_bytes: MAX_BACKUP_UNCOMPRESSED_BYTES
        }
    ));
    assert!(!dst.exists());
}

#[test]
fn recover_rejects_zstd_decompression_bomb_without_oom() {
    let tmp = tempdir().expect("tempdir");
    let bomb_path = tmp.path().join("bomb.backup.tdln");

    // Compress 8 MiB of zeros and enforce a 1 MiB cap to verify bounded streaming rejection.
    {
        let f = fs::File::create(&bomb_path).expect("create bomb");
        let mut enc = zstd::stream::Encoder::new(f, 3).expect("zstd");
        let chunk = vec![0u8; 64 * 1024];
        for _ in 0..128 {
            enc.write_all(&chunk).expect("write");
        }
        enc.finish().expect("finish");
    }

    let err = BackupManager::read_backup(&bomb_path, None, 1024 * 1024)
        .expect_err("zstd bomb exceeding cap must be rejected");
    assert!(matches!(
        err,
        StorageError::BackupTooLarge {
            limit_bytes: 1_048_576
        }
    ));
}

#[tokio::test]
async fn backup_import_rejects_non_positive_auth_key_dc_ids_and_i32_min_endpoints() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path())
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let ns = Namespace::new("work").expect("ns");

    let valid_b64 = STANDARD.encode([0x44u8; 256]);
    for bad_dc in [0i32, -2] {
        let bundle = NamespaceBackupBundle {
            version: BACKUP_BUNDLE_VERSION,
            namespaces: BTreeMap::from([(
                ns.as_str().to_string(),
                NamespaceBackupEntry {
                    api_id: Some(2040),
                    app_hash: Some("b18441a1ff607e10a989891a5462e627".to_string()),
                    app_kind: "desktop".to_string(),
                    home_dc: 2,
                    user_id: Some(1001),
                    username: None,
                    first_name: None,
                    last_name: None,
                    is_bot: false,
                    dc_auth_keys_b64: BTreeMap::from([(bad_dc, valid_b64.clone())]),
                    dc_endpoints: Vec::new(),
                    updates_state: None,
                    peers: Vec::new(),
                    proxy_password: None,
                },
            )]),
        };
        let err = BackupManager::import_bundle(&storage, &secrets, &bundle, 5_000)
            .await
            .expect_err("non-positive auth_key dc_id must fail BackupFormat");
        assert!(
            matches!(err, StorageError::BackupFormat(_)),
            "dc_id={bad_dc} got {err:?}"
        );
        assert!(secrets.load_account(&ns).is_err(), "must not mutate vault");
    }

    // Invalid namespace name and blank custom app_hash must also fail as BackupFormat.
    let bad_ns_bundle = NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(
            "../escape".to_string(),
            NamespaceBackupEntry {
                api_id: Some(2040),
                app_hash: None,
                app_kind: "desktop".to_string(),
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
                proxy_password: None,
            },
        )]),
    };
    let err_ns = BackupManager::import_bundle(&storage, &secrets, &bad_ns_bundle, 5_000)
        .await
        .expect_err("invalid backup namespace must fail");
    assert!(
        matches!(err_ns, StorageError::BackupFormat(_)),
        "expected BackupFormat for bad namespace, got {err_ns:?}"
    );

    let bad_custom_bundle = NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(
            ns.as_str().to_string(),
            NamespaceBackupEntry {
                api_id: Some(2040),
                app_hash: Some("   ".to_string()),
                app_kind: "custom".to_string(),
                home_dc: 2,
                user_id: None,
                username: None,
                first_name: None,
                last_name: None,
                is_bot: false,
                dc_auth_keys_b64: BTreeMap::from([(2, valid_b64.clone())]),
                dc_endpoints: Vec::new(),
                updates_state: None,
                peers: Vec::new(),
                proxy_password: None,
            },
        )]),
    };
    let err_custom = BackupManager::import_bundle(&storage, &secrets, &bad_custom_bundle, 5_000)
        .await
        .expect_err("blank custom app_hash must fail");
    assert!(
        matches!(err_custom, StorageError::BackupFormat(_)),
        "expected BackupFormat for blank custom app_hash, got {err_custom:?}"
    );

    let bad_ep_bundle = NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(
            ns.as_str().to_string(),
            NamespaceBackupEntry {
                api_id: Some(2040),
                app_hash: Some("b18441a1ff607e10a989891a5462e627".to_string()),
                app_kind: "desktop".to_string(),
                home_dc: 2,
                user_id: Some(1001),
                username: None,
                first_name: None,
                last_name: None,
                is_bot: false,
                dc_auth_keys_b64: BTreeMap::from([(2, valid_b64)]),
                dc_endpoints: vec![DcEndpointRecord {
                    dc_id: i32::MIN,
                    ipv4: "198.51.100.1:443".to_string(),
                    ipv6: "[::]:0".to_string(),
                    media_only_addr: None,
                    cdn_addr: None,
                }],
                updates_state: None,
                peers: Vec::new(),
                proxy_password: None,
            },
        )]),
    };
    let err = BackupManager::import_bundle(&storage, &secrets, &bad_ep_bundle, 5_000)
        .await
        .expect_err("i32::MIN dc_endpoint must fail BackupFormat");
    assert!(matches!(err, StorageError::BackupFormat(_)), "got {err:?}");
    assert!(secrets.load_account(&ns).is_err(), "must not mutate vault");

    // Write-side symmetry: store_account and save_session_split_with_proxy reject invalid DC IDs
    // before mutating vault or SQLite.
    for bad_dc in [0i32, -2, i32::MIN] {
        let bad_creds = AccountCredentials {
            namespace: ns.clone(),
            user_id: Some(1001),
            app_id: 2040,
            app_hash: Zeroizing::new("b18441a1ff607e10a989891a5462e627".to_string()),
            app_kind: "desktop".to_string(),
            dc_auth_keys: BTreeMap::from([(bad_dc, synthetic_auth_key(0x55))]),
            proxy_password: None,
        };
        let err = secrets
            .store_account(&bad_creds)
            .expect_err("store_account must reject non-positive DC id");
        assert!(matches!(err, StorageError::Domain(_)), "got {err:?}");
        assert!(secrets.load_account(&ns).is_err(), "must not mutate vault");
    }

    let bad_home_snap = SessionSnapshot {
        home_dc: 0,
        dc_options: Vec::new(),
        updates_state: SnapshotUpdatesState::default(),
        peers: Vec::new(),
        media_only_endpoints: std::collections::HashMap::new(),
        cdn_endpoints: std::collections::HashMap::new(),
    };
    let err = storage
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            (Some(1001), None),
            &bad_home_snap,
            5_000,
        )
        .await
        .expect_err("save_session_split must reject home_dc <= 0");
    assert!(matches!(err, StorageError::Domain(_)), "got {err:?}");

    let bad_media_snap = SessionSnapshot {
        home_dc: 2,
        dc_options: Vec::new(),
        updates_state: SnapshotUpdatesState::default(),
        peers: Vec::new(),
        media_only_endpoints: std::collections::HashMap::from([(
            i32::MIN,
            "198.51.100.1:443".parse().expect("addr"),
        )]),
        cdn_endpoints: std::collections::HashMap::new(),
    };
    let err = storage
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            (Some(1001), None),
            &bad_media_snap,
            5_000,
        )
        .await
        .expect_err("save_session_split must reject i32::MIN media_only endpoint");
    assert!(matches!(err, StorageError::Domain(_)), "got {err:?}");
    assert!(secrets.load_account(&ns).is_err(), "must not mutate vault");

    // `upsert_namespace_profile` must reject non-positive `home_dc`.
    for bad_home in [0, -2, i32::MIN] {
        let err = storage
            .upsert_namespace_profile(NamespaceRecord::new(
                ns.clone(),
                "desktop",
                Some(2040),
                bad_home,
                5_000,
            ))
            .await
            .expect_err("upsert_namespace_profile must reject home_dc <= 0");
        assert!(matches!(err, StorageError::Domain(_)), "got {err:?}");
    }

    // Negative dc_id rows exist solely for dual-stack IPv6 media_only/cdn sidecars and must not
    // carry primary IPv4/IPv6 addresses in backup imports.
    for (bad_v4, bad_v6) in [
        ("198.51.100.1:443", "[::]:0"),
        ("0.0.0.0:0", "[2001:db8::1]:443"),
    ] {
        let bad_neg_ep_bundle = NamespaceBackupBundle {
            version: BACKUP_BUNDLE_VERSION,
            namespaces: BTreeMap::from([(
                ns.as_str().to_string(),
                NamespaceBackupEntry {
                    api_id: Some(2040),
                    app_hash: Some("b18441a1ff607e10a989891a5462e627".to_string()),
                    app_kind: "desktop".to_string(),
                    home_dc: 2,
                    user_id: Some(1001),
                    username: None,
                    first_name: None,
                    last_name: None,
                    is_bot: false,
                    dc_auth_keys_b64: BTreeMap::from([(2, STANDARD.encode([0x44u8; 256]))]),
                    dc_endpoints: vec![DcEndpointRecord {
                        dc_id: -2,
                        ipv4: bad_v4.to_string(),
                        ipv6: bad_v6.to_string(),
                        media_only_addr: Some("[2001:db8::2]:443".to_string()),
                        cdn_addr: None,
                    }],
                    updates_state: None,
                    peers: Vec::new(),
                    proxy_password: None,
                },
            )]),
        };
        let err = BackupManager::import_bundle(&storage, &secrets, &bad_neg_ep_bundle, 5_000)
            .await
            .expect_err("negative dc_id carrying primary address must fail BackupFormat");
        assert!(matches!(err, StorageError::BackupFormat(_)), "got {err:?}");
        assert!(secrets.load_account(&ns).is_err(), "must not mutate vault");
    }

    // Valid negative dc_id sidecar (unspecified primaries + IPv6 media_only) imports, rehydrates,
    // and re-saves cleanly without producing a negative SnapshotDcOption.
    let valid_sidecar_bundle = NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(
            ns.as_str().to_string(),
            NamespaceBackupEntry {
                api_id: Some(2040),
                app_hash: Some("b18441a1ff607e10a989891a5462e627".to_string()),
                app_kind: "desktop".to_string(),
                home_dc: 2,
                user_id: Some(1001),
                username: None,
                first_name: None,
                last_name: None,
                is_bot: false,
                dc_auth_keys_b64: BTreeMap::from([(2, STANDARD.encode([0x44u8; 256]))]),
                dc_endpoints: vec![DcEndpointRecord {
                    dc_id: -2,
                    ipv4: "0.0.0.0:0".to_string(),
                    ipv6: "[::]:0".to_string(),
                    media_only_addr: Some("[2001:db8::2]:443".to_string()),
                    cdn_addr: None,
                }],
                updates_state: None,
                peers: Vec::new(),
                proxy_password: None,
            },
        )]),
    };
    BackupManager::import_bundle(&storage, &secrets, &valid_sidecar_bundle, 5_000)
        .await
        .expect("valid negative IPv6 sidecar bundle");
    let (rehydrated, _) = storage
        .load_session_rehydrated(&secrets, &ns)
        .await
        .expect("rehydrate sidecar")
        .expect("present");
    assert!(
        rehydrated.dc_options.iter().all(|o| o.id > 0),
        "rehydrated dc_options must never include negative ids"
    );
    assert_eq!(
        rehydrated.media_only_endpoints.get(&-2),
        Some(&"[2001:db8::2]:443".parse::<SocketAddr>().expect("v6"))
    );
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            (Some(1001), None),
            &rehydrated,
            5_001,
        )
        .await
        .expect("round-trip rehydrated session");

    // Corrupt SQLite rows must fail closed with DatabaseCorrupted on rehydration.
    let db_path = storage.db_path().to_path_buf();
    let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
    for (dc_id, ipv4) in [
        (0, "0.0.0.0:0"),
        (i32::MIN, "0.0.0.0:0"),
        (-3, "198.51.100.9:443"),
    ] {
        conn.execute(
            "INSERT INTO dc_endpoints (namespace, dc_id, ipv4, ipv6, media_only_addr, cdn_addr, updated_at_ms)
             VALUES (?1, ?2, ?3, '[::]:0', NULL, NULL, 5002)",
            rusqlite::params![ns.as_str(), dc_id, ipv4],
        )
        .expect("inject corrupt dc_endpoints row");
        let err = storage
            .load_session_rehydrated(&secrets, &ns)
            .await
            .expect_err("corrupt dc_endpoints row must fail closed");
        assert!(
            matches!(err, StorageError::DatabaseCorrupted(_)),
            "dc_id={dc_id} ipv4={ipv4} got {err:?}"
        );
        conn.execute(
            "DELETE FROM dc_endpoints WHERE namespace = ?1 AND dc_id = ?2",
            rusqlite::params![ns.as_str(), dc_id],
        )
        .expect("clean corrupt dc_endpoints row");
    }
    conn.execute(
        "UPDATE namespaces SET home_dc = 0 WHERE namespace = ?1",
        rusqlite::params![ns.as_str()],
    )
    .expect("inject corrupt home_dc");
    let err = storage
        .load_session_rehydrated(&secrets, &ns)
        .await
        .expect_err("corrupt home_dc <= 0 must fail closed");
    assert!(
        matches!(err, StorageError::DatabaseCorrupted(_)),
        "got {err:?}"
    );
    drop(conn);

    storage.shutdown().await.expect("shutdown");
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
