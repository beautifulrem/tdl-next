use super::*;
use crate::disk::resolve_download_paths;
use tdl_core::TransferId;

#[test]
fn final_stream_header_distinguishes_empty_input_from_a_short_read() {
    let mut file = tempfile::tempfile().expect("file");
    let mut tracker = HeaderTracker::new(0);
    assert_eq!(
        tracker
            .reconfigure_from_file(&mut file, "stream", 0)
            .expect("empty"),
        None
    );
    assert!(
        tracker
            .reconfigure_from_file(&mut file, "stream", 1)
            .is_err()
    );
    assert_eq!(tracker.header_len, 0);
    file.set_len(1).expect("extend");
    assert_eq!(
        tracker
            .reconfigure_from_file(&mut file, "stream", 1)
            .expect("header"),
        Some(compute_part_header_crc32(&[0])),
    );
}

#[tokio::test]
async fn finalize_waits_for_writer_exit_even_when_the_reply_is_lost() {
    let (tx, mut rx) = mpsc::channel(1);
    let (dropped, reply_lost) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || {
        drop(rx.blocking_recv().expect("finalize request"));
        dropped.send(()).expect("notify test");
        wait.recv_timeout(Duration::from_secs(5))
            .expect("release writer");
    });
    let writer = BoundedDiskWriter {
        tx,
        join,
        bytes_sem: Arc::new(Semaphore::new(1)),
        max_buffered_bytes: 1,
    };
    let mut finalize = tokio::spawn(writer.finalize(false, None));
    reply_lost.await.expect("writer took request");
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut finalize)
            .await
            .is_err()
    );
    release.send(()).expect("release");
    assert!(matches!(
        finalize.await.expect("finalize"),
        Err(EngineError::Io(_))
    ));
}

#[tokio::test]
async fn oversized_disk_capacities_are_rejected_before_staging() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = resolve_download_paths(dir.path(), Path::new("out.bin"), TransferId::new(), false)
        .expect("paths");
    for (name, cfg) in [
        (
            "write_queue_chunks",
            DiskIoConfig {
                write_queue_chunks: Semaphore::MAX_PERMITS + 1,
                ..DiskIoConfig::default()
            },
        ),
        (
            "max_buffered_bytes",
            DiskIoConfig {
                max_buffered_bytes: Semaphore::MAX_PERMITS + 1,
                ..DiskIoConfig::default()
            },
        ),
    ] {
        let err = BoundedDiskWriter::open(paths.clone(), 8192, false, &cfg)
            .await
            .expect_err("oversized capacity");
        assert!(matches!(err, EngineError::InvalidInput(message) if message.contains(name)));
        assert!(!paths.part_path.as_path().exists());
    }
}

#[tokio::test]
async fn cancel_before_publication_preserves_existing_file_and_staged_bytes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = resolve_download_paths(dir.path(), Path::new("out.bin"), TransferId::new(), false)
        .expect("paths");
    std::fs::write(paths.final_path.as_path(), b"old").expect("original");
    let writer = BoundedDiskWriter::open(paths.clone(), 3, false, &DiskIoConfig::default())
        .await
        .expect("open");
    writer
        .write_chunk(0, Bytes::from_static(b"new"))
        .await
        .expect("write");
    let cancel = crate::CancelToken::new();
    cancel.cancel();
    let result = writer.finalize_to(true, None, None, Some(cancel)).await;
    assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
    assert_eq!(
        std::fs::read(paths.final_path.as_path()).expect("original"),
        b"old"
    );
    assert_eq!(
        std::fs::read(paths.part_path.as_path()).expect("staging"),
        b"new"
    );
}

#[tokio::test]
async fn finalize_refuses_a_truncated_staging_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = resolve_download_paths(dir.path(), Path::new("out.bin"), TransferId::new(), false)
        .expect("paths");
    let writer = BoundedDiskWriter::open(paths.clone(), 4096, false, &DiskIoConfig::default())
        .await
        .expect("open");
    writer
        .write_chunk(0, Bytes::from(vec![7; 4096]))
        .await
        .expect("write");
    std::fs::write(paths.part_path.as_path(), b"short").expect("truncate");
    assert!(matches!(
        writer.finalize(false, None).await,
        Err(EngineError::Integrity(_))
    ));
    assert!(!paths.final_path.as_path().exists());
}

#[cfg(unix)]
#[tokio::test]
async fn finalize_refuses_a_replaced_staging_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = resolve_download_paths(dir.path(), Path::new("out.bin"), TransferId::new(), false)
        .expect("paths");
    let writer = BoundedDiskWriter::open(paths.clone(), 4096, false, &DiskIoConfig::default())
        .await
        .expect("open");
    writer
        .write_chunk(0, Bytes::from(vec![7; 4096]))
        .await
        .expect("write");
    let part = paths.part_path.as_path();
    std::fs::rename(part, dir.path().join("moved")).expect("move");
    std::fs::write(part, [4; 4096]).expect("replace");
    assert!(matches!(
        writer.finalize(true, None).await,
        Err(EngineError::UnsafePath(_))
    ));
    assert!(!paths.final_path.as_path().exists());
    assert_eq!(std::fs::read(part).expect("replacement"), [4; 4096]);
}

#[tokio::test]
async fn bounded_disk_writer_writes_crc_and_finalizes_atomically() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tid = TransferId::new();
    let paths =
        resolve_download_paths(dir.path(), Path::new("sub/out.bin"), tid, false).expect("resolve");
    let cfg = DiskIoConfig {
        write_queue_chunks: 2,
        max_buffered_bytes: 524_288,
        ..DiskIoConfig::default()
    };
    let writer = BoundedDiskWriter::open(paths.clone(), 8192, false, &cfg)
        .await
        .expect("open writer");
    let first = vec![0x11u8; 4096];
    let second = vec![0x22u8; 4096];
    let crc1 = writer
        .write_chunk(0, Bytes::from(first.clone()))
        .await
        .expect("write 1");
    assert_eq!(crc1, Some(compute_part_header_crc32(&first)));
    let _ = writer
        .write_chunk(4096, Bytes::from(second.clone()))
        .await
        .expect("write 2");
    let final_p = writer
        .finalize(false, Some(1_700_000_000))
        .await
        .expect("finalize");
    assert!(!paths.part_path.as_path().exists());
    let on_disk = std::fs::read(&final_p).expect("read");
    assert_eq!(&on_disk[..4096], first.as_slice());
    assert_eq!(&on_disk[4096..], second.as_slice());
}

#[tokio::test]
async fn resume_without_completed_header_does_not_seed_preallocated_zero_crc() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = resolve_download_paths(
        dir.path(),
        Path::new("prealloc.bin"),
        TransferId::new(),
        false,
    )
    .expect("resolve");
    let cfg = DiskIoConfig::default();

    // Simulate a preallocated `.part` where chunk 1 completed but chunk 0 (0..4096) did not.
    std::fs::write(paths.part_path.as_path(), vec![0u8; 8192]).expect("seed prealloc");
    let writer = BoundedDiskWriter::open_with_mode(
        paths,
        8192,
        StagingOpenMode::Resume {
            header_ranges: Vec::new(),
            min_len: 8192,
            verified_header: None,
        },
        &cfg,
    )
    .await
    .expect("open resumed");
    let tail_crc = writer
        .write_chunk(4096, Bytes::from(vec![0xAB; 4096]))
        .await
        .expect("write tail");
    assert_eq!(
        tail_crc, None,
        "uncompleted preallocated header must not emit a zero-byte CRC"
    );
    let head = vec![0xCD; 4096];
    let head_crc = writer
        .write_chunk(0, Bytes::from(head.clone()))
        .await
        .expect("write head");
    assert_eq!(head_crc, Some(compute_part_header_crc32(&head)));
    writer.close().await;
}

#[tokio::test]
async fn partial_header_resume_computes_crc_when_remaining_header_bytes_arrive() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = resolve_download_paths(
        dir.path(),
        Path::new("precise_partial_header.bin"),
        TransferId::new(),
        false,
    )
    .expect("resolve");
    let cfg = DiskIoConfig::default();

    // Simulate Precise1KiB resume where [0..2048) is already on disk and [2048..4096) is missing.
    let mut disk_part = vec![0u8; 8192];
    disk_part[..2048].fill(0x11);
    std::fs::write(paths.part_path.as_path(), &disk_part).expect("seed partial header");

    let writer = BoundedDiskWriter::open_with_mode(
        paths,
        8192,
        StagingOpenMode::Resume {
            header_ranges: vec![ByteRange {
                start: 0,
                end: 2048,
            }],
            min_len: 2048,
            verified_header: None,
        },
        &cfg,
    )
    .await
    .expect("open resumed");

    let tail_crc = writer
        .write_chunk(4096, Bytes::from(vec![0x99; 4096]))
        .await
        .expect("write tail");
    assert_eq!(
        tail_crc, None,
        "partial header must not emit a CRC until [2048..4096) arrives"
    );

    let second_half = vec![0x22; 2048];
    let completed_crc = writer
        .write_chunk(2048, Bytes::from(second_half.clone()))
        .await
        .expect("write second half of header");
    let mut expected_header = vec![0x11; 2048];
    expected_header.extend_from_slice(&second_half);
    assert_eq!(
        completed_crc,
        Some(compute_part_header_crc32(&expected_header))
    );
    writer.close().await;
}

#[tokio::test]
async fn resume_open_fails_closed_when_part_is_missing_truncated_or_oversized() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = resolve_download_paths(
        dir.path(),
        Path::new("missing.bin"),
        TransferId::new(),
        false,
    )
    .expect("resolve");
    let cfg = DiskIoConfig::default();

    // Missing `.part` must fail closed instead of zero-creating a new file.
    let missing_err = BoundedDiskWriter::open_with_mode(
        paths.clone(),
        8192,
        StagingOpenMode::Resume {
            header_ranges: vec![ByteRange {
                start: 0,
                end: 4096,
            }],
            min_len: 4096,
            verified_header: None,
        },
        &cfg,
    )
    .await
    .expect_err("missing .part must error on resume");
    assert!(matches!(missing_err, EngineError::Integrity(_)));
    assert!(!paths.part_path.as_path().exists());

    // Truncated `.part` shorter than min_len must also fail closed without zero-extending.
    std::fs::write(paths.part_path.as_path(), vec![0xAA; 1024]).expect("write truncated");
    let trunc_err = BoundedDiskWriter::open_with_mode(
        paths.clone(),
        8192,
        StagingOpenMode::Resume {
            header_ranges: vec![ByteRange {
                start: 0,
                end: 4096,
            }],
            min_len: 4096,
            verified_header: None,
        },
        &cfg,
    )
    .await
    .expect_err("truncated .part must error on resume");
    assert!(matches!(trunc_err, EngineError::Integrity(_)));
    assert_eq!(
        std::fs::metadata(paths.part_path.as_path())
            .expect("meta")
            .len(),
        1024
    );

    // Oversized `.part` exceeding total_size must fail closed without silently truncating.
    std::fs::write(paths.part_path.as_path(), vec![0xBB; 12_288]).expect("write oversized");
    let oversized_err = BoundedDiskWriter::open_with_mode(
        paths.clone(),
        8192,
        StagingOpenMode::Resume {
            header_ranges: vec![ByteRange {
                start: 0,
                end: 4096,
            }],
            min_len: 4096,
            verified_header: None,
        },
        &cfg,
    )
    .await
    .expect_err("oversized .part must error on resume");
    assert!(matches!(oversized_err, EngineError::Integrity(_)));
    assert_eq!(
        std::fs::metadata(paths.part_path.as_path())
            .expect("meta")
            .len(),
        12_288
    );
}

#[tokio::test]
async fn reset_total_size_propagates_disk_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths =
        resolve_download_paths(dir.path(), Path::new("reset.bin"), TransferId::new(), false)
            .expect("paths");
    let writer = BoundedDiskWriter::open(paths.clone(), 1024, false, &DiskIoConfig::default())
        .await
        .expect("open writer");
    writer.reset_total_size(2048).await.expect("reset size");
    assert_eq!(
        std::fs::metadata(paths.part_path.as_path())
            .expect("metadata")
            .len(),
        2048
    );
    let err = writer
        .reset_total_size(u64::MAX)
        .await
        .expect_err("u64::MAX reset must report the disk error");
    assert!(matches!(
        err,
        EngineError::Io(_) | EngineError::DiskFull { .. }
    ));
    assert_eq!(
        std::fs::metadata(paths.part_path.as_path())
            .expect("metadata after failed reset")
            .len(),
        2048
    );
    writer.close().await;
}

#[tokio::test]
async fn fresh_open_preserves_a_user_file_at_the_legacy_staging_name() {
    let dir = tempfile::tempdir().expect("tempdir");
    let legacy = dir.path().join("foo.part");
    std::fs::write(&legacy, b"sentinel").expect("write sentinel");
    let paths = resolve_download_paths(dir.path(), Path::new("foo"), TransferId::new(), false)
        .expect("paths");
    let writer = BoundedDiskWriter::open(paths.clone(), 1024, false, &DiskIoConfig::default())
        .await
        .expect("open writer");
    assert_eq!(std::fs::read(&legacy).expect("read sentinel"), b"sentinel");
    writer.close().await;
}

#[tokio::test]
async fn preallocation_failure_removes_newly_created_staging_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = resolve_download_paths(
        dir.path(),
        Path::new("too_big.bin"),
        TransferId::new(),
        false,
    )
    .expect("paths");
    let err = BoundedDiskWriter::open(paths.clone(), u64::MAX, false, &DiskIoConfig::default())
        .await
        .expect_err("u64::MAX set_len must fail");
    assert!(matches!(
        err,
        EngineError::Io(_) | EngineError::DiskFull { .. }
    ));
    assert!(
        !paths.part_path.as_path().exists(),
        "failed preallocation must not leave an orphaned .part file behind"
    );
}

#[tokio::test]
async fn verified_header_resume_does_not_reemit_crc_for_non_header_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = resolve_download_paths(
        dir.path(),
        Path::new("verified_resume.bin"),
        TransferId::new(),
        false,
    )
    .expect("resolve");
    let head = vec![0x55u8; 4096];
    let crc = compute_part_header_crc32(&head);
    let mut part = vec![0u8; 8192];
    part[..4096].copy_from_slice(&head);
    std::fs::write(paths.part_path.as_path(), &part).expect("seed part");

    let source = Some(Box::new(
        std::fs::metadata(paths.part_path.as_path()).expect("metadata"),
    ));
    let writer = BoundedDiskWriter::open_with_mode(
        paths,
        8192,
        StagingOpenMode::Resume {
            header_ranges: Vec::new(),
            min_len: 4096,
            verified_header: Some(VerifiedHeader { crc, source }),
        },
        &DiskIoConfig::default(),
    )
    .await
    .expect("open resumed");

    let non_header_crc = writer
        .write_download_chunk(4096, Bytes::from(vec![0x77u8; 4096]))
        .await
        .expect("write non-header chunk");
    assert_eq!(
        non_header_crc, None,
        "resumed non-header write must not re-emit an already-persisted header CRC"
    );
    let current = writer
        .write_chunk(4096, Bytes::from_static(b"tail"))
        .await
        .expect("public write");
    assert_eq!(
        current,
        Some(crc),
        "public writes still report the full header CRC"
    );
    let unchanged = writer
        .write_download_chunk(0, Bytes::from(head))
        .await
        .expect("same header");
    assert_eq!(unchanged, None);
    writer.close().await;
}

#[tokio::test]
async fn verified_header_partial_rewrite_keeps_unmodified_bytes_in_checksum() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = resolve_download_paths(
        dir.path(),
        Path::new("partial-header.bin"),
        TransferId::new(),
        false,
    )
    .expect("resolve");
    let mut head = vec![0x55; 4096];
    std::fs::write(paths.part_path.as_path(), &head).expect("seed part");
    let source = Some(Box::new(
        std::fs::metadata(paths.part_path.as_path()).expect("metadata"),
    ));
    let writer = BoundedDiskWriter::open_with_mode(
        paths,
        4096,
        StagingOpenMode::Resume {
            header_ranges: Vec::new(),
            min_len: 4096,
            verified_header: Some(VerifiedHeader {
                crc: compute_part_header_crc32(&head),
                source,
            }),
        },
        &DiskIoConfig::default(),
    )
    .await
    .expect("verified header");

    for offset in [127, 257] {
        head[offset] = 0x66;
        let crc = writer
            .write_chunk(offset as u64, Bytes::from_static(&[0x66]))
            .await
            .expect("patch header");
        assert_eq!(crc, Some(compute_part_header_crc32(&head)));
    }
    writer.close().await;
}

#[tokio::test]
async fn changed_header_between_verification_and_writer_open_preserves_the_part() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = resolve_download_paths(
        dir.path(),
        Path::new("changed.bin"),
        TransferId::new(),
        false,
    )
    .expect("resolve");
    let part = paths.part_path.as_path();
    let original = [0x33; 4096];
    std::fs::write(part, original).expect("original");
    let crc = compute_part_header_crc32(&original);
    let prior = std::fs::metadata(part).expect("metadata");
    let changed = [0x77; 4096];
    std::fs::rename(part, dir.path().join("old-part")).expect("move original");
    std::fs::write(part, changed).expect("changed while claiming");
    for source in [None, Some(Box::new(prior))] {
        let error = BoundedDiskWriter::open_with_mode(
            paths.clone(),
            8192,
            StagingOpenMode::Resume {
                header_ranges: Vec::new(),
                min_len: 4096,
                verified_header: Some(VerifiedHeader { crc, source }),
            },
            &DiskIoConfig::default(),
        )
        .await
        .expect_err("reject obsolete verified header");
        assert!(matches!(error, EngineError::Integrity(_)));
        assert_eq!(std::fs::read(part).expect("preserved part"), changed);
    }
}
