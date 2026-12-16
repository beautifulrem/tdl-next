use super::*;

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

async fn download_with_checked_tail(storage: &StorageHandle) -> TransferTask {
    let task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
    storage.upsert_task(&task).await.expect("seed");
    storage
        .mark_download_chunk_done(task.id, 8192, 4096, &[1; 4096], Some(123), 101)
        .await
        .expect("old tail");
    storage.flush().await.expect("persist old checksum");
    task
}

#[tokio::test]
async fn resizing_a_download_discards_checks_from_the_previous_bitmap() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let path = tmp.path().join("fresh.part");
    let fresh = vec![2; 8192];
    std::fs::write(&path, &fresh).expect("new content");
    for final_size in [12_288, 8192] {
        let id = download_with_checked_tail(&storage).await.id;

        // The total can even return to its original value before the batch flushes.
        storage
            .mark_download_chunk_done(id, 12_288, 0, &fresh, None, 102)
            .await
            .expect("new content");
        if final_size == 8192 {
            storage
                .mark_download_chunk_done(id, final_size, 0, &fresh, None, 103)
                .await
                .expect("resize again");
        }
        storage.flush().await.expect("flush new bitmap");
        let (bitmap, crc) = storage
            .get_bitmap_with_crc(id)
            .await
            .expect("get")
            .expect("bitmap");
        assert_eq!(bitmap.total_size(), final_size);
        assert_eq!(crc, None, "stale header CRC");
        let checked = storage
            .verify_download_chunks(id, path.clone(), bitmap)
            .await
            .expect("verify");
        assert_eq!(
            checked.completed_bytes(),
            fresh.len() as u64,
            "size {final_size}"
        );
    }
    storage.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn replacing_nonempty_progress_keeps_only_checks_for_the_same_size() {
    let tmp = tempdir().expect("tempdir");
    let storage = StorageHandle::open_in_dir(tmp.path()).await.expect("open");
    let mut task = download_with_checked_tail(&storage).await;
    let path = tmp.path().join("new.part");
    std::fs::write(&path, [2; 8192]).expect("new content");
    for (size, expected) in [(8192, 4096), (12_288, 8192)] {
        task.bitmap = ChunkBitmap::new(size);
        task.bitmap.mark_range_done(0, 8192);
        storage.upsert_task(&task).await.expect("replace bitmap");
        let checked = storage
            .verify_download_chunks(task.id, path.clone(), task.bitmap.clone())
            .await
            .expect("verify replacement");
        assert_eq!(checked.completed_bytes(), expected, "total {size}");
    }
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
