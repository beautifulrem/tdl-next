use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::*;
use crate::{
    BACKUP_BUNDLE_VERSION, BackupManager, NamespaceBackupBundle, NamespaceBackupEntry,
    SecretBackendMode,
};

fn test_auth(user_id: i64) -> tdl_protocol::AuthOutcome {
    tdl_protocol::AuthOutcome {
        user_id,
        username: None,
        first_name: None,
        last_name: None,
        is_bot: false,
    }
}

fn desktop_bundle(ns: &Namespace, user_id: i64, snap: &SessionSnapshot) -> NamespaceBackupBundle {
    let dc_auth_keys_b64 = snap
        .dc_options
        .iter()
        .filter_map(|dc| {
            let key = decode_hex_256(dc.auth_key_hex.as_deref()?)?;
            Some((dc.id, STANDARD.encode(&key[..])))
        })
        .collect();
    let dc_endpoints = snap
        .dc_options
        .iter()
        .map(|dc| DcEndpointRecord {
            dc_id: dc.id,
            ipv4: dc.ipv4.to_string(),
            ipv6: dc.ipv6.to_string(),
            media_only_addr: None,
            cdn_addr: None,
        })
        .collect();
    NamespaceBackupBundle {
        version: BACKUP_BUNDLE_VERSION,
        namespaces: BTreeMap::from([(
            ns.to_string(),
            NamespaceBackupEntry {
                app_kind: "desktop".to_string(),
                api_id: Some(AppProfile::desktop().api_id()),
                app_hash: None,
                proxy_password: None,
                home_dc: snap.home_dc,
                user_id: Some(user_id),
                username: None,
                first_name: None,
                last_name: None,
                is_bot: false,
                dc_auth_keys_b64,
                dc_endpoints,
                updates_state: Some(snap.updates_state.clone()),
                peers: snap.peers.iter().map(CachedPeerRecord::from).collect(),
            },
        )]),
    }
}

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
        .save_new_login(&secrets, &ns, &profile, (test_auth(101), None), &snap1, 1)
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
                .load_session_with_revision(&reader_secrets, &reader_ns)
                .await
                .expect("rehydrate")
                .0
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

    let bundle1 = desktop_bundle(&ns, 101, &snap1);
    let bundle2 = desktop_bundle(&ns, 202, &snap2);
    for step in 0..16 {
        let bundle = if step % 2 == 0 { &bundle2 } else { &bundle1 };
        BackupManager::import_bundle(&storage, &secrets, bundle, 10 + step)
            .await
            .expect("restore");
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
            .save_new_login(&secrets, &ns, &profile, (test_auth(42), None), &snap, 1)
            .await
            .expect("save");

        let loaded = tokio::time::timeout(
            Duration::from_secs(5),
            storage.load_session_with_revision(&secrets, &ns),
        )
        .await
        .expect("load_session_with_revision must not deadlock")
        .expect("load ok")
        .0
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
        // save_new_login + purge_session on max_blocking_threads(2) with a tight
        // writer queue (16) to guard against AB-BA blocking-pool deadlocks.
        let ns_purge = Namespace::new("purge_target").expect("ns");
        let purge_rev = storage
            .save_new_login(
                &secrets,
                &ns_purge,
                &profile,
                (test_auth(99), None),
                &snap,
                2,
            )
            .await
            .expect("seed purge ns");
        let ns_save = Namespace::new("save_target").expect("ns");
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
                    s.load_session_with_revision(&sec, &n)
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
                let n = ns_save.clone();
                let p = profile.clone();
                let sn = snap.clone();
                set.spawn(async move {
                    s.save_new_login(&sec, &n, &p, (test_auth(42), None), &sn, 200)
                        .await
                        .expect("save_new_login");
                });
            }
            {
                let s = storage.clone();
                let sec = secrets.clone();
                set.spawn(async move {
                    s.purge_session(&sec, purge_rev).await.expect("purge");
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
