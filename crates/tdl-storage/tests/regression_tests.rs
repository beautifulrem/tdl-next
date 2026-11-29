use std::collections::BTreeMap;
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use tdl_core::{AppProfile, Namespace, TransferKind, TransferTask};
use tdl_protocol::{
    PeerIdKind, SessionSnapshot, SnapshotDcOption, SnapshotPeer, SnapshotUpdatesState,
};
use tdl_storage::{
    AccountCredentials, BACKUP_BUNDLE_VERSION, BackupManager, BackupOptions, CachedPeerRecord,
    MAX_BACKUP_UNCOMPRESSED_BYTES, NamespaceBackupBundle, NamespaceBackupEntry, SecretBackendMode,
    SecretStore, StorageError, StorageHandle, StorageOptions,
};
use tempfile::tempdir;
use zeroize::Zeroizing;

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
async fn late_mark_chunk_done_on_deleted_task_never_poisons_writer_actor() {
    let tmp = tempdir().expect("tempdir");
    let opts = StorageOptions {
        bitmap_flush_interval: Duration::from_secs(60),
        bitmap_flush_batch_size: 64,
        ..StorageOptions::in_data_dir(tmp.path())
    };
    let storage = StorageHandle::open(opts).await.expect("open");
    let ns = Namespace::default();

    let t1 = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    let t2 = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 101);
    let t3 = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 102);

    storage.upsert_task(&t1).await.expect("upsert t1");
    storage.upsert_task(&t3).await.expect("upsert t3");
    storage.delete_task(t1.id).await.expect("delete t1");

    // Mix a late mark_chunk_done on deleted t1 with a healthy mark_chunk_done on t3.
    storage
        .mark_chunk_done(t1.id, 8192, 0, 4096, None, 200)
        .await
        .expect("late mark_chunk_done queued");
    storage
        .mark_chunk_done(t3.id, 8192, 0, 4096, None, 201)
        .await
        .expect("healthy mark_chunk_done queued");

    storage
        .flush()
        .await
        .expect("flush must succeed despite stale t1 update");
    storage
        .upsert_task(&t2)
        .await
        .expect("upsert t2 must succeed after stale t1 update");

    // Stale overlay/DB entry for t1 must be gone, while t3's update committed cleanly.
    assert!(
        storage
            .get_resume_bitmap(t1.id)
            .await
            .expect("get t1 bm")
            .is_none(),
        "deleted task t1 must not remain in overlay or SQLite"
    );
    let t3_bm = storage
        .get_resume_bitmap(t3.id)
        .await
        .expect("get t3 bm")
        .expect("t3 bm exists");
    assert_eq!(t3_bm.completed_bytes(), 4096);

    storage.shutdown().await.expect("shutdown must succeed");
}

#[tokio::test]
async fn concurrent_mark_chunk_done_and_reset_bitmap_always_converge() {
    let tmp = tempdir().expect("tempdir");
    let opts = StorageOptions {
        bitmap_flush_interval: Duration::from_millis(2),
        bitmap_flush_batch_size: 2,
        ..StorageOptions::in_data_dir(tmp.path())
    };
    let storage = StorageHandle::open(opts).await.expect("open");
    let task = TransferTask::new(Namespace::default(), TransferKind::Download, 16_384, 100);
    storage.upsert_task(&task).await.expect("upsert");

    for iter in 0..80i64 {
        storage
            .reset_bitmap(task.id, 16_384, 200 + iter * 10)
            .await
            .expect("initial reset");
        storage
            .mark_chunk_done(task.id, 16_384, 0, 4096, None, 201 + iter * 10)
            .await
            .expect("seed chunk 0");
        storage.flush().await.expect("flush seed");

        let h1 = storage.clone();
        let h2 = storage.clone();
        let id = task.id;
        let ts = 202 + iter * 10;

        let mark_fut =
            tokio::spawn(async move { h1.mark_chunk_done(id, 16_384, 4096, 4096, None, ts).await });
        let reset_fut = tokio::spawn(async move { h2.reset_bitmap(id, 16_384, ts + 1).await });

        mark_fut.await.expect("join mark").expect("mark");
        reset_fut.await.expect("join reset").expect("reset");

        let overlay_bytes = storage
            .get_resume_bitmap(task.id)
            .await
            .expect("overlay")
            .expect("bm")
            .completed_bytes();
        storage.flush().await.expect("flush end");
        let sqlite_bytes = storage
            .get_resume_bitmap(task.id)
            .await
            .expect("sqlite")
            .expect("bm")
            .completed_bytes();

        assert_eq!(
            overlay_bytes, sqlite_bytes,
            "overlay/SQLite diverged on iter {iter}: overlay={overlay_bytes} vs sqlite={sqlite_bytes}"
        );
    }

    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn get_task_and_list_tasks_remain_strictly_monotonic_during_batch1_flushes() {
    let tmp = tempdir().expect("tempdir");
    let opts = StorageOptions {
        bitmap_flush_interval: Duration::from_millis(2),
        bitmap_flush_batch_size: 1,
        read_pool_size: 4,
        ..StorageOptions::in_data_dir(tmp.path())
    };
    let storage = StorageHandle::open(opts).await.expect("open");

    const CHUNK_COUNT: u64 = 1200;
    const CHUNK_LEN: u64 = 4096;
    let total_size = CHUNK_COUNT * CHUNK_LEN;

    let task = TransferTask::new(
        Namespace::default(),
        TransferKind::Download,
        total_size,
        100,
    );
    storage.upsert_task(&task).await.expect("upsert");

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();

    for r_idx in 0..8usize {
        let h = storage.clone();
        let id = task.id;
        let stop_flag = Arc::clone(&stop);
        readers.push(tokio::spawn(async move {
            let mut max_seen = 0u64;
            while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                let got = if r_idx % 4 == 0 {
                    h.get_task(id).await.expect("get_task").map(|t| t.bitmap)
                } else if r_idx % 4 == 1 {
                    h.list_tasks(None, None)
                        .await
                        .expect("list_tasks")
                        .into_iter()
                        .find(|t| t.id == id)
                        .map(|t| t.bitmap)
                } else if r_idx % 4 == 2 {
                    h.get_resume_bitmap(id).await.expect("get_resume_bitmap")
                } else {
                    h.get_bitmap_with_crc(id)
                        .await
                        .expect("get_bitmap_with_crc")
                        .map(|(bm, _)| bm)
                };
                if let Some(bm) = got {
                    let cur = bm.completed_bytes();
                    assert!(
                        cur >= max_seen,
                        "reader {r_idx} observed non-monotonic bitmap: saw {max_seen} then {cur}"
                    );
                    max_seen = cur;
                }
                tokio::task::yield_now().await;
            }
        }));
    }

    for i in 0..CHUNK_COUNT {
        storage
            .mark_chunk_done(
                task.id,
                total_size,
                i * CHUNK_LEN,
                CHUNK_LEN,
                None,
                200 + i as i64,
            )
            .await
            .expect("mark_chunk_done");
        if i % 4 == 0 {
            tokio::time::sleep(Duration::from_micros(150)).await;
        }
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for r in readers {
        r.await.expect("reader join");
    }

    storage.flush().await.expect("flush");
    let final_task = storage
        .get_task(task.id)
        .await
        .expect("get final")
        .expect("exists");
    assert_eq!(final_task.bitmap.completed_bytes(), total_size);
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn import_bundle_and_save_session_split_rollback_atomically_and_roundtrip_custom_profile() {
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
        .save_session_split(
            &secrets1,
            &ns_existing,
            &custom_profile,
            None,
            &old_snapshot,
            1000,
        )
        .await
        .expect("save initial custom session");

    // Verify Custom profile export_bundle -> write_backup -> read_backup -> import_bundle round-trip.
    let exported = BackupManager::export_bundle(&storage1, &secrets1)
        .await
        .expect("export custom profile");
    assert_eq!(exported.version, BACKUP_BUNDLE_VERSION);
    assert_eq!(exported.namespaces["existing_ns"].app_kind, "custom");

    let enc_bak = tmp.path().join("custom.backup.tdln.enc");
    BackupManager::write_backup(
        &exported,
        &enc_bak,
        &BackupOptions {
            passphrase: Some(Zeroizing::new("custom-backup-pass".to_string())),
            compression_level: 3,
        },
    )
    .expect("write encrypted backup");
    let read_back = BackupManager::read_backup(
        &enc_bak,
        Some("custom-backup-pass"),
        MAX_BACKUP_UNCOMPRESSED_BYTES,
    )
    .expect("read encrypted backup");

    let storage2 = StorageHandle::open_in_dir(&dir2).await.expect("open2");
    let secrets2 = SecretStore::open(&dir2, SecretBackendMode::EncryptedFileOnly).expect("sec2");
    BackupManager::import_bundle(&storage2, &secrets2, &read_back, 2000)
        .await
        .expect("import Custom profile round-trip must succeed");

    let (rehydrated2, creds2) = storage2
        .load_session_rehydrated(&secrets2, &ns_existing)
        .await
        .expect("load2")
        .expect("rehydrated2 exists");
    assert_eq!(creds2.app_kind, "custom");
    assert_eq!(creds2.app_id, 99_999);
    assert_eq!(creds2.app_hash.as_str(), "my_custom_hash_secret");
    assert_eq!(
        rehydrated2.dc_options[0].auth_key_hex.as_deref(),
        Some(old_key_hex.as_str())
    );

    // Ensure custom app_hash was NEVER leaked into plaintext SQLite.
    storage2.checkpoint_truncate().await.expect("ckpt");
    let db_bytes = fs::read(storage2.db_path()).expect("read sqlite");
    let db_lossy = String::from_utf8_lossy(&db_bytes);
    assert!(!db_lossy.contains("my_custom_hash_secret"));

    // Mid-import failure rollback test: shut down storage2 while secrets2 is live, then attempt
    // import_bundle updating existing_ns AND adding brand_new_ns, plus save_session_split on split_fail_ns.
    storage2.shutdown().await.expect("shutdown2");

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
        .save_session_split(
            &secrets2,
            &ns_split_fail,
            &custom_profile,
            None,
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
        .save_session_split(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            None,
            &base_snap,
            1000,
        )
        .await
        .expect("save session");
    storage
        .upsert_peers(
            &ns,
            &[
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

    let peers2 = storage2.list_peers(&ns).await.expect("list_peers");
    assert_eq!(
        peers2
            .iter()
            .find(|p| p.id == 0)
            .and_then(|p| p.contacts_hash),
        Some(987_654_321)
    );

    storage.shutdown().await.expect("shutdown");
    storage2.shutdown().await.expect("shutdown2");
}

#[tokio::test]
async fn writer_actor_recovers_after_transient_flush_failure_without_spinning() {
    let tmp = tempdir().expect("tempdir");
    let opts = StorageOptions {
        bitmap_flush_interval: Duration::from_millis(15),
        bitmap_flush_batch_size: 64,
        ..StorageOptions::in_data_dir(tmp.path())
    };
    let storage = StorageHandle::open(opts).await.expect("open");
    let task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    storage.upsert_task(&task).await.expect("upsert");

    // Stage chunk into overlay & writer actor before temporarily breaking chunk_bitmaps.
    storage
        .mark_chunk_done(task.id, 8192, 0, 4096, None, 200)
        .await
        .expect("mark_chunk_done");

    let ext_conn = rusqlite::Connection::open(storage.db_path()).expect("ext open");
    ext_conn
        .execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA legacy_alter_table = ON;
             ALTER TABLE chunk_bitmaps RENAME TO chunk_bitmaps_paused;",
        )
        .expect("rename table to force transient flush failure");

    // Allow the background flush timer to fire and hit transient failure + backoff.
    tokio::time::sleep(Duration::from_millis(55)).await;
    assert!(
        storage.flush().await.is_err(),
        "explicit flush must report error while table is unavailable"
    );

    // Restore table and verify pending bitmap flushes cleanly and clears overlay.
    ext_conn
        .execute_batch("ALTER TABLE chunk_bitmaps_paused RENAME TO chunk_bitmaps;")
        .expect("restore chunk_bitmaps");
    drop(ext_conn);

    storage
        .flush()
        .await
        .expect("flush must recover once transient SQLite failure clears");
    assert_eq!(storage.metrics().pending_overlay_bitmaps, 0);
    let bm = storage
        .get_resume_bitmap(task.id)
        .await
        .expect("get_resume_bitmap")
        .expect("bitmap exists");
    assert_eq!(bm.completed_bytes(), 4096);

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
        .save_session_split(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            Some(1001),
            &snap_u1,
            100,
        )
        .await
        .expect("save user 1001");
    storage
        .upsert_peers(
            &ns,
            &[CachedPeerRecord {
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

    // Re-saving the same user_id preserves enriched peer columns.
    storage
        .save_session_split(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            Some(1001),
            &snap_u1,
            102,
        )
        .await
        .expect("resave same user 1001");
    let peers_same = storage.list_peers(&ns).await.expect("list same");
    assert_eq!(peers_same.len(), 1);
    assert_eq!(peers_same[0].phone.as_deref(), Some("15550001"));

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
        .save_session_split(
            &secrets,
            &ns,
            &AppProfile::desktop(),
            Some(2002),
            &snap_u2,
            200,
        )
        .await
        .expect("save user 2002");
    let peers_switched = storage.list_peers(&ns).await.expect("list switched");
    assert_eq!(peers_switched.len(), 1);
    assert_eq!(peers_switched[0].id, 2002);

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
    assert!(storage.list_peers(&ns).await.expect("peers").is_empty());
    assert!(
        storage
            .load_updates_state(&ns)
            .await
            .expect("updates")
            .is_none()
    );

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
