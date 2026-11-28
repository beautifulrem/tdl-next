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
    AccountCredentials, BackupOptions, BboltReader, LegacyMeta, LegacyMigrator,
    MAX_BACKUP_UNCOMPRESSED_BYTES, SecretBackendMode, SecretStore, StorageError, StorageHandle,
    StorageOptions,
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
async fn import_meta_and_save_session_split_rollback_atomically_and_roundtrip_custom_profile() {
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

    // Verify Custom profile export_meta -> write_backup -> read_backup -> import_meta round-trip.
    let exported = LegacyMigrator::export_meta(&storage1, &secrets1)
        .await
        .expect("export custom profile");
    assert_eq!(exported["existing_ns"]["app"], b"custom");

    let enc_bak = tmp.path().join("custom.backup.tdl.enc");
    LegacyMigrator::write_backup(
        &exported,
        &enc_bak,
        &BackupOptions {
            passphrase: Some(Zeroizing::new("custom-backup-pass".to_string())),
            compression_level: 3,
        },
    )
    .expect("write encrypted backup");
    let read_back = LegacyMigrator::read_backup(
        &enc_bak,
        Some("custom-backup-pass"),
        MAX_BACKUP_UNCOMPRESSED_BYTES,
    )
    .expect("read encrypted backup");

    let storage2 = StorageHandle::open_in_dir(&dir2).await.expect("open2");
    let secrets2 = SecretStore::open(&dir2, SecretBackendMode::EncryptedFileOnly).expect("sec2");
    LegacyMigrator::import_meta(&storage2, &secrets2, &read_back, 2000)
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
    // import_meta updating existing_ns AND adding new_ns, plus save_session_split on new_ns2.
    storage2.shutdown().await.expect("shutdown2");

    let mut update_bundle = exported.clone();
    // Mutate existing_ns auth key in bundle and add a brand-new namespace.
    let mut new_kv = BTreeMap::new();
    new_kv.insert("app".to_string(), b"builtin".to_vec());
    new_kv.insert(
        "session".to_string(),
        exported["existing_ns"]["session"].clone(),
    );
    update_bundle.insert("brand_new_ns".to_string(), new_kv);
    // Overwrite existing_ns with desktop profile in the failing import.
    update_bundle
        .get_mut("existing_ns")
        .expect("existing_ns")
        .insert("app".to_string(), b"desktop".to_vec());

    // Reopen a handle, then close it to simulate SQLite actor failure after SecretStore writes.
    let storage2_closed = StorageHandle::open_in_dir(&dir2).await.expect("reopen2");
    let closed_clone = storage2_closed.clone();
    storage2_closed.shutdown().await.expect("close handle");

    let err = LegacyMigrator::import_meta(&closed_clone, &secrets2, &update_bundle, 3000)
        .await
        .expect_err("closed writer must fail import_meta");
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
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let secrets =
        SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("secrets");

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
    let sess_bytes = tdl_storage::encode_gotd_session(&base_snap).expect("encode session");

    let mut kv = BTreeMap::new();
    kv.insert("app".to_string(), b"desktop".to_vec());
    kv.insert("session".to_string(), sess_bytes);
    kv.insert("peers:contacts:hash".to_string(), b"987654321".to_vec());
    kv.insert(
        "peers:key:users_:42000".to_string(),
        br#"{"AccessHash":777888}"#.to_vec(),
    );

    let mut meta = LegacyMeta::new();
    meta.insert("default".to_string(), kv);

    LegacyMigrator::import_meta(&storage, &secrets, &meta, 1000)
        .await
        .expect("import");

    let ns = Namespace::default();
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

    let exported = LegacyMigrator::export_meta(&storage, &secrets)
        .await
        .expect("export");
    assert_eq!(
        exported["default"]
            .get("peers:contacts:hash")
            .map(Vec::as_slice),
        Some(b"987654321".as_slice())
    );

    storage.shutdown().await.expect("shutdown");
}

fn write_u16_le(buf: &mut [u8], val: u16) {
    buf[..2].copy_from_slice(&val.to_le_bytes());
}

fn write_u32_le(buf: &mut [u8], val: u32) {
    buf[..4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], val: u64) {
    buf[..8].copy_from_slice(&val.to_le_bytes());
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn write_meta_page(
    page: &mut [u8],
    pgid: u64,
    page_size: u32,
    root_pgid: u64,
    pgid_hwm: u64,
    txid: u64,
) {
    write_u64_le(&mut page[0..8], pgid);
    write_u16_le(&mut page[8..10], 0x04); // META_PAGE_FLAG
    write_u16_le(&mut page[10..12], 0);
    write_u32_le(&mut page[12..16], 0);

    let m = &mut page[16..80];
    write_u32_le(&mut m[0..4], 0xED0C_DAED);
    write_u32_le(&mut m[4..8], 2);
    write_u32_le(&mut m[8..12], page_size);
    write_u32_le(&mut m[12..16], 0);
    write_u64_le(&mut m[16..24], root_pgid);
    write_u64_le(&mut m[24..32], 0);
    write_u64_le(&mut m[32..40], 2);
    write_u64_le(&mut m[40..48], pgid_hwm);
    write_u64_le(&mut m[48..56], txid);
    let csum = fnv1a_64(&m[0..56]);
    write_u64_le(&mut m[56..64], csum);
}

#[test]
fn bbolt_rejects_overlapping_leaf_elements_and_invalid_inline_flags() {
    let ps = 4096usize;

    // 1. Overlapping leaf elements: 10 elements all pointing to the same 2 KiB payload inside a 4 KiB page.
    let mut overlap_img = vec![0u8; ps * 4];
    write_meta_page(&mut overlap_img[0..ps], 0, 4096, 3, 4, 1);
    write_meta_page(&mut overlap_img[ps..ps * 2], 1, 4096, 3, 4, 2);

    let count = 10u16;
    let payload_off = 16 + usize::from(count) * 16;
    let root = &mut overlap_img[ps * 3..ps * 4];
    write_u64_le(&mut root[0..8], 3);
    write_u16_le(&mut root[8..10], 0x02); // LEAF_PAGE_FLAG
    write_u16_le(&mut root[10..12], count);
    write_u32_le(&mut root[12..16], 0);

    for i in 0..usize::from(count) {
        let elem_off = 16 + i * 16;
        write_u32_le(&mut root[elem_off..elem_off + 4], 0x01); // BUCKET_LEAF_FLAG
        write_u32_le(
            &mut root[elem_off + 4..elem_off + 8],
            (payload_off - elem_off) as u32,
        );
        write_u32_le(&mut root[elem_off + 8..elem_off + 12], 8);
        write_u32_le(&mut root[elem_off + 12..elem_off + 16], 2048);
    }

    let reader = BboltReader::from_bytes(overlap_img).expect("parse header");
    let err = reader
        .read_all_buckets()
        .expect_err("overlapping leaf elements must be rejected");
    assert!(matches!(err, StorageError::CorruptBbolt(_)));

    // 2. Inline sub-bucket with combined LEAF|BRANCH flags (0x03) must be rejected.
    let mut bad_flag_img = vec![0u8; ps * 4];
    write_meta_page(&mut bad_flag_img[0..ps], 0, 4096, 3, 4, 1);
    write_meta_page(&mut bad_flag_img[ps..ps * 2], 1, 4096, 3, 4, 2);

    let root2 = &mut bad_flag_img[ps * 3..ps * 4];
    write_u64_le(&mut root2[0..8], 3);
    write_u16_le(&mut root2[8..10], 0x02); // LEAF_PAGE_FLAG
    write_u16_le(&mut root2[10..12], 1);
    write_u32_le(&mut root2[12..16], 0);

    let bname = b"default";
    let inline_val_len = 16 + 16;
    write_u32_le(&mut root2[16..20], 0x01); // BUCKET_LEAF_FLAG
    write_u32_le(&mut root2[20..24], 16);
    write_u32_le(&mut root2[24..28], bname.len() as u32);
    write_u32_le(&mut root2[28..32], inline_val_len as u32);
    root2[32..32 + bname.len()].copy_from_slice(bname);

    let bval_off = 32 + bname.len();
    write_u64_le(&mut root2[bval_off..bval_off + 8], 0); // root=0 (inline)
    write_u64_le(&mut root2[bval_off + 8..bval_off + 16], 0);
    // Inline page header with bogus flags = 0x03 (LEAF | BRANCH)
    let ip = &mut root2[bval_off + 16..bval_off + inline_val_len];
    write_u64_le(&mut ip[0..8], 0);
    write_u16_le(&mut ip[8..10], 0x03);
    write_u16_le(&mut ip[10..12], 0);
    write_u32_le(&mut ip[12..16], 0);

    let reader2 = BboltReader::from_bytes(bad_flag_img).expect("parse header 2");
    let err2 = reader2
        .read_all_buckets()
        .expect_err("0x03 inline flags must be rejected");
    assert!(matches!(err2, StorageError::CorruptBbolt(_)));
}
