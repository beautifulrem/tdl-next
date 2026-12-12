use std::fs;

use proptest::prelude::*;
use tdl_core::{ChunkBitmap, Namespace, TransferKind, TransferState, TransferTask};
use tdl_storage::{
    LATEST_SCHEMA_VERSION, SecretBackendMode, SecretStore, StorageError, StorageHandle,
    StorageOptions, compute_part_header_crc32,
};
use tempfile::tempdir;

#[tokio::test]
async fn unfinished_query_matches_domain_states_and_preserves_overlay_progress() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let ns = Namespace::default();
    let other = Namespace::new("other").expect("namespace");
    let mut expected = Vec::new();
    for (i, state) in [
        TransferState::Completed,
        TransferState::Paused,
        TransferState::Failed,
        TransferState::Canceled,
        TransferState::Queued,
        TransferState::Resolving,
        TransferState::WaitingRateLimit,
        TransferState::Running,
    ]
    .into_iter()
    .enumerate()
    {
        let mut task = TransferTask::new(ns.clone(), TransferKind::Download, 8192, i as i64);
        task.state = state;
        storage.upsert_task(&task).await.expect("task");
        if !state.is_terminal() {
            expected.push(task.id);
        }
    }
    let foreign = TransferTask::new(other, TransferKind::Upload, 8192, 100);
    storage.upsert_task(&foreign).await.expect("foreign");
    let active = *expected.last().expect("active");
    storage
        .mark_chunk_done(active, 8192, 4096, 4096, None, 200)
        .await
        .expect("chunk");
    let rows = storage
        .list_unfinished_tasks(Some(&ns))
        .await
        .expect("queue");
    assert_eq!(rows.iter().map(|t| t.id).collect::<Vec<_>>(), expected);
    assert_eq!(rows.last().expect("active").bitmap.completed_bytes(), 4096);
    assert_eq!(
        storage
            .list_unfinished_tasks(None)
            .await
            .expect("all queues")
            .len(),
        expected.len() + 1
    );
    assert_eq!(
        storage
            .list_tasks(None, None)
            .await
            .expect("all tasks")
            .len(),
        9
    );
    storage.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn task_paths_roundtrip_non_utf8_and_history() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::path::PathBuf;

    let tmp = tempdir().expect("tempdir");
    let handle = StorageHandle::open(StorageOptions::in_data_dir(&tmp.path().join("store")))
        .await
        .expect("open storage");
    let destination = PathBuf::from(OsString::from_vec(b"/tmp/out-\xff".to_vec()));
    let staging = PathBuf::from(OsString::from_vec(b"/tmp/out-\xff.part".to_vec()));
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 4096, 1_000);
    task.destination = Some(destination.clone());
    task.staging_path = Some(staging.clone());
    handle.upsert_task(&task).await.expect("upsert");

    let loaded = handle.get_task(task.id).await.expect("get").expect("row");
    assert_eq!(loaded.destination.as_deref(), Some(destination.as_path()));
    assert_eq!(loaded.staging_path.as_deref(), Some(staging.as_path()));

    let updated = PathBuf::from(OsString::from_vec(b"/tmp/out-\xfe".to_vec()));
    handle
        .update_task_destination(task.id, Some(&updated), false, 1_100)
        .await
        .expect("update destination");
    handle
        .update_task_state_via(
            task.id,
            &[TransferState::Running],
            TransferState::Completed,
            None,
            None,
            1_200,
        )
        .await
        .expect("complete task");
    let history = handle
        .query_history(&Namespace::default(), 10)
        .await
        .expect("history");
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].destination.as_deref(), Some(updated.as_path()));
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn sqlite_wal_migrations_overlay_concurrency_and_history() {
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

    let audit_rows = |namespace: &str| -> i64 {
        rusqlite::Connection::open(&db_path)
            .expect("open audit reader")
            .query_row(
                "SELECT COUNT(*) FROM config_audit WHERE namespace = ?1;",
                [namespace],
                |r| r.get(0),
            )
            .expect("count config_audit rows")
    };
    assert_eq!(
        audit_rows("orphan_ns"),
        0,
        "v3 migration must purge orphaned config_audit rows"
    );
    assert_eq!(audit_rows("default"), 1);

    let ns_rec = handle
        .get_namespace(&Namespace::default())
        .await
        .expect("get_namespace")
        .expect("default namespace preserved");
    assert_eq!(ns_rec.username.as_deref(), Some("alice"));
    assert_eq!(ns_rec.user_id, Some(1001));

    let secrets =
        SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    handle
        .purge_namespace_all(&secrets, &Namespace::default())
        .await
        .expect("purge_namespace_all");
    assert_eq!(
        audit_rows("default"),
        0,
        "purge_namespace_all must purge config_audit rows"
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
async fn immediate_metadata_writes_enforce_sidecar_permissions() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use tdl_protocol::PeerIdKind;
    use tdl_storage::{CachedPeerRecord, DcEndpointRecord};

    let tmp = tempdir().expect("tempdir");
    let ns = Namespace::default();
    let task = TransferTask::new(ns.clone(), TransferKind::Download, 4096, 100);
    {
        let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
        storage.upsert_task(&task).await.expect("upsert task");
        storage.shutdown().await.expect("shutdown");
    }

    // Each write runs on a freshly opened writer (whose sidecar check has not run yet) after the
    // sidecars were loosened, so the write path itself must restore `0o600`.
    async fn check_write<F, Fut>(dir: &std::path::Path, stage: &str, write: F)
    where
        F: FnOnce(StorageHandle) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let storage = StorageHandle::open_in_dir(dir).await.expect("open");
        let sidecar = |suffix: &str| {
            let mut os = storage.db_path().as_os_str().to_os_string();
            os.push(suffix);
            PathBuf::from(os)
        };
        let sidecars = [sidecar("-wal"), sidecar("-shm")];
        for p in &sidecars {
            if p.exists() {
                fs::set_permissions(p, fs::Permissions::from_mode(0o644)).expect("relax perm");
            }
        }
        write(storage.clone()).await;
        for p in &sidecars {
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
        storage.shutdown().await.expect("shutdown");
    }

    check_write(tmp.path(), "update_task_state", |s| async move {
        s.update_task_state(task.id, TransferState::Running, None, None, 150)
            .await
            .expect("update_task_state");
    })
    .await;
    check_write(tmp.path(), "upsert_peers", |s| async move {
        s.upsert_peers(
            &Namespace::default(),
            vec![CachedPeerRecord {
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
    })
    .await;
    check_write(tmp.path(), "save_dc_endpoints", |s| async move {
        s.save_dc_endpoints(
            &Namespace::default(),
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
    })
    .await;
    check_write(tmp.path(), "save_app_metadata", |s| async move {
        s.save_app_metadata("k1", "{\"ok\":true}", 700)
            .await
            .expect("save_app_metadata");
    })
    .await;
}

#[tokio::test]
async fn delete_app_metadata_removes_only_its_key() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    storage
        .save_app_metadata("keep", "1", 100)
        .await
        .expect("save keep");
    storage
        .save_app_metadata("drop", "2", 100)
        .await
        .expect("save drop");
    storage
        .save_app_metadata("retry", "new", 200)
        .await
        .expect("save retry");

    assert!(
        !storage
            .delete_app_metadata_if("keep", "old")
            .await
            .expect("stale mapping")
    );
    assert!(
        storage
            .delete_app_metadata_if("retry", "new")
            .await
            .expect("current mapping")
    );
    assert!(
        !storage
            .delete_app_metadata_if("retry", "new")
            .await
            .expect("removed mapping")
    );
    storage.delete_app_metadata("drop").await.expect("delete");
    storage
        .delete_app_metadata("missing")
        .await
        .expect("deleting a missing key is not an error");

    assert_eq!(
        storage.get_app_metadata("drop").await.expect("get drop"),
        None
    );
    assert_eq!(
        storage
            .get_app_metadata("keep")
            .await
            .expect("get keep")
            .as_deref(),
        Some("1")
    );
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
                expected.mark_range_done(off, len);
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

fn document_media(dc_id: i32, size: u64) -> tdl_core::MediaDescriptor {
    tdl_core::MediaDescriptor {
        file_name: Some("doc.bin".into()),
        mime_type: Some("application/octet-stream".into()),
        size: Some(size),
        location: tdl_protocol::FileLocation::Document {
            id: 42,
            access_hash: 7,
            file_reference: vec![1, 2, 3],
            dc_id,
            thumb_size: None,
        },
        origin: tdl_core::OriginRef::Unknown,
    }
}

#[tokio::test]
async fn reconcile_only_finalizes_confirmed_empty_downloads() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let empty_task = |file_name, size| {
        let destination = tmp.path().join(file_name);
        fs::write(&destination, []).expect("empty destination");
        let mut media = document_media(1, 0);
        media.size = size;
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 0, 100);
        task.state = TransferState::Running;
        task.staging_path = Some(destination.with_extension("part"));
        task.destination = Some(destination);
        task.media = Some(media);
        task
    };
    let unknown = empty_task("unknown.bin", None);
    let confirmed = empty_task("empty.bin", Some(0));
    storage.upsert_task(&unknown).await.expect("unknown");
    storage.upsert_task(&confirmed).await.expect("confirmed");

    let report = storage.reconcile_on_startup(200).await.expect("reconcile");
    assert_eq!(report.paused_interrupted, [unknown.id]);
    assert_eq!(report.finalized_completed, [confirmed.id]);
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn update_task_media_leaves_state_retry_fields_and_bitmap_alone() {
    let tmp = tempdir().expect("tempdir");
    let opts = StorageOptions {
        bitmap_flush_interval: std::time::Duration::from_secs(60),
        bitmap_flush_batch_size: 64,
        ..StorageOptions::in_data_dir(tmp.path())
    };
    let storage = StorageHandle::open(opts).await.expect("open");
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    task.media = Some(document_media(1, 8192));
    storage
        .upsert_task_with_crc(&task, Some(0xAAAA))
        .await
        .expect("upsert");
    storage
        .update_task_state(task.id, TransferState::Running, None, None, 110)
        .await
        .expect("running");
    storage
        .update_task_state(
            task.id,
            TransferState::WaitingRateLimit,
            Some("flood wait".into()),
            Some(5_000),
            120,
        )
        .await
        .expect("waiting");
    // Stays in the overlay: the flush interval is far away.
    storage
        .mark_chunk_done(task.id, 8192, 0, 4096, None, 130)
        .await
        .expect("mark");

    // Same size, no CRC: only the media changes.
    storage
        .update_task_media(task.id, &document_media(4, 8192), 8192, None, 140)
        .await
        .expect("update media");
    let got = storage.get_task(task.id).await.expect("get").expect("task");
    assert_eq!(got.state, TransferState::WaitingRateLimit);
    assert_eq!(got.attempt, 1);
    assert_eq!(got.rate_limit_until_ms, Some(5_000));
    assert_eq!(got.last_error.as_deref(), Some("flood wait"));
    assert_eq!(got.media, Some(document_media(4, 8192)));
    assert_eq!(got.bitmap.completed_bytes(), 4096);
    assert_eq!(got.updated_at_ms, 140);
    let (_, crc) = storage
        .get_bitmap_with_crc(task.id)
        .await
        .expect("bitmap")
        .expect("row");
    assert_eq!(crc, Some(0xAAAA), "a missing CRC must keep the stored one");

    // New size with a CRC, after the bitmap was reset for that size.
    storage
        .reset_bitmap(task.id, 16_384, 150)
        .await
        .expect("reset");
    storage
        .update_task_media(
            task.id,
            &document_media(4, 16_384),
            16_384,
            Some(0xBBBB),
            160,
        )
        .await
        .expect("update media and size");
    let got = storage.get_task(task.id).await.expect("get").expect("task");
    assert_eq!(got.state, TransferState::WaitingRateLimit);
    assert_eq!(got.rate_limit_until_ms, Some(5_000));
    assert_eq!(got.media, Some(document_media(4, 16_384)));
    assert_eq!(got.bitmap.total_size(), 16_384);
    assert_eq!(got.bitmap.completed_bytes(), 0);
    let (_, crc) = storage
        .get_bitmap_with_crc(task.id)
        .await
        .expect("bitmap")
        .expect("row");
    assert_eq!(crc, Some(0xBBBB));

    // Direct size change via update_task_media (without prior reset_bitmap) must keep
    // tasks.total_size and chunk_bitmaps.total_size synchronized and readable.
    storage
        .mark_chunk_done(task.id, 16_384, 0, 8192, None, 165)
        .await
        .expect("mark before shrink");
    storage
        .update_task_media(task.id, &document_media(5, 4096), 4096, Some(0xCCCC), 168)
        .await
        .expect("shrink media directly");
    let shrunk = storage
        .get_task(task.id)
        .await
        .expect("get shrunk")
        .expect("task");
    assert_eq!(shrunk.bitmap.total_size(), 4096);
    assert_eq!(shrunk.bitmap.completed_bytes(), 0);
    let (_, crc) = storage
        .get_bitmap_with_crc(task.id)
        .await
        .expect("bitmap shrunk")
        .expect("row");
    assert_eq!(crc, Some(0xCCCC));

    // A task that is gone is skipped.
    storage
        .update_task_media(
            tdl_core::TransferId::new(),
            &document_media(1, 1),
            1,
            Some(1),
            170,
        )
        .await
        .expect("missing task is not an error");
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn upserting_an_empty_bitmap_discards_the_old_header_crc() {
    let dir = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(dir.path()).await.expect("open");
    let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    task.bitmap.mark_range_done(0, 4096);
    storage
        .upsert_task_with_crc(&task, Some(0xAAAA))
        .await
        .expect("save part");
    storage.upsert_task(&task).await.expect("update task");
    let (_, crc) = storage
        .get_bitmap_with_crc(task.id)
        .await
        .expect("query")
        .expect("row");
    assert_eq!(crc, Some(0xAAAA));
    task.bitmap = ChunkBitmap::new(8192);
    storage.upsert_task(&task).await.expect("reset task");
    let (bitmap, crc) = storage
        .get_bitmap_with_crc(task.id)
        .await
        .expect("query")
        .expect("row");
    assert_eq!(bitmap.completed_bytes(), 0);
    assert_eq!(crc, None);
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn corrupt_persisted_sqlite_fields_return_database_corrupted() {
    let dir = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(dir.path()).await.expect("open");
    let task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    storage.upsert_task(&task).await.expect("upsert");
    storage.flush().await.expect("flush");

    // Corrupt `chunk_bitmaps.compact_ranges` directly in SQLite (non-multiple-of-16 payload).
    let raw = rusqlite::Connection::open(storage.db_path()).expect("raw open");
    raw.execute(
        "UPDATE chunk_bitmaps SET compact_ranges = X'DEADBEEF' WHERE task_id = ?1;",
        rusqlite::params![task.id.to_string()],
    )
    .expect("corrupt compact_ranges");
    drop(raw);

    let err_task = storage
        .get_task(task.id)
        .await
        .expect_err("corrupt compact_ranges must fail get_task");
    assert!(
        matches!(err_task, StorageError::DatabaseCorrupted(_)),
        "expected DatabaseCorrupted, got {err_task:?}"
    );
    let err_bm = storage
        .get_bitmap_with_crc(task.id)
        .await
        .expect_err("corrupt compact_ranges must fail get_bitmap_with_crc");
    assert!(
        matches!(err_bm, StorageError::DatabaseCorrupted(_)),
        "expected DatabaseCorrupted, got {err_bm:?}"
    );

    storage.shutdown().await.expect("shutdown");
}
