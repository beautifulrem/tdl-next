use std::sync::Arc;
use std::time::Duration;

use tdl_core::{Namespace, TransferKind, TransferTask};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tempfile::tempdir;

mod flush_failures;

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
    let doomed_rev = storage
        .session_revision(&doomed_ns)
        .await
        .expect("session_revision");
    storage
        .purge_session(&secrets, doomed_rev)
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
