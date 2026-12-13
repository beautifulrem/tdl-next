use std::sync::Arc;
use std::time::Duration;

use tdl_core::{Namespace, TransferKind, TransferTask};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tempfile::tempdir;

#[tokio::test]
async fn canceling_sqlite_lock_waits_preserves_committed_state_and_uncontended_writes() {
    let tmp = tempdir().expect("tempdir");
    let cancel = tokio_util::sync::CancellationToken::new();
    let storage = StorageHandle::open_with_lock_cancellation(
        StorageOptions::in_data_dir(tmp.path()),
        cancel.clone(),
    )
    .await
    .expect("open");
    storage
        .save_app_metadata("test", "1", 1)
        .await
        .expect("first write");
    let writer = rusqlite::Connection::open(storage.db_path()).expect("other writer");
    writer.execute_batch("BEGIN IMMEDIATE").expect("lock");
    let mut write = Box::pin(storage.save_app_metadata("test", "2", 2));
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut write)
            .await
            .is_err()
    );
    cancel.cancel();
    let err = tokio::time::timeout(Duration::from_secs(2), write)
        .await
        .expect("lock wait did not stop")
        .expect_err("busy");
    assert!(
        matches!(err, tdl_storage::StorageError::Sqlite(_)),
        "{err:?}"
    );
    writer.execute_batch("ROLLBACK").expect("unlock");
    drop(writer);
    assert_eq!(
        storage
            .get_app_metadata("test")
            .await
            .expect("read")
            .as_deref(),
        Some("1")
    );
    storage
        .save_app_metadata("test", "3", 3)
        .await
        .expect("uncontended write");
    storage.shutdown().await.expect("shutdown");
    let reopened = StorageHandle::open(StorageOptions::in_data_dir(tmp.path()))
        .await
        .expect("reopen");
    assert_eq!(
        reopened
            .get_app_metadata("test")
            .await
            .expect("last write")
            .as_deref(),
        Some("3")
    );
    reopened.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn oversized_writer_queue_is_rejected_before_opening_sqlite() {
    let tmp = tempdir().expect("tempdir");
    let options = StorageOptions {
        writer_queue_capacity: tokio::sync::Semaphore::MAX_PERMITS + 1,
        ..StorageOptions::in_data_dir(tmp.path())
    };
    let path = options.db_path.clone();
    let err = StorageHandle::open(options)
        .await
        .expect_err("oversized queue");
    assert!(
        matches!(err, tdl_storage::StorageError::Domain(tdl_core::CoreError::InvalidConfig(message)) if message.contains("writer_queue_capacity"))
    );
    assert!(!path.exists());
}

#[tokio::test]
async fn unrepresentable_flush_interval_still_allows_explicit_flush() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open(StorageOptions {
        bitmap_flush_interval: Duration::MAX,
        ..StorageOptions::in_data_dir(tmp.path())
    })
    .await
    .expect("open");
    let task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    storage
        .upsert_task(&task)
        .await
        .expect("writer remains available");
    storage
        .mark_chunk_done(task.id, 8192, 0, 4096, None, 200)
        .await
        .expect("mark chunk");
    storage.flush().await.expect("explicit flush");
    assert_eq!(storage.metrics().total_bitmap_flushes, 1);
    storage.shutdown().await.expect("shutdown");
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
    // t1 lives in its own namespace so deleting that namespace deletes exactly t1.
    let doomed_ns = Namespace::new("doomed").expect("ns");

    let t1 = TransferTask::new(doomed_ns.clone(), TransferKind::Download, 8192, 100);
    let t2 = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 101);
    let t3 = TransferTask::new(ns.clone(), TransferKind::Download, 8192, 102);

    let secrets =
        SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    storage.upsert_task(&t1).await.expect("upsert t1");
    storage.upsert_task(&t3).await.expect("upsert t3");
    storage
        .purge_namespace_all(&secrets, &doomed_ns)
        .await
        .expect("delete t1 with its namespace");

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
async fn multiple_queued_chunk_updates_settle_overlay_ops() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open(StorageOptions {
        bitmap_flush_interval: Duration::from_secs(60),
        bitmap_flush_batch_size: 64,
        ..StorageOptions::in_data_dir(tmp.path())
    })
    .await
    .expect("open");
    let task = TransferTask::new(Namespace::default(), TransferKind::Download, 12_288, 100);
    storage.upsert_task(&task).await.expect("upsert");

    for offset in [0, 4096, 8192] {
        storage
            .mark_chunk_done(task.id, 12_288, offset, 4096, None, 200 + offset as i64)
            .await
            .expect("queue chunk update");
    }
    storage.flush().await.expect("flush queued updates");

    assert_eq!(storage.metrics().pending_overlay_bitmaps, 0);
    let bitmap = storage
        .get_resume_bitmap(task.id)
        .await
        .expect("read bitmap")
        .expect("bitmap exists");
    assert_eq!(bitmap.completed_bytes(), 12_288);
    storage.shutdown().await.expect("shutdown");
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
    let missing = final_task.bitmap.missing_ranges();
    assert_eq!(
        final_task.bitmap.completed_bytes(),
        total_size,
        "final bitmap missing ranges: {missing:?}; pending overlay bitmaps: {}",
        storage.metrics().pending_overlay_bitmaps
    );
    storage.shutdown().await.expect("shutdown");
}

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
    // Reject the second checksum after the bitmap and first checksum have been written.
    rusqlite::Connection::open(storage.db_path())
        .expect("external writer")
        .execute_batch(&format!(
            "CREATE TRIGGER reject_checksum BEFORE INSERT ON app_metadata
             WHEN NEW.key = 'download_crc:{}:{:016x}'
             BEGIN SELECT RAISE(ABORT, 'checksum rejected'); END;",
            rejected.id, 4096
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
    assert_eq!(bitmap.completed_bytes(), 0);
    assert_eq!(crc, None);
    let checks = storage
        .list_app_metadata_prefix("download_crc:")
        .await
        .expect("checks");
    assert_eq!(checks.len(), 1);
    assert!(
        checks[0]
            .0
            .starts_with(&format!("download_crc:{}:", healthy.id))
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
