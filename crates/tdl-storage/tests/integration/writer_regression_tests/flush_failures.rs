use super::*;

/// Makes `chunk_bitmaps` upserts fail with a plain SQLite error (a trigger naming a missing table)
/// while reads keep working, so the failure lands on the flush whether or not the writer actor
/// has already staged the queued chunk update. (`RAISE` would yield a constraint error, which the
/// writer discards instead of retrying.)
fn block_bitmap_writes(conn: &rusqlite::Connection) {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         CREATE TRIGGER block_bitmap_writes BEFORE INSERT ON chunk_bitmaps
         BEGIN DELETE FROM missing_table; END;",
    )
    .expect("block chunk_bitmaps writes");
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

    let ext_conn = rusqlite::Connection::open(storage.db_path()).expect("ext open");
    block_bitmap_writes(&ext_conn);
    storage
        .mark_chunk_done(task.id, 8192, 0, 4096, None, 200)
        .await
        .expect("mark_chunk_done");

    // Allow the background flush timer to fire and hit transient failure + backoff.
    tokio::time::sleep(Duration::from_millis(55)).await;
    assert!(
        storage.flush().await.is_err(),
        "explicit flush must report error while table is unavailable"
    );

    // Restore table and verify pending bitmap flushes cleanly and clears overlay.
    ext_conn
        .execute_batch("DROP TRIGGER block_bitmap_writes;")
        .expect("unblock chunk_bitmaps writes");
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

const ANTI_HANG_TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn shutdown_returns_err_promptly_without_hanging_when_pending_flush_fails() {
    let tmp = tempdir().expect("tempdir");
    let opts = StorageOptions {
        bitmap_flush_interval: Duration::from_secs(60),
        bitmap_flush_batch_size: 64,
        ..StorageOptions::in_data_dir(tmp.path())
    };
    let storage = StorageHandle::open(opts).await.expect("open");
    let clone_handle = storage.clone();
    let task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    storage.upsert_task(&task).await.expect("upsert");

    block_bitmap_writes(&rusqlite::Connection::open(storage.db_path()).expect("ext open"));
    // Stage a pending chunk in the writer actor without triggering batch/timer flush yet.
    storage
        .mark_chunk_done(task.id, 8192, 0, 4096, None, 200)
        .await
        .expect("mark_chunk_done");

    let shutdown_res = tokio::time::timeout(ANTI_HANG_TIMEOUT, storage.shutdown())
        .await
        .expect("shutdown must not deadlock waiting on writer_join when flush fails");
    assert!(
        shutdown_res.is_err(),
        "shutdown must surface the pending bitmap flush error"
    );

    tokio::time::timeout(ANTI_HANG_TIMEOUT, clone_handle.shutdown())
        .await
        .expect("secondary clone shutdown must not hang")
        .expect("already-closed handle shutdown returns Ok");
}

/// Makes SQLite reject every `chunk_bitmaps` upsert for `task_id` with a constraint error
/// (`RAISE(ABORT)`), the kind of failure that retrying can never clear.
fn reject_bitmap_writes_for(conn: &rusqlite::Connection, task_id: tdl_core::TransferId) {
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = 5000;
         CREATE TRIGGER reject_bitmap_writes BEFORE INSERT ON chunk_bitmaps
         WHEN NEW.task_id = '{task_id}'
         BEGIN SELECT RAISE(ABORT, 'chunk bitmap rejected'); END;"
    ))
    .expect("reject chunk_bitmaps writes");
}

#[tokio::test]
async fn persistent_constraint_rejection_never_wedges_the_writer() {
    let tmp = tempdir().expect("tempdir");
    let opts = StorageOptions {
        bitmap_flush_interval: Duration::from_secs(60),
        bitmap_flush_batch_size: 64,
        ..StorageOptions::in_data_dir(tmp.path())
    };
    let storage = StorageHandle::open(opts).await.expect("open");
    let ns = Namespace::default();
    let rejected = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    let healthy = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 101);
    storage
        .upsert_task(&rejected)
        .await
        .expect("upsert rejected");
    storage.upsert_task(&healthy).await.expect("upsert healthy");
    reject_bitmap_writes_for(
        &rusqlite::Connection::open(storage.db_path()).expect("ext open"),
        rejected.id,
    );

    // A batch where one entry is rejected and another is fine.
    storage
        .mark_chunk_done(rejected.id, 8192, 0, 4096, None, 200)
        .await
        .expect("mark rejected");
    storage
        .mark_chunk_done(healthy.id, 8192, 0, 4096, None, 201)
        .await
        .expect("mark healthy");
    assert!(
        storage.flush().await.is_ok(),
        "a rejected entry is dropped from the flush"
    );
    let healthy_bm = storage
        .get_bitmap_with_crc(healthy.id)
        .await
        .expect("healthy bm")
        .expect("healthy row");
    assert_eq!(healthy_bm.0.completed_bytes(), 4096);

    // A batch holding only the rejected entry.
    storage
        .mark_chunk_done(rejected.id, 8192, 4096, 4096, None, 202)
        .await
        .expect("mark rejected again");
    assert!(
        storage.flush().await.is_ok(),
        "a lone rejected entry is dropped from the flush"
    );

    // The rejected progress is gone from the overlay and was never written.
    assert_eq!(storage.metrics().pending_overlay_bitmaps, 0);
    let rejected_bm = storage
        .get_resume_bitmap(rejected.id)
        .await
        .expect("rejected bm")
        .expect("rejected row");
    assert_eq!(rejected_bm.completed_bytes(), 0);

    // Nothing stays queued behind the rejection.
    let later = TransferTask::new(ns, TransferKind::Download, 8192, 103);
    tokio::time::timeout(ANTI_HANG_TIMEOUT, storage.upsert_task(&later))
        .await
        .expect("a write after the rejection must not hang")
        .expect("a write after the rejection must succeed");
    storage
        .mark_chunk_done(healthy.id, 8192, 4096, 4096, None, 204)
        .await
        .expect("mark healthy again");
    storage.flush().await.expect("flush after the rejection");
    let healthy_bm = storage
        .get_resume_bitmap(healthy.id)
        .await
        .expect("healthy bm")
        .expect("healthy row");
    assert_eq!(healthy_bm.completed_bytes(), 8192);

    tokio::time::timeout(ANTI_HANG_TIMEOUT, storage.shutdown())
        .await
        .expect("shutdown must not hang")
        .expect("shutdown");
}

#[tokio::test]
async fn checksum_constraint_rolls_back_only_the_rejected_download() {
    for failure in ["ABORT, 'checksum rejected'", "IGNORE"] {
        for resize in [false, true] {
            assert_checksum_rollback(failure, "INSERT", resize).await;
        }
        assert_checksum_rollback(failure, "DELETE", true).await;
    }
}

async fn assert_checksum_rollback(failure: &str, operation: &str, resize: bool) {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open(StorageOptions {
        bitmap_flush_interval: Duration::from_secs(60),
        bitmap_flush_batch_size: 64,
        ..StorageOptions::in_data_dir(tmp.path())
    })
    .await
    .expect("storage");
    let task = || TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    let rejected = task();
    let healthy = task();
    storage.upsert_task(&rejected).await.expect("rejected task");
    storage.upsert_task(&healthy).await.expect("healthy task");
    if resize {
        storage
            .mark_download_chunk_done(rejected.id, 12_288, 8192, &[3; 4096], Some(9), 150)
            .await
            .expect("previous tail");
        storage.flush().await.expect("previous checks");
    }
    let key = format!("download_crc:{}:", rejected.id);
    let previous = storage
        .list_app_metadata_prefix(&key)
        .await
        .expect("previous");
    assert_eq!(previous.len(), usize::from(resize));
    // Reject either the removal of the old tail or the insertion of the second checksum.
    let (field, offset) = if operation == "DELETE" {
        ("OLD", 8192)
    } else {
        ("NEW", 4096)
    };
    rusqlite::Connection::open(storage.db_path())
        .expect("external writer")
        .execute_batch(&format!(
            "CREATE TRIGGER reject_checksum BEFORE {operation} ON app_metadata
             WHEN {field}.key = '{key}{offset:016x}'
             BEGIN SELECT RAISE({failure}); END;"
        ))
        .expect("install trigger");
    let data = [7; 4096];
    for (id, offset) in [(rejected.id, 0), (healthy.id, 0), (rejected.id, 4096)] {
        storage
            .mark_download_chunk_done(id, 8192, offset, &data, Some(42), 200)
            .await
            .expect("mark");
    }
    storage.flush().await.expect("mixed batch");
    assert_eq!(storage.metrics().pending_overlay_bitmaps, 0);
    let (bitmap, crc) = storage
        .get_bitmap_with_crc(rejected.id)
        .await
        .expect("read")
        .expect("row");
    let old_total = if resize { 12_288 } else { 8192 };
    assert_eq!(bitmap.total_size(), old_total);
    assert_eq!(
        storage
            .get_task(rejected.id)
            .await
            .expect("task")
            .expect("row")
            .bitmap,
        bitmap
    );
    assert_eq!(bitmap.completed_bytes(), if resize { 4096 } else { 0 });
    assert_eq!(crc, resize.then_some(9));
    let checks = storage
        .list_app_metadata_prefix(&key)
        .await
        .expect("checks");
    assert_eq!(checks, previous);
    let healthy_key = format!("download_crc:{}:", healthy.id);
    assert_eq!(
        storage
            .list_app_metadata_prefix(&healthy_key)
            .await
            .expect("healthy check")
            .len(),
        1
    );
    assert_eq!(
        storage
            .get_resume_bitmap(healthy.id)
            .await
            .expect("read")
            .expect("progress")
            .completed_bytes(),
        4096
    );

    storage
        .mark_download_chunk_done(rejected.id, 8192, 4096, &data, None, 201)
        .await
        .expect("retry rejected row");
    tokio::time::timeout(ANTI_HANG_TIMEOUT, storage.upsert_task(&task()))
        .await
        .expect("writer available")
        .expect("subsequent write");
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn unstorable_bitmap_size_is_discarded_instead_of_blocking_later_writes() {
    let tmp = tempdir().expect("tempdir");
    let opts = StorageOptions {
        bitmap_flush_interval: Duration::from_secs(60),
        bitmap_flush_batch_size: 64,
        ..StorageOptions::in_data_dir(tmp.path())
    };
    let storage = StorageHandle::open(opts).await.expect("open");
    let ns = Namespace::default();
    let task = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 100);
    storage.upsert_task(&task).await.expect("upsert");

    // SQLite integers stop at i64::MAX, so this size can never be stored.
    storage
        .mark_chunk_done(task.id, u64::MAX, 0, 4096, None, 200)
        .await
        .expect("mark_chunk_done");
    assert!(
        storage.flush().await.is_ok(),
        "the unstorable update is dropped from the flush"
    );

    let later = TransferTask::new(ns, TransferKind::Download, 8192, 101);
    tokio::time::timeout(ANTI_HANG_TIMEOUT, storage.upsert_task(&later))
        .await
        .expect("a write after the unstorable update must not hang")
        .expect("a write after the unstorable update must succeed");
    assert_eq!(storage.metrics().pending_overlay_bitmaps, 0);
    storage
        .mark_chunk_done(task.id, 8192, 0, 4096, None, 202)
        .await
        .expect("mark with the real size");
    storage.flush().await.expect("flush with the real size");
    let bm = storage
        .get_resume_bitmap(task.id)
        .await
        .expect("bm")
        .expect("row");
    assert_eq!(bm.completed_bytes(), 4096);

    tokio::time::timeout(ANTI_HANG_TIMEOUT, storage.shutdown())
        .await
        .expect("shutdown must not hang")
        .expect("shutdown");
}
