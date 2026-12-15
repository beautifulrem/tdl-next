use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::sync::{Arc, Barrier};

use tdl_core::{
    AppProfile, ChunkBitmap, Namespace, TransferId, TransferKind, TransferState, TransferTask,
};
use tdl_protocol::{
    PeerIdKind, SessionSnapshot, SnapshotDcOption, SnapshotPeer, SnapshotUpdatesState,
};
use tdl_storage::{
    AccountCredentials, BACKUP_BUNDLE_VERSION, BackupManager, BackupOptions, CachedPeerRecord,
    NamespaceBackupBundle, NamespaceBackupEntry, SecretBackendMode, SecretStore, StorageError,
    StorageHandle,
};
use tempfile::tempdir;
use zeroize::Zeroizing;

fn query_peer_rows(
    db_path: &std::path::Path,
    ns: &Namespace,
) -> Vec<(i64, Option<String>, Option<i64>)> {
    let conn = rusqlite::Connection::open(db_path).expect("open sqlite");
    let mut stmt = conn
        .prepare("SELECT peer_id, phone, contacts_hash FROM peer_cache WHERE namespace = ?1 ORDER BY peer_id;")
        .expect("prepare peer_cache");
    stmt.query_map([ns.as_str()], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .expect("query peer_cache")
    .collect::<Result<Vec<_>, _>>()
    .expect("collect peer_cache")
}

fn has_updates_state(db_path: &std::path::Path, ns: &Namespace) -> bool {
    let conn = rusqlite::Connection::open(db_path).expect("open sqlite");
    conn.query_row(
        "SELECT 1 FROM updates_state WHERE namespace = ?1;",
        [ns.as_str()],
        |_| Ok(()),
    )
    .is_ok()
}

fn synthetic_auth_key(byte: u8) -> Zeroizing<[u8; 256]> {
    Zeroizing::new([byte; 256])
}

#[test]
fn concurrent_secret_store_eight_threads_barrier_never_corrupts_vault() {
    // Test both cloned SecretStore handles and independent SecretStore::open handles
    // against a fresh EncryptedFile vault.
    for independent_opens in [false, true] {
        let tmp = tempdir().expect("tempdir");
        let dir = tmp.path().join("vault");
        let base_store =
            SecretStore::open(&dir, SecretBackendMode::EncryptedFileOnly).expect("open vault");

        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::with_capacity(8);

        for i in 0..8usize {
            let b = Arc::clone(&barrier);
            let dir_c = dir.clone();
            let store_c = base_store.clone();
            handles.push(std::thread::spawn(move || {
                let store = if independent_opens {
                    SecretStore::open(&dir_c, SecretBackendMode::EncryptedFileOnly)
                        .expect("open independent store")
                } else {
                    store_c
                };
                let ns = Namespace::new(format!("acct_{i}")).expect("ns");
                let creds = AccountCredentials {
                    namespace: ns,
                    user_id: Some(1000 + i as i64),
                    app_id: 2040,
                    app_hash: Zeroizing::new(format!("hash_{i}")),
                    app_kind: "desktop".to_string(),
                    dc_auth_keys: BTreeMap::from([(2, synthetic_auth_key(0x20 + i as u8))]),
                    proxy_password: Some(Zeroizing::new(format!("pw_{i}"))),
                };
                b.wait();
                store.store_account(&creds)
            }));
        }

        for h in handles {
            h.join()
                .expect("thread join")
                .expect("store_account must succeed under concurrency");
        }

        let listed = base_store
            .list_account_namespaces()
            .expect("list_account_namespaces must succeed");
        assert_eq!(listed.len(), 8, "all 8 namespaces must be preserved");
        for i in 0..8usize {
            let ns = Namespace::new(format!("acct_{i}")).expect("ns");
            let loaded = base_store.load_account(&ns).expect("load_account");
            assert_eq!(loaded.user_id, Some(1000 + i as i64));
            assert_eq!(loaded.app_hash.as_str(), format!("hash_{i}"));
            assert_eq!(
                loaded.dc_auth_keys.get(&2).map(|k| k[0]),
                Some(0x20 + i as u8)
            );
        }
    }
}

#[tokio::test]
async fn import_bundle_and_save_session_split_roll_back_secrets_on_a_closed_writer() {
    let tmp = tempdir().expect("tempdir");
    let dir1 = tmp.path().join("store1");
    let dir2 = tmp.path().join("store2");

    let storage1 = StorageHandle::open_in_dir(&dir1).await.expect("open1");
    let secrets1 = SecretStore::open(&dir1, SecretBackendMode::EncryptedFileOnly).expect("sec1");

    let ns_existing = Namespace::new("existing_ns").expect("ns");
    let old_key_hex: String = synthetic_auth_key(0x11)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let old_snapshot = SessionSnapshot {
        home_dc: 2,
        dc_options: vec![SnapshotDcOption {
            id: 2,
            ipv4: SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 51), 443),
            ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
            auth_key_hex: Some(old_key_hex.clone()),
        }],
        updates_state: SnapshotUpdatesState::default(),
        peers: Vec::new(),
        media_only_endpoints: Default::default(),
        cdn_endpoints: Default::default(),
    };
    let custom_profile = AppProfile::custom(99_999, "my_custom_hash_secret").expect("custom");
    storage1
        .save_session_split_with_proxy(
            &secrets1,
            &ns_existing,
            &custom_profile,
            (None, None),
            &old_snapshot,
            1000,
        )
        .await
        .expect("save initial custom session");

    // Seed store 2 with the custom profile through a bundle import (the backup round trip
    // itself is pinned by secrets_backup_tests::native_backup_recover_multi_dc_custom_profile_encrypted_and_rollback).
    let exported = BackupManager::export_bundle(&storage1, &secrets1)
        .await
        .expect("export custom profile");
    let storage2 = StorageHandle::open_in_dir(&dir2).await.expect("open2");
    let secrets2 = SecretStore::open(&dir2, SecretBackendMode::EncryptedFileOnly).expect("sec2");
    BackupManager::import_bundle(&storage2, &secrets2, &exported, 2000)
        .await
        .expect("import custom profile");
    storage2.shutdown().await.expect("shutdown2");

    // Mid-import failure rollback test: with storage2 shut down while secrets2 is live, attempt
    // import_bundle updating existing_ns AND adding brand_new_ns, plus save_session_split on split_fail_ns.

    let mut update_bundle = exported.clone();
    let mut base_entry = exported.namespaces["existing_ns"].clone();
    base_entry.app_kind = "builtin".to_string();
    base_entry.api_id = None;
    base_entry.app_hash = None;
    update_bundle
        .namespaces
        .insert("brand_new_ns".to_string(), base_entry);
    // Overwrite existing_ns with desktop profile in the failing import.
    let existing_entry = update_bundle
        .namespaces
        .get_mut("existing_ns")
        .expect("existing_ns");
    existing_entry.app_kind = "desktop".to_string();
    existing_entry.api_id = None;
    existing_entry.app_hash = None;

    // Reopen a handle, then close it to simulate SQLite actor failure after SecretStore writes.
    let storage2_closed = StorageHandle::open_in_dir(&dir2).await.expect("reopen2");
    let closed_clone = storage2_closed.clone();
    storage2_closed.shutdown().await.expect("close handle");

    let err = BackupManager::import_bundle(&closed_clone, &secrets2, &update_bundle, 3000)
        .await
        .expect_err("closed writer must fail import_bundle");
    assert!(matches!(err, StorageError::ActorClosed));

    // SecretStore must have rolled back BOTH existing_ns (back to custom 99_999) AND brand_new_ns (deleted)!
    let rolled_back_creds = secrets2
        .load_account(&ns_existing)
        .expect("existing_ns must still exist with prior credentials");
    assert_eq!(rolled_back_creds.app_kind, "custom");
    assert_eq!(rolled_back_creds.app_id, 99_999);
    assert_eq!(rolled_back_creds.app_hash.as_str(), "my_custom_hash_secret");

    let brand_new_ns = Namespace::new("brand_new_ns").expect("ns");
    assert!(
        matches!(
            secrets2.load_account(&brand_new_ns),
            Err(StorageError::SecretNotFound(_))
        ),
        "brand_new_ns must be rolled back from SecretStore"
    );

    // Also verify save_session_split rolls back SecretStore on SQLite failure.
    let ns_split_fail = Namespace::new("split_fail_ns").expect("ns");
    let err2 = closed_clone
        .save_session_split_with_proxy(
            &secrets2,
            &ns_split_fail,
            &custom_profile,
            (None, None),
            &old_snapshot,
            4000,
        )
        .await
        .expect_err("closed writer must fail save_session_split");
    assert!(matches!(err2, StorageError::ActorClosed));
    assert!(
        matches!(
            secrets2.load_account(&ns_split_fail),
            Err(StorageError::SecretNotFound(_))
        ),
        "save_session_split failure must roll back SecretStore"
    );

    storage1.shutdown().await.expect("shutdown1");
}

#[tokio::test]
async fn contacts_hash_does_not_inject_zero_id_peer_and_roundtrips_via_export() {
    let tmp = tempdir().expect("tempdir");
    let dir1 = tmp.path().join("s1");
    let dir2 = tmp.path().join("s2");
    let storage = StorageHandle::open_in_dir(&dir1).await.expect("open");
    let secrets = SecretStore::open(&dir1, SecretBackendMode::EncryptedFileOnly).expect("secrets");

    let auth_key_hex: String = synthetic_auth_key(0x5A)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let base_snap = SessionSnapshot {
        home_dc: 2,
        dc_options: vec![SnapshotDcOption {
            id: 2,
            ipv4: SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 51), 443),
            ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
            auth_key_hex: Some(auth_key_hex),
        }],
        updates_state: SnapshotUpdatesState::default(),
        peers: vec![SnapshotPeer {
            id: 42_000,
            kind: PeerIdKind::User,
            access_hash: Some(777_888),
            bot: None,
            is_self: None,
        }],
        media_only_endpoints: Default::default(),
        cdn_endpoints: Default::default(),
    };

    let ns = Namespace::default();
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            (None, None),
            &base_snap,
            1000,
        )
        .await
        .expect("save session");
    storage
        .upsert_peers(
            &ns,
            vec![
                CachedPeerRecord {
                    kind: PeerIdKind::User,
                    id: 0,
                    access_hash: None,
                    bot: None,
                    is_self: None,
                    username: None,
                    title: None,
                    phone: None,
                    contacts_hash: Some(987_654_321),
                },
                CachedPeerRecord {
                    kind: PeerIdKind::User,
                    id: 42_000,
                    access_hash: Some(777_888),
                    bot: None,
                    is_self: None,
                    username: None,
                    title: None,
                    phone: None,
                    contacts_hash: None,
                },
            ],
            1001,
        )
        .await
        .expect("upsert peers");

    let (rehydrated, _) = storage
        .load_session_rehydrated(&secrets, &ns)
        .await
        .expect("load")
        .expect("exists");

    assert!(
        !rehydrated.peers.iter().any(|p| p.id == 0),
        "SessionSnapshot.peers must not contain synthetic id=0 peer: {:?}",
        rehydrated.peers
    );
    assert_eq!(rehydrated.peers.len(), 1);
    assert_eq!(rehydrated.peers[0].id, 42_000);

    let exported = BackupManager::export_bundle(&storage, &secrets)
        .await
        .expect("export");
    let storage2 = StorageHandle::open_in_dir(&dir2).await.expect("open2");
    let secrets2 = SecretStore::open(&dir2, SecretBackendMode::EncryptedFileOnly).expect("sec2");
    BackupManager::import_bundle(&storage2, &secrets2, &exported, 2000)
        .await
        .expect("import");

    let peers2 = query_peer_rows(storage2.db_path(), &ns);
    assert_eq!(
        peers2.iter().find(|(id, _, _)| *id == 0).and_then(|p| p.2),
        Some(987_654_321)
    );

    storage.shutdown().await.expect("shutdown");
    storage2.shutdown().await.expect("shutdown2");
}

#[tokio::test]
async fn profile_backfill_cannot_recreate_or_overwrite_an_account() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let ns = Namespace::default();
    let fill = |id, name: &str| {
        storage.backfill_profile(
            &ns,
            tdl_protocol::UserSummary {
                id,
                access_hash: None,
                phone: None,
                username: Some(name.into()),
                first_name: None,
                last_name: None,
                is_bot: false,
            },
            200,
        )
    };
    fill(1001, "stale")
        .await
        .expect("late response after logout");
    assert!(storage.get_namespace(&ns).await.expect("query").is_none());
    let mut current = tdl_storage::NamespaceRecord::new(ns.clone(), "builtin", None, 4, 100);
    current.user_id = Some(2002);
    storage
        .upsert_namespace_profile(current.clone())
        .await
        .expect("seed");
    fill(1001, "stale")
        .await
        .expect("late response after restore");
    assert_eq!(
        storage.get_namespace(&ns).await.expect("query").as_ref(),
        Some(&current)
    );
    fill(2002, "current").await.expect("same account");
    fill(2002, "old").await.expect("out-of-order response");
    let record = storage
        .get_namespace(&ns)
        .await
        .expect("query")
        .expect("present");
    assert_eq!(record.username.as_deref(), Some("current"));
    assert_eq!(record.home_dc, 4);
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn user_switch_and_secretless_recover_purge_stale_peers_secrets_and_updates() {
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("store");
    let storage = StorageHandle::open_in_dir(&dir).await.expect("open");
    let secrets = SecretStore::open(&dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let ns = Namespace::new("shared_ns").expect("ns");

    let key1_hex: String = synthetic_auth_key(0x21)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let snap_u1 = SessionSnapshot {
        home_dc: 2,
        dc_options: vec![SnapshotDcOption {
            id: 2,
            ipv4: SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 51), 443),
            ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
            auth_key_hex: Some(key1_hex),
        }],
        updates_state: SnapshotUpdatesState {
            pts: 55,
            qts: 1,
            date: 1700,
            seq: 2,
            channels: Vec::new(),
        },
        peers: vec![SnapshotPeer {
            id: 1001,
            kind: PeerIdKind::User,
            access_hash: Some(111_111),
            bot: Some(false),
            is_self: Some(true),
        }],
        media_only_endpoints: Default::default(),
        cdn_endpoints: Default::default(),
    };

    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            (Some(1001), None),
            &snap_u1,
            100,
        )
        .await
        .expect("save user 1001");
    storage
        .upsert_peers(
            &ns,
            vec![CachedPeerRecord {
                kind: PeerIdKind::User,
                id: 1001,
                access_hash: Some(111_111),
                bot: Some(false),
                is_self: Some(true),
                username: Some("user_one".to_string()),
                title: None,
                phone: Some("15550001".to_string()),
                contacts_hash: None,
            }],
            101,
        )
        .await
        .expect("enrich user 1001 peer");

    let mut download = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 101);
    download.state = TransferState::Paused;
    storage.upsert_task(&download).await.expect("paused task");
    let rewrite = format!("download_rewrite:{}", download.id);
    storage
        .save_app_metadata(&rewrite, "true", 101)
        .await
        .expect("rewrite");
    storage
        .mark_download_chunk_done(download.id, 8192, 4096, &[7; 4096], None, 101)
        .await
        .expect("chunk");
    // Re-saving the same user_id preserves enriched peer columns and download state.
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            (Some(1001), None),
            &snap_u1,
            102,
        )
        .await
        .expect("resave same user 1001");
    let peers_same = query_peer_rows(storage.db_path(), &ns);
    assert_eq!(peers_same.len(), 1);
    assert_eq!(peers_same[0].1.as_deref(), Some("15550001"));
    assert!(storage.get_task(download.id).await.expect("get").is_some());
    assert_eq!(
        storage
            .get_app_metadata(&rewrite)
            .await
            .expect("get")
            .as_deref(),
        Some("true")
    );

    // Logging a different user_id (2002) into the same namespace must purge user 1001's peers.
    let key2_hex: String = synthetic_auth_key(0x32)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let snap_u2 = SessionSnapshot {
        peers: vec![SnapshotPeer {
            id: 2002,
            kind: PeerIdKind::User,
            access_hash: Some(222_222),
            bot: Some(false),
            is_self: Some(true),
        }],
        dc_options: vec![SnapshotDcOption {
            id: 2,
            ipv4: SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 51), 443),
            ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
            auth_key_hex: Some(key2_hex),
        }],
        ..snap_u1
    };
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            (Some(2002), None),
            &snap_u2,
            200,
        )
        .await
        .expect("save user 2002");
    storage
        .upsert_peers_for_account(
            &ns,
            1001,
            snap_u1.peers.iter().map(CachedPeerRecord::from).collect(),
            201,
        )
        .await
        .expect("stale backend shutdown");
    let peers_switched = query_peer_rows(storage.db_path(), &ns);
    assert_eq!(peers_switched.len(), 1);
    assert_eq!(peers_switched[0].0, 2002);
    assert!(storage.get_task(download.id).await.expect("get").is_none());
    assert!(
        storage
            .get_app_metadata(&rewrite)
            .await
            .expect("get")
            .is_none()
    );
    assert!(
        storage
            .list_app_metadata_prefix("download_crc:")
            .await
            .expect("get")
            .is_empty()
    );

    // Importing a metadata-only (has_secrets == false) backup entry for `ns` must purge
    // pre-existing SecretStore credentials, peer_cache, and updates_state.
    let secretless_bundle = NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(
            "shared_ns".to_string(),
            NamespaceBackupEntry {
                app_kind: "desktop".to_string(),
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
            },
        )]),
    };
    BackupManager::import_bundle(&storage, &secrets, &secretless_bundle, 300)
        .await
        .expect("import secretless bundle");
    assert!(matches!(
        secrets.load_account(&ns),
        Err(StorageError::SecretNotFound(_))
    ));
    assert!(
        !secrets
            .list_account_namespaces()
            .expect("list ns")
            .contains(&ns)
    );
    assert!(query_peer_rows(storage.db_path(), &ns).is_empty());
    assert!(!has_updates_state(storage.db_path(), &ns));

    storage.shutdown().await.expect("shutdown");
}

#[test]
fn oversized_encrypted_backup_returns_backup_too_large_instead_of_auth_failed() {
    let tmp = tempdir().expect("tempdir");
    // Generate high-entropy peer titles so compressed ciphertext exceeds small_cap + 1024.
    let mut peers = Vec::new();
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    for i in 0..80i64 {
        let mut s = String::with_capacity(64);
        for _ in 0..8 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            s.push_str(&format!("{state:016x}"));
        }
        peers.push(CachedPeerRecord {
            kind: PeerIdKind::User,
            id: 10_000 + i,
            access_hash: Some(state as i64),
            bot: Some(false),
            is_self: Some(false),
            username: None,
            title: Some(s),
            phone: None,
            contacts_hash: None,
        });
    }

    let bundle = NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(
            "default".to_string(),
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
                dc_auth_keys_b64: BTreeMap::new(),
                dc_endpoints: Vec::new(),
                updates_state: None,
                peers,
            },
        )]),
    };

    let enc_path = tmp.path().join("big.backup.tdln.enc");
    BackupManager::write_backup(
        &bundle,
        &enc_path,
        &BackupOptions {
            passphrase: Some(Zeroizing::new("valid-passphrase".to_string())),
            compression_level: 1,
        },
    )
    .expect("write encrypted backup");

    let err = BackupManager::read_backup(&enc_path, Some("valid-passphrase"), 512)
        .expect_err("must reject oversized encrypted backup");
    assert!(
        matches!(err, StorageError::BackupTooLarge { limit_bytes: 512 }),
        "expected BackupTooLarge(512), got {err:?}"
    );
}

#[tokio::test]
async fn mark_chunk_done_resize_syncs_tasks_total_size_across_overlay_flush_and_reconcile() {
    let tmp = tempdir().expect("tempdir");
    let dir = tmp.path().join("store");
    let storage = StorageHandle::open_in_dir(&dir).await.expect("open");
    let ns = Namespace::new("resize_ns").expect("ns");
    let id = TransferId::new();
    let task = TransferTask {
        id,
        namespace: ns.clone(),
        kind: TransferKind::Download,
        state: TransferState::Running,
        media: None,
        destination: Some(tmp.path().join("grow.bin")),
        staging_path: Some(tmp.path().join("grow.bin.part")),
        bitmap: ChunkBitmap::new(0),
        created_at_ms: 100,
        updated_at_ms: 100,
        rate_limit_until_ms: None,
        attempt: 0,
        last_error: None,
    };
    storage.upsert_task(&task).await.expect("upsert");

    // Mark a chunk whose total_size grew beyond the initial task total_size (0 -> 8192).
    storage
        .mark_chunk_done(id, 8192, 0, 8192, Some(0x1234_5678), 200)
        .await
        .expect("mark_chunk_done");

    // Pre-flush read must see the resized overlay bitmap rather than dropping it.
    let pre_flush = storage
        .get_task(id)
        .await
        .expect("pre-flush get_task")
        .expect("task present");
    assert_eq!(pre_flush.bitmap.total_size(), 8192);
    assert_eq!(pre_flush.bitmap.completed_bytes(), 8192);

    // Flush must update both chunk_bitmaps.total_size and tasks.total_size atomically.
    storage.flush().await.expect("flush");
    let post_flush = storage
        .get_task(id)
        .await
        .expect("post-flush get_task")
        .expect("task present");
    assert_eq!(post_flush.bitmap.total_size(), 8192);
    assert_eq!(post_flush.bitmap.completed_bytes(), 8192);

    // Startup reconciliation must also parse the task without InvalidChunkSpec errors.
    let report = storage
        .reconcile_on_startup(300)
        .await
        .expect("reconcile_on_startup");
    assert_eq!(report.paused_interrupted, vec![id]);

    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn download_checksum_bounds_are_checked_before_queuing_progress() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let max = tdl_protocol::MAX_DOWNLOAD_CHUNK_SIZE as usize;
    let bytes = vec![7; max * 2];
    let size = bytes.len() as u64;
    let task = TransferTask::new(Namespace::default(), TransferKind::Download, size, 100);
    storage.upsert_task(&task).await.expect("upsert");
    let part = tmp.path().join("download.part");
    std::fs::write(&part, &bytes).expect("stage");
    for (offset, len) in [
        (0, 0),
        (0, max + 1),
        (0, max * 2),
        (size - 1, 2),
        (u64::MAX, 1),
    ] {
        let result = storage
            .mark_download_chunk_done(task.id, size, offset, &bytes[..len], None, 101)
            .await;
        assert!(
            matches!(
                result,
                Err(StorageError::Domain(tdl_core::CoreError::InvalidChunkSpec(
                    _
                )))
            ),
            "offset={offset}, len={len}: {result:?}"
        );
    }
    assert_eq!(storage.metrics().pending_overlay_bitmaps, 0);
    storage.flush().await.expect("flush");
    assert!(
        storage
            .list_app_metadata_prefix("download_crc:")
            .await
            .expect("checks")
            .is_empty()
    );

    for (offset, len) in [(0, max), (size - 1, 1)] {
        storage
            .mark_download_chunk_done(task.id, size, offset, &bytes[..len], None, 102)
            .await
            .expect("valid chunk");
    }
    storage.flush().await.expect("flush");
    let bitmap = storage
        .get_task(task.id)
        .await
        .expect("task")
        .expect("present")
        .bitmap;
    let valid = storage
        .verify_download_chunks(task.id, part, bitmap)
        .await
        .expect("verify");
    assert_eq!(valid.completed_bytes(), max as u64 + 1);
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn reconcile_checks_the_entire_file_after_a_rename_and_releases_checksums() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let mut ids = Vec::new();
    let bytes = vec![7; 8192];
    for corrupt in [false, true] {
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        task.state = TransferState::Running;
        let dest = tmp.path().join(task.id.to_string());
        task.staging_path = Some(dest.with_extension("part"));
        task.destination = Some(dest.clone());
        storage.upsert_task(&task).await.expect("upsert");
        for offset in [4096, 0] {
            storage
                .mark_download_chunk_done(
                    task.id,
                    8192,
                    offset,
                    &bytes[..4096],
                    (offset == 0).then(|| tdl_storage::compute_part_header_crc32(&bytes)),
                    101,
                )
                .await
                .expect("record download");
        }
        let mut published = bytes.clone();
        if corrupt {
            published[6000] ^= 1;
        }
        std::fs::write(dest, published).expect("publish");
        ids.push(task.id);
    }
    storage.flush().await.expect("flush");
    assert_eq!(
        storage
            .list_app_metadata_prefix("download_crc:")
            .await
            .expect("checks")
            .len(),
        4
    );
    storage.shutdown().await.expect("shutdown");
    let storage = StorageHandle::open_in_dir(tmp.path())
        .await
        .expect("reopen");
    let report = storage.reconcile_on_startup(102).await.expect("reconcile");
    assert_eq!(report.finalized_completed, [ids[0]]);
    assert_eq!(report.bitmaps_reset, [ids[1]]);
    assert!(
        storage
            .list_app_metadata_prefix("download_crc:")
            .await
            .expect("cleanup")
            .is_empty()
    );
    storage.shutdown().await.expect("shutdown");
}

mod history;
mod session_metadata;
