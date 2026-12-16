use std::time::Duration;

use super::*;
use crate::SecretBackendMode;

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
