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

#[tokio::test]
async fn purge_namespace_and_user_switch_clean_namespace_app_metadata() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path())
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let ns_a = Namespace::new("work").expect("ns_a");
    let ns_b = Namespace::new("work_2").expect("ns_b");

    let task_a = TransferTask::new(ns_a.clone(), TransferKind::Upload, 4096, 100);
    let task_b = TransferTask::new(ns_b.clone(), TransferKind::Upload, 4096, 101);
    let download_a = TransferTask::new(ns_a.clone(), TransferKind::Download, 4096, 102);
    let download_b = TransferTask::new(ns_b.clone(), TransferKind::Download, 4096, 103);
    storage.upsert_task(&task_a).await.expect("upsert a");
    storage.upsert_task(&task_b).await.expect("upsert b");
    for task in [&download_a, &download_b] {
        storage.upsert_task(task).await.expect("upsert download");
    }

    for (k, v) in [
        ("upload_idem:work:abc123", "{\"completed\":true}"),
        ("upload_idem:work_2:def456", "{\"completed\":true}"),
        (&format!("upload_state:{}", task_a.id), "{}"),
        (&format!("dl_retry:{}", task_a.id), "x"),
        (&format!("task_started:{}", task_a.id), "100"),
        (&format!("upload_retry:{}", task_a.id), "y"),
        (&format!("upload_state:{}", task_b.id), "{}"),
        (&format!("download_rewrite:{}", download_a.id), "true"),
        (&format!("download_rewrite:{}", download_b.id), "true"),
        ("global_unrelated", "keep"),
    ] {
        storage
            .save_app_metadata(k, v, 200)
            .await
            .expect("save meta");
    }

    // Purging `work` deletes its upload_idem and task-scoped metadata, never touching `work_2`.
    storage
        .purge_namespace_all(&secrets, &ns_a)
        .await
        .expect("purge work");
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work:abc123")
            .await
            .expect("get"),
        None
    );
    for prefix in [
        "upload_state:",
        "dl_retry:",
        "upload_retry:",
        "task_started:",
    ] {
        assert_eq!(
            storage
                .get_app_metadata(&format!("{prefix}{}", task_a.id))
                .await
                .expect("get"),
            None
        );
    }
    for (task, expected) in [(&download_a, None), (&download_b, Some("true"))] {
        assert_eq!(
            storage
                .get_app_metadata(&format!("download_rewrite:{}", task.id))
                .await
                .expect("get rewrite policy")
                .as_deref(),
            expected
        );
    }
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:def456")
            .await
            .expect("get"),
        Some("{\"completed\":true}".to_string())
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        Some("{}".to_string())
    );
    assert_eq!(
        storage
            .get_app_metadata("global_unrelated")
            .await
            .expect("get"),
        Some("keep".to_string())
    );

    // Switching user_id inside `work_2` also clears `upload_idem:work_2:*`.
    let make_snap = |seed: u8| SessionSnapshot {
        home_dc: 2,
        dc_options: vec![SnapshotDcOption {
            id: 2,
            ipv4: SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 51), 443),
            ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
            auth_key_hex: Some(
                synthetic_auth_key(seed)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
            ),
        }],
        updates_state: SnapshotUpdatesState::default(),
        peers: Vec::new(),
        media_only_endpoints: Default::default(),
        cdn_endpoints: Default::default(),
    };
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(1001), None),
            &make_snap(0x11),
            1000,
        )
        .await
        .expect("save user 1001");
    // Initial user_id None -> Some(1001) does not wipe same-account upload_idem.
    assert!(
        storage
            .get_app_metadata("upload_idem:work_2:def456")
            .await
            .expect("get")
            .is_some()
    );

    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(2002), None),
            &make_snap(0x22),
            1001,
        )
        .await
        .expect("save user 2002");
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:def456")
            .await
            .expect("get"),
        None,
        "switching Telegram user inside a namespace must clear upload_idem records"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "switching Telegram user inside a namespace must clear auth_key-scoped upload_state"
    );

    // Re-seed metadata under user 2002, then import a secretless backup with user_id = None:
    // both upload_idem and upload_state must be purged.
    assert!(storage.get_task(task_b.id).await.expect("get").is_none());
    storage.upsert_task(&task_b).await.expect("user 2002 task");
    storage
        .save_app_metadata("upload_idem:work_2:user2002", "{\"completed\":true}", 1002)
        .await
        .expect("reseed idem");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1002)
        .await
        .expect("reseed state");
    let src_dir = tempdir().expect("src_dir");
    let src_storage = StorageHandle::open_in_dir(src_dir.path())
        .await
        .expect("src storage");
    let src_secrets = SecretStore::open(src_dir.path(), SecretBackendMode::EncryptedFileOnly)
        .expect("src secrets");
    src_storage
        .upsert_peers(
            &ns_b,
            vec![CachedPeerRecord {
                kind: PeerIdKind::User,
                id: 55,
                access_hash: Some(1),
                bot: None,
                is_self: None,
                username: None,
                title: None,
                phone: None,
                contacts_hash: None,
            }],
            1002,
        )
        .await
        .expect("seed secretless ns");
    let bundle = BackupManager::export_bundle(&src_storage, &src_secrets)
        .await
        .expect("export secretless");
    src_storage.shutdown().await.expect("shutdown src");
    BackupManager::import_bundle(&storage, &secrets, &bundle, 1003)
        .await
        .expect("import secretless");
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:user2002")
            .await
            .expect("get"),
        None,
        "secretless backup import with user_id=None must clear previous user's upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "secretless backup import removing credentials must clear upload_state"
    );

    // Auth-key replacement edge cases under `save_session_split_with_proxy`:
    // (a) Same-user additive DC key preserves both upload_idem and upload_state.
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(3003), None),
            &make_snap(0x33),
            1010,
        )
        .await
        .expect("save user 3003 K1");
    assert!(storage.get_task(task_b.id).await.expect("get").is_none());
    storage.upsert_task(&task_b).await.expect("user 3003 task");
    storage
        .save_app_metadata("upload_idem:work_2:u3003", "{\"completed\":true}", 1011)
        .await
        .expect("seed idem 3003");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1011)
        .await
        .expect("seed state 3003");
    let mut additive_snap = make_snap(0x33);
    additive_snap.dc_options.push(SnapshotDcOption {
        id: 4,
        ipv4: SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 91), 443),
        ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
        auth_key_hex: Some(
            synthetic_auth_key(0x44)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        ),
    });
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(3003), None),
            &additive_snap,
            1012,
        )
        .await
        .expect("additive foreign DC key");
    assert!(
        storage
            .get_app_metadata("upload_idem:work_2:u3003")
            .await
            .expect("get")
            .is_some(),
        "additive DC key must preserve upload_idem"
    );
    assert!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get")
            .is_some(),
        "additive DC key must preserve upload_state"
    );

    // (b) Same-user key rotation (K1 -> K2) clears auth_key-scoped upload_state while keeping upload_idem.
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(3003), None),
            &make_snap(0x55),
            1013,
        )
        .await
        .expect("same-user key rotation");
    assert!(
        storage
            .get_app_metadata("upload_idem:work_2:u3003")
            .await
            .expect("get")
            .is_some(),
        "same-user key rotation must preserve upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "same-user key rotation must clear auth_key-scoped upload_state"
    );

    // (c) Replacing existing key K2 (user 3003) with anonymous K3 (user_id=None) clears user_id,
    //     upload_idem, and upload_state.
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1014)
        .await
        .expect("reseed state");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (None, None),
            &make_snap(0x66),
            1015,
        )
        .await
        .expect("anonymous key replacement");
    assert_eq!(
        storage
            .get_namespace(&ns_b)
            .await
            .expect("get ns")
            .expect("ns")
            .user_id,
        None,
        "anonymous key replacement must not inherit prior user_id"
    );
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:u3003")
            .await
            .expect("get"),
        None,
        "anonymous key replacement must clear prior user's upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "anonymous key replacement must clear prior auth_key's upload_state"
    );

    // (d) Replacing anonymous existing key K3 (prev.user_id=None) with user 4004 key K4 clears both.
    assert!(storage.get_task(task_b.id).await.expect("get").is_none());
    storage.upsert_task(&task_b).await.expect("anonymous task");
    storage
        .save_app_metadata("upload_idem:work_2:anon", "{\"completed\":true}", 1016)
        .await
        .expect("seed anon idem");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1016)
        .await
        .expect("seed anon state");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(4004), None),
            &make_snap(0x77),
            1017,
        )
        .await
        .expect("anon K3 -> user 4004 K4");
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:anon")
            .await
            .expect("get"),
        None,
        "replacing prior anonymous auth key with new user must clear upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "replacing prior anonymous auth key with new user must clear upload_state"
    );

    // (e) Same-session anonymous refresh (user_id=None, unchanged prior auth keys) preserves
    //     existing user_id, peers, upload_idem, and upload_state.
    assert!(storage.get_task(task_b.id).await.expect("get").is_none());
    storage.upsert_task(&task_b).await.expect("user 4004 task");
    storage
        .upsert_peers(
            &ns_b,
            vec![CachedPeerRecord {
                kind: PeerIdKind::User,
                id: 4004,
                access_hash: Some(400_499),
                bot: Some(false),
                is_self: Some(true),
                username: Some("u4004".to_string()),
                title: Some("User 4004".to_string()),
                phone: None,
                contacts_hash: None,
            }],
            1018,
        )
        .await
        .expect("seed peer 4004");
    storage
        .save_app_metadata("upload_idem:work_2:u4004", "{\"completed\":true}", 1018)
        .await
        .expect("seed idem 4004");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1018)
        .await
        .expect("seed state 4004");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (None, None),
            &make_snap(0x77),
            1019,
        )
        .await
        .expect("same-key anonymous refresh");
    assert_eq!(
        storage
            .get_namespace(&ns_b)
            .await
            .expect("get ns")
            .expect("ns")
            .user_id,
        Some(4004),
        "same-key anonymous refresh must preserve existing user_id"
    );
    assert!(
        !query_peer_rows(storage.db_path(), &ns_b).is_empty(),
        "same-key anonymous refresh must preserve peers"
    );
    assert!(
        storage
            .get_app_metadata("upload_idem:work_2:u4004")
            .await
            .expect("get")
            .is_some(),
        "same-key anonymous refresh must preserve upload_idem"
    );
    assert!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get")
            .is_some(),
        "same-key anonymous refresh must preserve upload_state"
    );

    // (f) Secretless WithoutSession import retaining user_id=Some(4004) followed by an anonymous
    //     session save (user_id=None, no prior auth keys in SecretStore) must NOT inherit user_id,
    //     peers, upload_idem, or upload_state.
    let secretless_keep_uid = NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(
            ns_b.to_string(),
            NamespaceBackupEntry {
                app_kind: "desktop".to_string(),
                api_id: Some(2040),
                app_hash: None,
                proxy_password: None,
                home_dc: 2,
                user_id: Some(4004),
                username: Some("u4004".to_string()),
                first_name: Some("User".to_string()),
                last_name: None,
                is_bot: false,
                dc_auth_keys_b64: BTreeMap::new(),
                dc_endpoints: Vec::new(),
                updates_state: None,
                peers: vec![CachedPeerRecord {
                    kind: PeerIdKind::User,
                    id: 4004,
                    access_hash: Some(400_499),
                    bot: Some(false),
                    is_self: Some(true),
                    username: Some("u4004".to_string()),
                    title: Some("User 4004".to_string()),
                    phone: None,
                    contacts_hash: None,
                }],
            },
        )]),
    };
    BackupManager::import_bundle(&storage, &secrets, &secretless_keep_uid, 1020)
        .await
        .expect("import secretless keep uid");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1021)
        .await
        .expect("reseed state after secretless");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (None, None),
            &make_snap(0x88),
            1022,
        )
        .await
        .expect("anonymous takeover after secretless import");
    let after_takeover = storage
        .get_namespace(&ns_b)
        .await
        .expect("get ns")
        .expect("ns");
    assert_eq!(
        after_takeover.user_id, None,
        "anonymous save without prior auth keys must not inherit prior user_id"
    );
    assert_eq!(after_takeover.username, None);
    assert_eq!(after_takeover.first_name, None);
    assert!(
        query_peer_rows(storage.db_path(), &ns_b).is_empty(),
        "anonymous save without prior auth keys must clear stale peers"
    );
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:u4004")
            .await
            .expect("get"),
        None,
        "anonymous save without prior auth keys must clear prior user's upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "anonymous save without prior auth keys must clear upload_state"
    );

    // (g) Secretless WithoutSession import with user_id=None + profile/peers followed by anonymous
    //     session save must NOT inherit stale profile, peers, upload_idem, or upload_state.
    let secretless_anon_profile = NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(
            ns_b.to_string(),
            NamespaceBackupEntry {
                app_kind: "desktop".to_string(),
                api_id: Some(2040),
                app_hash: None,
                proxy_password: None,
                home_dc: 2,
                user_id: None,
                username: Some("stale_anon".to_string()),
                first_name: Some("Stale".to_string()),
                last_name: Some("Anon".to_string()),
                is_bot: true,
                dc_auth_keys_b64: BTreeMap::new(),
                dc_endpoints: Vec::new(),
                updates_state: None,
                peers: vec![CachedPeerRecord {
                    kind: PeerIdKind::User,
                    id: 5005,
                    access_hash: Some(500_599),
                    bot: Some(false),
                    is_self: Some(false),
                    username: Some("stale_peer".to_string()),
                    title: Some("Stale Peer".to_string()),
                    phone: None,
                    contacts_hash: None,
                }],
            },
        )]),
    };
    BackupManager::import_bundle(&storage, &secrets, &secretless_anon_profile, 1025)
        .await
        .expect("import secretless anon profile");
    storage.upsert_task(&task_b).await.expect("secretless task");
    storage
        .save_app_metadata(
            "upload_idem:work_2:stale_anon",
            "{\"completed\":true}",
            1026,
        )
        .await
        .expect("seed stale_anon idem");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1026)
        .await
        .expect("seed stale_anon state");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (None, None),
            &make_snap(0x99),
            1027,
        )
        .await
        .expect("anonymous takeover over user_id=None row");
    let after_anon_takeover = storage
        .get_namespace(&ns_b)
        .await
        .expect("get ns")
        .expect("ns");
    assert_eq!(after_anon_takeover.username, None);
    assert_eq!(after_anon_takeover.first_name, None);
    assert_eq!(after_anon_takeover.last_name, None);
    assert!(!after_anon_takeover.is_bot);
    assert!(query_peer_rows(storage.db_path(), &ns_b).is_empty());
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:stale_anon")
            .await
            .expect("get"),
        None
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None
    );

    // (h) Vanished secret entry on prior anonymous session (prev.secret_ref=Some, prev.user_id=None)
    //     followed by known user 6006 must clear both upload_idem and upload_state.
    storage
        .upsert_task(&task_b)
        .await
        .expect("prior anonymous task");
    storage
        .save_app_metadata("upload_idem:work_2:vanished_anon", "{}", 1028)
        .await
        .expect("seed vanished_anon idem");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1028)
        .await
        .expect("seed vanished_anon state");
    std::fs::remove_file(tmp.path().join("vault.enc")).expect("simulate vanished vault");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(6006), None),
            &make_snap(0xAA),
            1029,
        )
        .await
        .expect("known user after vanished anon secret");
    assert_eq!(
        storage
            .get_app_metadata("upload_idem:work_2:vanished_anon")
            .await
            .expect("get"),
        None,
        "vanished prior anonymous secret must clear upload_idem on user login"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "vanished prior anonymous secret must clear upload_state on user login"
    );

    // (i) Same-user re-login after vanished secret entry (prev.secret_ref=Some, same user_id=6006)
    //     clears auth_key-scoped upload_state while preserving user-scoped upload_idem.
    storage.upsert_task(&task_b).await.expect("user 6006 task");
    storage
        .save_app_metadata("upload_idem:work_2:u6006", "{}", 1030)
        .await
        .expect("seed u6006 idem");
    storage
        .save_app_metadata(&format!("upload_state:{}", task_b.id), "{}", 1030)
        .await
        .expect("seed u6006 state");
    std::fs::remove_file(tmp.path().join("vault.enc")).expect("simulate vault reset");
    storage
        .save_session_split_with_proxy(
            &secrets,
            &ns_b,
            &AppProfile::desktop(),
            (Some(6006), None),
            &make_snap(0xBB),
            1031,
        )
        .await
        .expect("same-user relogin after vault reset");
    assert!(
        storage
            .get_app_metadata("upload_idem:work_2:u6006")
            .await
            .expect("get")
            .is_some(),
        "same-user relogin after vault reset must preserve upload_idem"
    );
    assert_eq!(
        storage
            .get_app_metadata(&format!("upload_state:{}", task_b.id))
            .await
            .expect("get"),
        None,
        "same-user relogin after vault reset must clear auth_key-scoped upload_state"
    );

    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn transfer_history_times_each_run_without_changing_creation_order() {
    let tmp = tempdir().expect("tempdir");
    let ns = Namespace::default();
    let task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 1_000);
    for start in [1_000, 101_000] {
        let store = StorageHandle::open_in_dir(tmp.path())
            .await
            .expect("storage");
        let claim = store
            .claim_task_running(tdl_storage::TaskClaimSpec {
                task: task.clone(),
                restart: start != 1_000,
                precondition: tdl_storage::TaskClaimPrecondition::Any,
                part_header_crc32: None,
                metadata_update: None,
                now_ms: start,
            })
            .await
            .expect("claim");
        assert!(matches!(
            claim,
            tdl_storage::TaskClaimOutcome::Claimed { .. }
        ));
        store
            .update_task_state(
                task.id,
                TransferState::WaitingRateLimit,
                None,
                Some(start + 50),
                start + 10,
            )
            .await
            .expect("wait");
        store
            .update_task_state(task.id, TransferState::Running, None, None, start + 50)
            .await
            .expect("continue");
        store.shutdown().await.expect("close");

        let store = StorageHandle::open_in_dir(tmp.path())
            .await
            .expect("reopen");
        let saved = store
            .update_task_state(task.id, TransferState::Completed, None, None, start + 100)
            .await
            .expect("complete");
        assert_eq!(saved.created_at_ms, 1_000);
        assert!(
            store
                .get_app_metadata(&format!("task_started:{}", task.id))
                .await
                .expect("run timer")
                .is_none()
        );
        let history = store.query_history(&ns, 10).await.expect("history");
        assert_eq!(history.len(), if start == 1_000 { 1 } else { 2 });
        assert_eq!(history[0].completed_at_ms, start + 100);
        assert_eq!(history[0].duration_ms, 100);
        assert_eq!(history.last().expect("first run").duration_ms, 100);
        store.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn history_excludes_idle_time_on_cancellation_and_retry() {
    use TransferState::{Canceled, Completed, Failed, Paused, Queued, Running};
    let tmp = tempdir().expect("tempdir");
    let ns = Namespace::default();
    let store = StorageHandle::open_in_dir(tmp.path()).await.expect("store");
    for (state, requeue) in [
        (Paused, false),
        (Failed, false),
        (Paused, true),
        (Failed, true),
    ] {
        let task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 1_000);
        store.upsert_task(&task).await.expect("seed");
        store
            .update_task_state(task.id, Running, None, None, 1_100)
            .await
            .expect("run");
        store
            .update_task_state(task.id, state, None, None, 1_150)
            .await
            .expect("stop");
        if state == Paused {
            // Startup can reset a missing partial file long after the pause.
            store
                .reset_bitmap(task.id, 4096, 96_000)
                .await
                .expect("reset during recovery");
        }
        if requeue {
            store
                .update_task_state(task.id, Queued, None, None, 100_000)
                .await
                .expect("queued but not running");
        }
        store
            .update_task_state_via(
                task.id,
                if state == Failed && !requeue {
                    &[Queued]
                } else {
                    &[]
                },
                Canceled,
                None,
                None,
                101_150,
            )
            .await
            .expect("cancel later");
        let history = store.query_history(&ns, 10).await.expect("history");
        let canceled = history
            .iter()
            .find(|row| row.task_id == task.id && row.final_state == Canceled)
            .expect("canceled");
        assert_eq!(canceled.duration_ms, if state == Failed { 0 } else { 50 });
        assert_eq!(canceled.completed_at_ms, 101_150);
    }
    let retry = TransferTask::new(ns.clone(), TransferKind::Upload, 4096, 2_000);
    store.upsert_task(&retry).await.expect("seed retry");
    for (state, time) in [
        (Running, 2_010),
        (Failed, 2_030),
        (Queued, 2_100),
        (Running, 200_000),
        (Completed, 200_060),
    ] {
        store
            .update_task_state(retry.id, state, None, None, time)
            .await
            .expect("retry step");
    }
    let durations: Vec<_> = store
        .query_history(&ns, 10)
        .await
        .expect("history")
        .into_iter()
        .filter(|row| row.task_id == retry.id)
        .map(|row| row.duration_ms)
        .collect();
    assert_eq!(durations, vec![60, 20]);
    store.shutdown().await.expect("close");
}

#[tokio::test]
async fn claim_task_running_serializes_across_independent_storage_handles() {
    let dir = tempdir().expect("tempdir");
    let handle_a = StorageHandle::open_in_dir(dir.path())
        .await
        .expect("open A");
    let handle_b = StorageHandle::open_in_dir(dir.path())
        .await
        .expect("open B");

    let ns = Namespace::default();
    let mut seed = TransferTask::new(ns.clone(), TransferKind::Upload, 16_384, 100);
    seed.state = TransferState::Paused;
    let task_id = seed.id;
    let meta_key = format!("upload_state:{task_id}");
    handle_a.upsert_task(&seed).await.expect("seed task");
    handle_a
        .save_app_metadata(&meta_key, "{\"file_id\":1}", 100)
        .await
        .expect("seed meta");

    let mut cand_a = seed.clone();
    cand_a.updated_at_ms = 200;
    let mut cand_b = seed.clone();
    cand_b.updated_at_ms = 201;

    let (ack_a, receipt_a) = tokio::sync::oneshot::channel();
    let (ack_b, receipt_b) = tokio::sync::oneshot::channel();
    let (res_a, res_b) = tokio::join!(
        handle_a.claim_task_running_with_receipt(
            tdl_storage::TaskClaimSpec {
                task: cand_a,
                restart: false,
                precondition: tdl_storage::TaskClaimPrecondition::Matches {
                    state: seed.state,
                    attempt: seed.attempt,
                    updated_at_ms: seed.updated_at_ms,
                },
                part_header_crc32: None,
                metadata_update: Some((meta_key.clone(), Some("{\"file_id\":2}".to_string()))),
                now_ms: 200,
            },
            Some(ack_a)
        ),
        handle_b.claim_task_running_with_receipt(
            tdl_storage::TaskClaimSpec {
                task: cand_b,
                restart: false,
                precondition: tdl_storage::TaskClaimPrecondition::Matches {
                    state: seed.state,
                    attempt: seed.attempt,
                    updated_at_ms: seed.updated_at_ms,
                },
                part_header_crc32: None,
                metadata_update: Some((meta_key.clone(), Some("{\"file_id\":3}".to_string()))),
                now_ms: 201,
            },
            Some(ack_b)
        ),
    );

    let out_a = res_a.expect("claim A");
    let out_b = res_b.expect("claim B");
    assert_eq!(
        receipt_a.await.is_ok(),
        matches!(out_a, tdl_storage::TaskClaimOutcome::Claimed { .. })
    );
    assert_eq!(
        receipt_b.await.is_ok(),
        matches!(out_b, tdl_storage::TaskClaimOutcome::Claimed { .. })
    );
    let (winner_meta, winner_attempt) = match (&out_a, &out_b) {
        (
            tdl_storage::TaskClaimOutcome::Claimed { prev_state, task },
            tdl_storage::TaskClaimOutcome::AlreadyActive,
        ) => {
            assert_eq!(*prev_state, TransferState::Paused);
            assert_eq!(task.state, TransferState::Running);
            ("{\"file_id\":2}", task.attempt)
        }
        (
            tdl_storage::TaskClaimOutcome::AlreadyActive,
            tdl_storage::TaskClaimOutcome::Claimed { prev_state, task },
        ) => {
            assert_eq!(*prev_state, TransferState::Paused);
            assert_eq!(task.state, TransferState::Running);
            ("{\"file_id\":3}", task.attempt)
        }
        other => panic!("expected exactly one Claimed and one AlreadyActive, got {other:?}"),
    };
    assert_eq!(winner_attempt, 1);

    let persisted = handle_a.get_task(task_id).await.expect("get").expect("row");
    assert_eq!(persisted.state, TransferState::Running);
    assert_eq!(
        handle_a
            .get_app_metadata(&meta_key)
            .await
            .expect("get meta")
            .as_deref(),
        Some(winner_meta),
        "loser must not overwrite winner's upload_state metadata"
    );

    // Conditional state transition rejects a stale expected_from without mutating SQLite.
    let mismatch = handle_b
        .update_task_state_if(
            task_id,
            TransferState::Paused,
            &[],
            TransferState::Canceled,
            Some("stale cancel".to_string()),
            None,
            250,
        )
        .await
        .expect("conditional update");
    assert!(
        matches!(
            mismatch,
            tdl_storage::TaskStateUpdateOutcome::StateMismatch(TransferState::Running)
        ),
        "expected StateMismatch(Running), got {mismatch:?}"
    );
    assert_eq!(
        handle_a
            .get_task(task_id)
            .await
            .expect("get")
            .expect("row")
            .state,
        TransferState::Running
    );

    // Pause the task via conditional transition matching Running, then verify a claim using the
    // stale pre-claim snapshot (attempt=0, updated_at_ms=100) returns Stale without mutating.
    let paused = handle_a
        .update_task_state_if(
            task_id,
            TransferState::Running,
            &[],
            TransferState::Paused,
            Some("paused".to_string()),
            None,
            260,
        )
        .await
        .expect("pause matching Running");
    assert!(matches!(
        paused,
        tdl_storage::TaskStateUpdateOutcome::Updated(ref t) if t.state == TransferState::Paused
    ));

    let stale = handle_b
        .claim_task_running(tdl_storage::TaskClaimSpec {
            task: seed.clone(),
            restart: false,
            precondition: tdl_storage::TaskClaimPrecondition::Matches {
                state: TransferState::Paused,
                attempt: 0,
                updated_at_ms: 100,
            },
            part_header_crc32: None,
            metadata_update: Some((meta_key.clone(), Some("{\"file_id\":999}".to_string()))),
            now_ms: 270,
        })
        .await
        .expect("stale claim");
    assert!(
        matches!(stale, tdl_storage::TaskClaimOutcome::Stale),
        "expected Stale, got {stale:?}"
    );
    assert_eq!(
        handle_a
            .get_app_metadata(&meta_key)
            .await
            .expect("get meta")
            .as_deref(),
        Some(winner_meta),
        "stale claim must not overwrite persisted upload_state"
    );

    // Terminal upload transition deletes `upload_state:{id}` atomically inside the same tx.
    let canceled = handle_a
        .update_task_state_if(
            task_id,
            TransferState::Paused,
            &[],
            TransferState::Canceled,
            Some("canceled".to_string()),
            None,
            280,
        )
        .await
        .expect("cancel matching Paused");
    assert!(matches!(
        canceled,
        tdl_storage::TaskStateUpdateOutcome::Updated(ref t) if t.state == TransferState::Canceled
    ));
    assert_eq!(
        handle_a
            .get_app_metadata(&meta_key)
            .await
            .expect("get meta"),
        None,
        "terminal upload transition must atomically delete upload_state"
    );

    // Restarting an existing row must preserve SQLite's `created_at_ms` in the returned task.
    let mut restart_seed = seed.clone();
    restart_seed.created_at_ms = 999;
    let restarted = handle_b
        .claim_task_running(tdl_storage::TaskClaimSpec {
            task: restart_seed,
            restart: true,
            precondition: tdl_storage::TaskClaimPrecondition::Any,
            part_header_crc32: None,
            metadata_update: None,
            now_ms: 300,
        })
        .await
        .expect("restart claim");
    let tdl_storage::TaskClaimOutcome::Claimed {
        task: restarted, ..
    } = restarted
    else {
        panic!("expected Claimed on restart, got {restarted:?}");
    };
    let fetched_after_restart = handle_a
        .get_task(task_id)
        .await
        .expect("get after restart")
        .expect("row");
    assert_eq!(
        restarted.created_at_ms, seed.created_at_ms,
        "restart claim must preserve original created_at_ms"
    );
    assert_eq!(*restarted, fetched_after_restart);

    handle_b.shutdown().await.expect("shutdown B");
    handle_a.shutdown().await.expect("shutdown A");
}
