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
async fn metadata_updates_skip_deleted_tasks_but_reject_ignored_writes() {
    let tmp = tempdir().expect("tempdir");
    let store = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    let db = rusqlite::Connection::open(store.db_path()).expect("open database");
    db.execute_batch(
        "CREATE TRIGGER ignore_changes BEFORE UPDATE ON tasks BEGIN SELECT RAISE(IGNORE); END;",
    )
    .expect("skip updates");
    for exists in [false, true] {
        if exists {
            store.upsert_task(&task).await.expect("create");
        }
        let media = document_media(4, 4096);
        for result in [
            store
                .update_task_media(task.id, &media, 4096, Some(99), 200)
                .await,
            store.reset_bitmap(task.id, 4096, 200).await,
            store
                .update_task_destination(task.id, Some(tmp.path()), true, 200)
                .await,
        ] {
            assert_eq!(result.is_err(), exists, "exists={exists} result={result:?}");
        }
    }
    assert_eq!(store.get_task(task.id).await.expect("read"), Some(task));
    store.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn resets_recreate_a_missing_progress_row_with_the_requested_crc() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    let id = task.id;
    storage.upsert_task(&task).await.expect("seed task");
    let db = rusqlite::Connection::open(storage.db_path()).expect("open second writer");
    let remove_bitmap = || {
        assert_eq!(
            db.execute(
                "DELETE FROM chunk_bitmaps WHERE task_id = ?1",
                [id.to_string()]
            )
            .expect("remove bitmap"),
            1
        );
    };

    remove_bitmap();
    storage
        .update_task_media(id, &document_media(4, 8192), 8192, Some(123), 110)
        .await
        .expect("update media");
    assert_eq!(
        storage
            .get_bitmap_with_crc(id)
            .await
            .expect("read media CRC"),
        Some((ChunkBitmap::new(8192), Some(123)))
    );

    remove_bitmap();
    storage
        .reset_bitmap(id, 4096, 120)
        .await
        .expect("reset bitmap");
    let reset = Some((ChunkBitmap::new(4096), None));
    assert_eq!(
        storage
            .get_bitmap_with_crc(id)
            .await
            .expect("read reset progress"),
        reset
    );

    remove_bitmap();
    storage
        .update_task_destination(id, None, true, 130)
        .await
        .expect("reset destination");
    assert_eq!(
        storage
            .get_bitmap_with_crc(id)
            .await
            .expect("read destination progress"),
        reset
    );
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

mod database;
