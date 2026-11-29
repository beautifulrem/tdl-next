use std::fs;

use proptest::prelude::*;
use tdl_core::{
    AppConfig, AppProfile, ChunkBitmap, Namespace, ProxyConfig, TransferKind, TransferState,
    TransferTask,
};
use tdl_storage::{
    LATEST_SCHEMA_VERSION, StorageError, StorageHandle, StorageOptions, compute_part_header_crc32,
};
use tempfile::tempdir;

#[tokio::test]
async fn sqlite_wal_migrations_overlay_concurrency_and_redacted_audit() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("store");

    let opts = StorageOptions {
        bitmap_flush_interval: std::time::Duration::from_secs(60),
        bitmap_flush_batch_size: 64,
        ..StorageOptions::in_data_dir(&data_dir)
    };
    let handle = StorageHandle::open(opts).await.expect("open storage");

    assert_eq!(handle.journal_mode().await.expect("wal"), "wal");
    assert_eq!(
        handle.schema_version().await.expect("ver"),
        LATEST_SCHEMA_VERSION
    );
    assert_eq!(handle.integrity_check().await.expect("integrity"), "ok");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&data_dir)
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let db_mode = fs::metadata(handle.db_path())
            .expect("db meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(db_mode, 0o600);
    }

    let ns = Namespace::default();
    let mut task = TransferTask::new(ns.clone(), TransferKind::Download, 16_384, 1_000);
    task.destination = Some(tmp.path().join("out.bin"));
    task.staging_path = Some(tmp.path().join("out.bin.part"));
    handle.upsert_task(&task).await.expect("upsert");

    // Mark chunk done without flushing yet; overlay must make it immediately readable.
    let crc = compute_part_header_crc32(&[0xABu8; 4096]);
    handle
        .mark_chunk_done(task.id, 16_384, 0, 4096, Some(crc), 1_100)
        .await
        .expect("mark chunk 0");
    let overlay_bm = handle
        .get_resume_bitmap(task.id)
        .await
        .expect("get_resume_bitmap")
        .expect("bitmap present");
    assert_eq!(overlay_bm.completed_bytes(), 4096);

    // Concurrent WAL readers while marking another chunk.
    let reader_tasks: Vec<_> = (0..6)
        .map(|_| {
            let h = handle.clone();
            let id = task.id;
            tokio::spawn(async move {
                let t = h.get_task(id).await.expect("read").expect("exists");
                assert!(t.bitmap.completed_bytes() >= 4096);
            })
        })
        .collect();
    handle
        .mark_chunk_done(task.id, 16_384, 4096, 4096, None, 1_200)
        .await
        .expect("mark chunk 1");
    for rt in reader_tasks {
        rt.await.expect("join");
    }

    handle.flush().await.expect("flush");
    let (bm_with_crc, stored_crc) = handle
        .get_bitmap_with_crc(task.id)
        .await
        .expect("get_bitmap_with_crc")
        .expect("exists");
    assert_eq!(bm_with_crc.completed_bytes(), 8192);
    assert_eq!(stored_crc, Some(crc));

    // Config audit must NEVER persist api_hash or proxy password.
    let cfg = AppConfig {
        proxy: ProxyConfig::from_url("https://alice:super_secret_pw@proxy.example:8443")
            .expect("proxy"),
        app_profile: AppProfile::custom(9999, "super_secret_api_hash_12345").expect("profile"),
        ..AppConfig::default()
    };
    handle
        .save_config_audit(&ns, &cfg, 1_300)
        .await
        .expect("audit");
    let audits = handle
        .list_config_audits(&ns, 10)
        .await
        .expect("list audits");
    assert_eq!(audits.len(), 1);
    assert!(!audits[0].summary_json.contains("super_secret_pw"));
    assert!(
        !audits[0]
            .summary_json
            .contains("super_secret_api_hash_12345")
    );

    // State transition & history recording.
    handle
        .update_task_state(task.id, TransferState::Running, None, None, 1_400)
        .await
        .expect("running");
    handle
        .update_task_state(task.id, TransferState::Completed, None, None, 2_000)
        .await
        .expect("completed");
    let hist = handle.query_history(&ns, 10).await.expect("history");
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].final_state, TransferState::Completed);

    handle.shutdown().await.expect("shutdown");

    // Reopen and verify persistence survived shutdown & WAL truncate.
    let reopened = StorageHandle::open_in_dir(&data_dir).await.expect("reopen");
    let loaded = reopened
        .get_task(task.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(loaded.state, TransferState::Completed);
    assert_eq!(loaded.bitmap.completed_bytes(), 8192);
    reopened.shutdown().await.expect("shutdown 2");
}

#[tokio::test]
async fn corrupt_sqlite_db_fails_closed_and_symlinks_rejected() {
    let tmp = tempdir().expect("tempdir");
    let db_path = tmp.path().join("corrupt.sqlite");
    fs::write(&db_path, b"not a valid sqlite database header!!").expect("write junk");
    let err = StorageHandle::open(StorageOptions {
        db_path,
        ..StorageOptions::in_data_dir(tmp.path())
    })
    .await
    .expect_err("corrupt DB must fail closed");
    assert!(matches!(
        err,
        StorageError::DatabaseCorrupted(_) | StorageError::Sqlite(_)
    ));

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sym_dir = tmp.path().join("sym_test");
        fs::create_dir_all(&sym_dir).expect("mkdir");
        let real_target = tmp.path().join("outside.sqlite");
        fs::write(&real_target, b"").expect("create target");
        let link_db = sym_dir.join("tdln.sqlite");
        symlink(&real_target, &link_db).expect("symlink");
        let err = StorageHandle::open_in_dir(&sym_dir)
            .await
            .expect_err("symlink DB must be rejected");
        assert!(matches!(err, StorageError::UnsafePath(_)));
    }
}

#[tokio::test]
async fn sqlite_v1_to_v2_migration_drops_legacy_tables_and_preserves_data() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("v1_store");
    fs::create_dir_all(&data_dir).expect("mkdir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).expect("chmod dir");
    }
    let db_path = data_dir.join("tdln.sqlite");
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open v1 db");
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE schema_migrations (
                 version INTEGER PRIMARY KEY,
                 name TEXT NOT NULL,
                 applied_at_ms INTEGER NOT NULL
             ) STRICT;
             CREATE TABLE namespaces (
                 namespace TEXT PRIMARY KEY,
                 app_kind TEXT NOT NULL,
                 api_id INTEGER,
                 home_dc INTEGER NOT NULL DEFAULT 2,
                 user_id INTEGER,
                 username TEXT,
                 first_name TEXT,
                 last_name TEXT,
                 is_bot INTEGER NOT NULL DEFAULT 0,
                 secret_ref TEXT,
                 created_at_ms INTEGER NOT NULL,
                 updated_at_ms INTEGER NOT NULL
             ) STRICT;
             CREATE TABLE legacy_kv_extras (
                 namespace TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
                 kv_key TEXT NOT NULL,
                 kv_value BLOB NOT NULL,
                 PRIMARY KEY (namespace, kv_key)
             ) STRICT;
             CREATE TABLE legacy_resume (
                 namespace TEXT NOT NULL REFERENCES namespaces(namespace) ON DELETE CASCADE,
                 fingerprint TEXT NOT NULL,
                 indices_json TEXT NOT NULL,
                 updated_at_ms INTEGER NOT NULL,
                 PRIMARY KEY (namespace, fingerprint)
             ) STRICT;
             CREATE TABLE config_audit (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 namespace TEXT NOT NULL,
                 changed_at_ms INTEGER NOT NULL,
                 summary_json TEXT NOT NULL
             ) STRICT;
             INSERT INTO namespaces (namespace, app_kind, api_id, home_dc, user_id, username, first_name, last_name, is_bot, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('default', 'desktop', 2040, 2, 1001, 'alice', 'Alice', 'Smith', 0, NULL, 100, 100);
             INSERT INTO config_audit (namespace, changed_at_ms, summary_json) VALUES ('default', 100, '{\"kept\":true}');
             INSERT INTO config_audit (namespace, changed_at_ms, summary_json) VALUES ('orphan_ns', 99, '{\"orphan\":true}');
             INSERT INTO legacy_kv_extras (namespace, kv_key, kv_value) VALUES ('default', 'k', X'0102');
             INSERT INTO legacy_resume (namespace, fingerprint, indices_json, updated_at_ms) VALUES ('default', 'fp1', '[1,2]', 100);
             INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (1, 'initial_schema', 100);
             PRAGMA user_version = 1;",
        )
        .expect("seed v1 db");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [
            &db_path,
            &data_dir.join("tdln.sqlite-wal"),
            &data_dir.join("tdln.sqlite-shm"),
        ] {
            if path.exists() {
                fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("chmod db");
            }
        }
    }

    let handle = StorageHandle::open_in_dir(&data_dir)
        .await
        .expect("migrate v1 to latest");
    assert_eq!(
        handle.schema_version().await.expect("ver"),
        LATEST_SCHEMA_VERSION
    );
    assert_eq!(handle.integrity_check().await.expect("integrity"), "ok");

    let orphan_audits = handle
        .list_config_audits(&Namespace::new("orphan_ns").expect("ns"), 10)
        .await
        .expect("list orphan audits");
    assert!(
        orphan_audits.is_empty(),
        "v3 migration must purge orphaned config_audit rows"
    );
    let default_audits = handle
        .list_config_audits(&Namespace::default(), 10)
        .await
        .expect("list default audits");
    assert_eq!(default_audits.len(), 1);

    let ns_rec = handle
        .get_namespace(&Namespace::default())
        .await
        .expect("get_namespace")
        .expect("default namespace preserved");
    assert_eq!(ns_rec.username.as_deref(), Some("alice"));
    assert_eq!(ns_rec.user_id, Some(1001));

    handle
        .delete_namespace(&Namespace::default())
        .await
        .expect("delete_namespace");
    assert!(
        handle
            .list_config_audits(&Namespace::default(), 10)
            .await
            .expect("audits after delete")
            .is_empty(),
        "delete_namespace must purge config_audit rows"
    );

    handle.shutdown().await.expect("shutdown");

    let verify_conn = rusqlite::Connection::open(&db_path).expect("reopen sqlite");
    let legacy_count: i64 = verify_conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('legacy_kv_extras', 'legacy_resume');",
            [],
            |r| r.get(0),
        )
        .expect("count legacy tables");
    assert_eq!(legacy_count, 0, "v2 migration must drop legacy tables");
    let idx_count: i64 = verify_conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name IN ('idx_tasks_ns_created', 'idx_tasks_ns_state_created', 'idx_config_audit_ns_changed');",
            [],
            |r| r.get(0),
        )
        .expect("count v3 indexes");
    assert_eq!(
        idx_count, 3,
        "v3 migration must create task and audit indexes"
    );
}

#[tokio::test]
async fn get_tasks_by_ids_batches_and_merges_overlay() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");

    assert!(
        storage
            .get_tasks_by_ids(&[])
            .await
            .expect("empty batch")
            .is_empty()
    );

    let t1 = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    let t2 = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 200);
    let missing = tdl_core::TransferId::new();
    storage.upsert_task(&t1).await.expect("upsert t1");
    storage.upsert_task(&t2).await.expect("upsert t2");
    storage
        .mark_chunk_done(t1.id, 8192, 0, 4096, None, 300)
        .await
        .expect("mark chunk");

    let map = storage
        .get_tasks_by_ids(&[t1.id, t1.id, t2.id, missing])
        .await
        .expect("batch query");
    assert_eq!(map.len(), 2);
    assert_eq!(map[&t1.id].bitmap.completed_bytes(), 4096);
    assert_eq!(map[&t2.id].bitmap.completed_bytes(), 0);
    assert!(!map.contains_key(&missing));

    storage.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn immediate_metadata_writes_enforce_sidecar_permissions_after_checkpoint() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use tdl_protocol::{PeerIdKind, SnapshotUpdatesState};
    use tdl_storage::{CachedPeerRecord, DcEndpointRecord, TransferHistoryEntry};

    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let ns = Namespace::default();
    let mut wal_os = storage.db_path().as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = PathBuf::from(wal_os);
    let mut shm_os = storage.db_path().as_os_str().to_os_string();
    shm_os.push("-shm");
    let shm_path = PathBuf::from(shm_os);

    let task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 100);
    storage.upsert_task(&task).await.expect("upsert task");

    let relax_and_verify = |stage: &str| {
        for p in [&wal_path, &shm_path] {
            if p.exists() {
                let mode = fs::metadata(p).expect("meta").permissions().mode() & 0o777;
                assert_eq!(
                    mode,
                    0o600,
                    "expected 0o600 on {} after {stage}, got {mode:o}",
                    p.display()
                );
            }
        }
    };
    let reset_and_relax = |storage_ref: &StorageHandle| {
        let wal = wal_path.clone();
        let shm = shm_path.clone();
        let s = storage_ref.clone();
        async move {
            s.checkpoint_truncate().await.expect("checkpoint_truncate");
            for p in [&wal, &shm] {
                if p.exists() {
                    fs::set_permissions(p, fs::Permissions::from_mode(0o644)).expect("relax perm");
                }
            }
        }
    };

    reset_and_relax(&storage).await;
    storage
        .record_history(TransferHistoryEntry {
            id: 0,
            task_id: task.id,
            namespace: ns.clone(),
            kind: TransferKind::Download,
            final_state: TransferState::Completed,
            destination: None,
            total_bytes: 4096,
            duration_ms: 10,
            completed_at_ms: 200,
            error_summary: None,
        })
        .await
        .expect("record_history");
    relax_and_verify("record_history");

    reset_and_relax(&storage).await;
    storage
        .upsert_peers(
            &ns,
            &[CachedPeerRecord {
                kind: PeerIdKind::User,
                id: 42,
                access_hash: Some(123),
                bot: Some(false),
                is_self: Some(true),
                username: Some("alice".to_string()),
                title: None,
                phone: None,
                contacts_hash: None,
            }],
            300,
        )
        .await
        .expect("upsert_peers");
    relax_and_verify("upsert_peers");

    reset_and_relax(&storage).await;
    storage
        .save_dc_endpoints(
            &ns,
            &[DcEndpointRecord {
                dc_id: 2,
                ipv4: "149.154.167.51:443".to_string(),
                ipv6: "[::]:443".to_string(),
                media_only_addr: None,
                cdn_addr: None,
            }],
            400,
        )
        .await
        .expect("save_dc_endpoints");
    relax_and_verify("save_dc_endpoints");

    reset_and_relax(&storage).await;
    storage
        .save_updates_state(&ns, &SnapshotUpdatesState::default(), 500)
        .await
        .expect("save_updates_state");
    relax_and_verify("save_updates_state");

    reset_and_relax(&storage).await;
    storage
        .save_config_audit(&ns, &AppConfig::default(), 600)
        .await
        .expect("save_config_audit");
    relax_and_verify("save_config_audit");

    reset_and_relax(&storage).await;
    storage
        .save_app_metadata("k1", "{\"ok\":true}", 700)
        .await
        .expect("save_app_metadata");
    relax_and_verify("save_app_metadata");

    storage.shutdown().await.expect("shutdown");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn proptest_bitmap_sqlite_persistence_roundtrip(
        total_size in 1u64..262_144,
        ops in proptest::collection::vec((0u64..262_144, 0u64..16_384), 1..12),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async move {
            let tmp = tempdir().expect("tempdir");
            let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
            let task = TransferTask::new(Namespace::default(), TransferKind::Download, total_size, 100);
            storage.upsert_task(&task).await.expect("upsert");

            let mut expected = ChunkBitmap::new(total_size);
            for (off, len) in ops {
                expected.mark_range_done(off, len).expect("mark expected");
                storage
                    .mark_chunk_done(task.id, total_size, off, len, None, 200)
                    .await
                    .expect("mark storage");
            }

            // Overlay must match immediately before flush.
            let overlay = storage.get_resume_bitmap(task.id).await.expect("overlay").expect("bm");
            prop_assert_eq!(&overlay, &expected);

            storage.shutdown().await.expect("shutdown");

            // Reopen and verify SQLite persisted bitmap matches exactly.
            let reopened = StorageHandle::open_in_dir(tmp.path()).await.expect("reopen");
            let persisted = reopened.get_resume_bitmap(task.id).await.expect("persisted").expect("bm");
            prop_assert_eq!(&persisted, &expected);
            reopened.shutdown().await.expect("shutdown 2");
            Ok(())
        })?;
    }
}
