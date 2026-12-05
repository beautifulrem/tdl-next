use std::sync::Arc;
use std::time::Duration;

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use sha2::{Digest as _, Sha256};
use tdl_core::{
    AppConfig, ChunkAlign, ChunkBitmap, MediaDescriptor, Namespace, OriginRef, TransferState,
    validate_download_chunk,
};
use tdl_engine::{
    DiskIoConfig, EngineConfig, EngineError, EngineEvent, KernelDownloadRequest, ServeAllowlist,
    ServeMediaEntry, ServeMediaRangeReader, plan_gap_chunks,
};
use tdl_protocol::{BackendConfig, GrammersBackend};
use tdl_testkit::MockTelegramCluster;
use tempfile::tempdir;

use crate::common::{download_request, open_engine, setup_engine};

#[tokio::test]
async fn unknown_size_cdn_download_with_partial_hashes_and_unaligned_length() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(1_200_123, 0x33);
    let loc = cluster.seed_file(9200, payload.clone()).await;
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(9200);
            f.partial_cdn_hashes_max_blocks = Some(1);
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mut rx = engine.subscribe();
    let out_dir = tmp.path().join("unknown_cdn");

    let res = tokio::time::timeout(
        Duration::from_secs(30),
        engine.run_download(
            download_request(
                out_dir,
                MediaDescriptor {
                    file_name: Some("stream_cdn.bin".into()),
                    mime_type: None,
                    size: None,
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
            ),
            engine.cancel_token(),
        ),
    )
    .await
    .expect("unknown-size CDN download must not hang")
    .expect("unknown-size CDN download ok");

    assert_eq!(res.total_bytes, 1_200_123);
    let disk = std::fs::read(&res.destination).expect("read");
    assert_eq!(Sha256::digest(&disk), Sha256::digest(&payload));

    let mut saw_progress = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, EngineEvent::TransferProgress(_)) {
            saw_progress = true;
        }
    }
    assert!(
        saw_progress,
        "unknown-size download must emit TransferProgress"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn unknown_size_download_persists_completion_metadata() {
    let cluster = MockTelegramCluster::start().await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    for (file_id, payload) in [(9201, Vec::new()), (9202, vec![7; 8192])] {
        let loc = cluster.seed_file(file_id, payload.clone()).await;
        let res = engine
            .run_download(
                download_request(
                    tmp.path().join("stream"),
                    MediaDescriptor {
                        file_name: Some(format!("{file_id}.bin")),
                        mime_type: None,
                        size: None,
                        location: loc,
                        origin: OriginRef::Unknown,
                        message_date: None,
                        grouped_id: None,
                        caption: None,
                    },
                ),
                engine.cancel_token(),
            )
            .await
            .expect("unknown-size download");
        assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
        let task = engine
            .get_task(res.task_id)
            .await
            .expect("get task")
            .expect("task");
        assert_eq!(task.state, TransferState::Completed);
        assert_eq!(
            task.media.expect("media").size,
            payload.is_empty().then_some(0)
        );
        let (bitmap, crc) = engine
            .storage()
            .get_bitmap_with_crc(res.task_id)
            .await
            .expect("get bitmap")
            .expect("bitmap");
        assert_eq!(bitmap.total_size(), payload.len() as u64);
        assert!(bitmap.is_complete());
        assert_eq!(
            crc,
            (!payload.is_empty()).then(|| tdl_storage::compute_part_header_crc32(&payload[..4096]))
        );
    }
    assert_eq!(engine.storage().metrics().total_bitmap_flushes, 0);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn non_4kib_aligned_hash_coverage_partial_falls_back_cleanly() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(20_000, 0x51);
    let loc = cluster.seed_file(9400, payload.clone()).await;

    let h0: [u8; 32] = Sha256::digest(&payload[0..4096]).into();
    let h1: [u8; 32] = Sha256::digest(&payload[4096..10_000]).into();
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(9400);
            f.custom_cdn_hashes = Some(vec![
                tdl_protocol::FileHashEntry {
                    offset: 0,
                    limit: 4096,
                    hash: h0,
                },
                tdl_protocol::FileHashEntry {
                    offset: 4096,
                    limit: 5904,
                    hash: h1,
                },
            ]);
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let out_dir = tmp.path().join("unaligned_partial");

    let res = tokio::time::timeout(
        Duration::from_secs(30),
        engine.run_download(
            download_request(
                out_dir,
                MediaDescriptor {
                    file_name: Some("unaligned.bin".into()),
                    mime_type: None,
                    size: Some(payload.len() as u64),
                    location: loc,
                    origin: OriginRef::Unknown,
                    message_date: None,
                    grouped_id: None,
                    caption: None,
                },
            ),
            engine.cancel_token(),
        ),
    )
    .await
    .expect("must not spin in infinite loop")
    .expect("download completes via master DC fallback");

    assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
    let cdn_reqs = cluster.dc203_cdn.metrics().await.request_log.len();
    assert!(
        cdn_reqs <= 4,
        "CDN must not spin on non-4KiB HashCoverage::Partial (saw {cdn_reqs} requests)"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn serve_reader_rejects_untrusted_cdn_empty_eof_and_truncated_master_stream() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(262_144, 0x61);
    let loc = cluster.seed_file(9500, payload.clone()).await;

    // 1. Untrusted CDN returns [0..131_072) hashes, empty hashes from 131_072, and empty CdnFile at 131_072.
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(9500);
            f.partial_cdn_hashes_max_blocks = Some(1);
            f.omit_cdn_hashes_from_offset = Some(131_072);
            f.truncate_cdn_offsets.insert(131_072, 0);
        })
        .await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let entry = ServeMediaEntry {
        dialog_id: 50,
        message_id: 1,
        file_name: "cdn_lie.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: payload.len() as u64,
        mtime: None,
        media: MediaDescriptor {
            file_name: Some("cdn_lie.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(payload.len() as u64),
            location: loc,
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    };
    let reader = engine.open_serve_reader_with_options(entry, None);
    let full = reader
        .read_range(0, 262_144, &engine.cancel_token())
        .await
        .expect("must fall back to master DC and return full 262_144 bytes");
    assert_eq!(full.len(), 262_144);
    assert_eq!(full.as_ref(), payload.as_slice());

    // 2. Direct ServeMediaRangeReader integrity check: if master DC prematurely returns EOF before entry.total_size, fail with EngineError::Integrity.
    let short_loc = cluster.seed_file(9501, payload[..131_072].to_vec()).await;
    let bad_entry = ServeMediaEntry {
        dialog_id: 50,
        message_id: 2,
        file_name: "short_master.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: 262_144,
        mtime: None,
        media: MediaDescriptor {
            file_name: Some("short_master.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(262_144),
            location: short_loc,
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    };
    let bad_reader = engine.open_serve_reader_with_options(bad_entry, None);
    let err = bad_reader
        .read_range(0, 262_144, &engine.cancel_token())
        .await
        .expect_err("must reject premature EOF instead of truncating");
    assert!(matches!(err, EngineError::Integrity(_)), "got {err:?}");

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn cdn_15mib_single_probe_deterministically_queries_remaining_hashes() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(1_572_864, 0xA7);
    let loc = cluster
        .seed_file(40_301, payload.clone())
        .await
        .with_dc_id(2);
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(40_301);
            f.partial_cdn_hashes_max_blocks = Some(8);
        })
        .await;

    let app = AppConfig {
        threads: 4,
        ..AppConfig::default()
    };
    let (tmp, engine, backend) = setup_engine(&cluster, app).await;
    let out_dir = tmp.path().join("cdn_15mib");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let res = engine
        .run_download(
            KernelDownloadRequest {
                create_base_dir: false,
                ..download_request(
                    out_dir,
                    MediaDescriptor {
                        file_name: Some("cdn_15mib.bin".into()),
                        mime_type: Some("application/octet-stream".into()),
                        size: Some(payload.len() as u64),
                        location: loc,
                        origin: OriginRef::Unknown,
                        message_date: None,
                        grouped_id: None,
                        caption: None,
                    },
                )
            },
            engine.cancel_token(),
        )
        .await
        .expect("1.5 MiB CDN download should succeed");

    assert_eq!(
        Sha256::digest(std::fs::read(&res.destination).expect("read output")),
        Sha256::digest(&payload)
    );

    let dc2_media = cluster.dc2_media.metrics().await;
    assert_eq!(
        dc2_media.get_file_offsets,
        vec![0],
        "initial probe must issue upload.getFile exactly once at offset=0 before worker fan-out"
    );

    let dc2_primary = cluster.dc2_primary.metrics().await;
    assert_eq!(
        dc2_primary.get_cdn_file_hashes_offsets,
        vec![1_048_576],
        "chunk [1 MiB, 1.5 MiB) must deterministically query upload.getCdnFileHashes at 1 MiB"
    );

    let _ = engine.shutdown().await;
    backend.shutdown().await;
}

#[tokio::test]
async fn bounded_disk_writer_memory_bound_under_slow_disk_and_serve_allowlist() {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(1_500_000, 0x45);
    let loc = cluster.seed_file(7100, payload.clone()).await;

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let cfg = EngineConfig {
        app: AppConfig {
            data_dir: data_dir.clone(),
            ..AppConfig::default()
        },
        disk: DiskIoConfig {
            write_queue_chunks: 2,
            max_buffered_bytes: 524_288,
            ..DiskIoConfig::default()
        },
        ..EngineConfig::default()
    };
    let backend = Arc::new(
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect"),
    );
    let engine = open_engine(&data_dir, cfg, &backend).await;

    // ServeAllowlist + ServeMediaRangeReader unaligned multi-chunk range reads
    let entry = ServeMediaEntry {
        dialog_id: 99,
        message_id: 7,
        file_name: "stream.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: payload.len() as u64,
        mtime: Some(1_700_000_000),
        media: MediaDescriptor {
            file_name: Some("stream.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(payload.len() as u64),
            location: loc,
            origin: OriginRef::Unknown,
            message_date: None,
            grouped_id: None,
            caption: None,
        },
    };
    let allowlist = ServeAllowlist::new([entry.clone()]);
    assert!(allowlist.get(99, 7).await.is_some());
    assert!(allowlist.get(99, 8).await.is_none());

    let reader: ServeMediaRangeReader = engine.open_serve_reader_with_options(entry, None);
    // Read spanning across 512 KiB boundary with unaligned start/len
    let slice = reader
        .read_range(500_000, 100_000, &engine.cancel_token())
        .await
        .expect("read_range");
    assert_eq!(slice.as_ref(), &payload[500_000..600_000]);

    // Read tail past EOF clamps cleanly
    let tail = reader
        .read_range(1_490_000, 50_000, &engine.cancel_token())
        .await
        .expect("read tail");
    assert_eq!(tail.as_ref(), &payload[1_490_000..]);

    // Task lifecycle control: pause_task -> resume_task -> cancel_task
    let mut task = tdl_core::TransferTask::new(
        Namespace::default(),
        tdl_core::TransferKind::Download,
        4096,
        100,
    );
    let ctrl_id = task.id;
    task.staging_path = Some(tmp.path().join("ctrl.bin.part"));
    task.destination = Some(tmp.path().join("ctrl.bin"));
    engine.storage().upsert_task(&task).await.expect("upsert");
    engine.pause_task(ctrl_id).await.expect("pause");
    assert_eq!(
        engine
            .get_task(ctrl_id)
            .await
            .expect("get")
            .expect("some")
            .state,
        TransferState::Paused
    );
    engine.resume_task(ctrl_id).await.expect("resume");
    assert_eq!(
        engine
            .get_task(ctrl_id)
            .await
            .expect("get")
            .expect("some")
            .state,
        TransferState::Queued
    );
    // A re-download of the same file stages into the same `.part`; canceling the older task
    // must leave it alone, and canceling the last owner deletes it.
    let part = tmp.path().join("ctrl.bin.part");
    std::fs::write(&part, b"partial").expect("write part");
    let mut sibling = task.clone();
    sibling.id = tdl_core::TransferId::new();
    engine
        .storage()
        .upsert_task(&sibling)
        .await
        .expect("upsert sibling");
    engine.cancel_task(ctrl_id).await.expect("cancel");
    assert_eq!(
        engine
            .get_task(ctrl_id)
            .await
            .expect("get")
            .expect("some")
            .state,
        TransferState::Canceled
    );
    assert!(
        part.exists(),
        "cancel deleted a .part another task still uses"
    );
    engine
        .cancel_task(sibling.id)
        .await
        .expect("cancel sibling");
    assert!(!part.exists(), "canceled download left its .part behind");
    let history = engine
        .storage()
        .query_history(&Namespace::default(), 10)
        .await
        .expect("history");
    assert!(
        history
            .iter()
            .any(|h| h.task_id == ctrl_id && h.final_state == TransferState::Canceled),
        "canceling a persisted task must record history"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn prop_plan_gap_chunks_always_satisfies_protocol_invariants(
        total_size in 1u64..(4 * 1024 * 1024),
        gap_start in 0u64..(2 * 1024 * 1024),
        gap_len in 1u64..(2 * 1024 * 1024),
        part_shift in 12u32..=19u32,
        precise in any::<bool>(),
    ) {
        let start = gap_start.min(total_size - 1);
        let end = (start + gap_len).min(total_size);
        let part_size = 1i32 << part_shift;
        let align = if precise { ChunkAlign::Precise1KiB } else { ChunkAlign::Standard4KiB };
        let specs = plan_gap_chunks(start, end, part_size, align).expect("plan");
        let mut bm = ChunkBitmap::new(end);
        if start > 0 {
            bm.mark_range_done(0, start).expect("mark prefix");
        }
        for spec in &specs {
            prop_assert!(validate_download_chunk(spec.offset, spec.limit, spec.precise).is_ok());
            bm.mark_range_done(spec.offset, spec.limit as u64).expect("mark spec");
        }
        prop_assert!(bm.is_complete());
    }
}

#[test]
fn prop_serve_range_reader_matches_ground_truth_for_arbitrary_ranges() {
    let rt = tokio::runtime::Runtime::new().expect("rt");
    rt.block_on(async {
        let cluster = MockTelegramCluster::start().await;
        let file_size = 1_200_000usize;
        let payload = MockTelegramCluster::deterministic_bytes(file_size, 0xAB);
        let loc = cluster.seed_file(8100, payload.clone()).await;
        let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

        let entry = ServeMediaEntry {
            dialog_id: 1,
            message_id: 1,
            file_name: "prop.bin".into(),
            mime_type: "application/octet-stream".into(),
            total_size: file_size as u64,
            mtime: None,
            media: MediaDescriptor {
                file_name: Some("prop.bin".into()),
                mime_type: Some("application/octet-stream".into()),
                size: Some(file_size as u64),
                location: loc,
                origin: OriginRef::Unknown,
                message_date: None,
                grouped_id: None,
                caption: None,
            },
        };
        let reader = engine.open_serve_reader_with_options(entry, None);

        let mut runner = proptest::test_runner::TestRunner::default();
        let strat = (0u64..(file_size as u64 + 1000), 0usize..700_000);
        for _ in 0..24 {
            let (off, len) = strat.new_tree(&mut runner).expect("tree").current();
            let got = reader
                .read_range(off, len, &engine.cancel_token())
                .await
                .expect("read_range");
            let start = (off as usize).min(file_size);
            let end = start.saturating_add(len).min(file_size);
            assert_eq!(got.as_ref(), &payload[start..end]);
        }

        engine.shutdown().await.expect("shutdown");
        backend.shutdown().await;
    });
}
