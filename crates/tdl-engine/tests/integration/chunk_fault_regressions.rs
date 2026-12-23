use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest as _, Sha256};
use tdl_core::{
    AppConfig, MediaDescriptor, Namespace, OriginRef, PeerIdKind, PeerRefData, TransferKind,
    TransferState,
};
use tdl_engine::{
    CancelToken, EngineConfig, EngineError, EngineEvent, EngineHandle, KernelDownloadRequest,
};
use tdl_protocol::{
    DownloadChunk, FileLocation, LaneLease, MediaSummary, ProtocolError, TakeoutSessionId,
};
use tdl_testkit::{InMemBackend, InMemHooks, MockTelegramCluster};
use tempfile::tempdir;
use tokio::sync::{Barrier, Notify};

use crate::common::{download_request, open_engine, payload_chunk};

#[derive(Clone)]
enum ChunkFaultMode {
    PadTrailing {
        real_bytes: Vec<u8>,
        pad_to: usize,
    },
    WrongOffset {
        wrong_offset: u64,
    },
    /// Signals `reached`, then holds the chunk until the test meets it at `barrier`.
    BarrierHold {
        reached: Arc<Notify>,
        barrier: Arc<Barrier>,
        bytes: Vec<u8>,
    },
    /// Answers every request with an empty chunk (premature EOF).
    Empty,
    /// Answers every request with at most `max_len` bytes, never 4 KiB aligned.
    Short {
        max_len: usize,
    },
    /// Answers every request with `FILE_MIGRATE_X`.
    Migrate {
        dc_id: i32,
    },
    /// Answers an empty chunk at a displaced offset (not real EOF).
    WrongEmptyOffset,
}

struct FaultChunkHook {
    mode: ChunkFaultMode,
}

#[async_trait]
impl InMemHooks for FaultChunkHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        _location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        let res = match &self.mode {
            ChunkFaultMode::PadTrailing { real_bytes, pad_to } => {
                let mut chunk = payload_chunk(real_bytes, offset, limit, 0);
                if chunk.bytes.len() < *pad_to {
                    chunk.bytes.resize(*pad_to, 0xEE);
                }
                Ok(chunk)
            }
            ChunkFaultMode::WrongOffset { wrong_offset } => Ok(DownloadChunk {
                offset: *wrong_offset,
                bytes: vec![0xAA; (limit as usize).min(4096)],
                mtime: 0,
            }),
            ChunkFaultMode::BarrierHold {
                reached,
                barrier,
                bytes,
            } => {
                reached.notify_one();
                barrier.wait().await;
                Ok(payload_chunk(bytes, offset, limit, 0))
            }
            ChunkFaultMode::Empty => Ok(DownloadChunk {
                offset,
                bytes: Vec::new(),
                mtime: 0,
            }),
            ChunkFaultMode::Short { max_len } => Ok(DownloadChunk {
                offset,
                bytes: vec![0x5A; (limit as usize).min(*max_len)],
                mtime: 0,
            }),
            ChunkFaultMode::Migrate { dc_id } => Err(ProtocolError::FileMigrate { dc_id: *dc_id }),
            ChunkFaultMode::WrongEmptyOffset => Ok(DownloadChunk {
                offset: offset + 4096,
                bytes: Vec::new(),
                mtime: 0,
            }),
        };
        Some(res)
    }
}

async fn setup_fault_engine(mode: ChunkFaultMode) -> (tempfile::TempDir, EngineHandle) {
    setup_hooked_engine(FaultChunkHook { mode }).await
}

async fn setup_hooked_engine(hook: impl InMemHooks + 'static) -> (tempfile::TempDir, EngineHandle) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    };
    let mut cfg = EngineConfig::from_app_config(app).expect("engine cfg");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    cfg.max_chunk_retries = 0;
    let mock = Arc::new(InMemBackend::with_hooks(1, Arc::new(hook)));
    let engine = open_engine(&data_dir, cfg, &mock).await;
    (tmp, engine)
}

fn refreshed_avatar(origin: &OriginRef, photo_id: i64, size: Option<u64>) -> MediaSummary {
    let peer = tdl_core::PeerRefData {
        id: 42,
        kind: tdl_core::PeerIdKind::User,
        access_hash: Some(99),
    };
    MediaSummary {
        file_name: Some("avatar.jpg".into()),
        mime_type: Some("image/jpeg".into()),
        size,
        location: FileLocation::PeerPhoto {
            peer,
            photo_id,
            big: true,
            dc_id: 1,
        },
        origin: origin.clone(),
        video_meta: None,
        audio_meta: None,
    }
}

fn dummy_media(size: Option<u64>, name: &str) -> MediaDescriptor {
    MediaDescriptor {
        file_name: Some(name.into()),
        mime_type: Some("application/octet-stream".into()),
        size,
        location: FileLocation::Document {
            id: 7701,
            access_hash: 111,
            file_reference: vec![1, 2, 3, 4],
            dc_id: 1,
            thumb_size: None,
        },
        origin: OriginRef::Message {
            peer: PeerRefData {
                id: 2001,
                kind: PeerIdKind::Channel,
                access_hash: Some(200_111),
            },
            message_id: 1,
        },
    }
}

struct RecordingDownload {
    payload: Vec<u8>,
    short_first: bool,
    requests: Arc<std::sync::Mutex<Vec<(u64, i32)>>>,
}

#[async_trait]
impl InMemHooks for RecordingDownload {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        _location: &FileLocation,
        offset: u64,
        limit: i32,
        precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        assert!(!precise);
        self.requests
            .lock()
            .expect("requests")
            .push((offset, limit));
        assert!(offset <= self.payload.len() as u64);
        let len = if self.short_first && offset == 0 {
            131_072
        } else {
            limit
        };
        Some(Ok(payload_chunk(&self.payload, offset, len, 0)))
    }
}

#[tokio::test]
async fn sparse_resume_requests_only_gaps_and_restart_reads_every_block() {
    const BLOCK: usize = 131_072;
    let payload = MockTelegramCluster::deterministic_bytes(8 * BLOCK, 0x5C);
    for (restart, short_first) in [(false, false), (true, false), (false, true)] {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (tmp, engine) = setup_hooked_engine(RecordingDownload {
            payload: payload.clone(),
            short_first,
            requests: Arc::clone(&requests),
        })
        .await;
        let mut task = tdl_core::TransferTask::new(
            Namespace::default(),
            TransferKind::Download,
            payload.len() as u64,
            100,
        );
        let req = KernelDownloadRequest {
            task_id: Some(task.id),
            restart,
            ..download_request(
                tmp.path().to_path_buf(),
                dummy_media(Some(payload.len() as u64), "sparse.bin"),
            )
        };
        let paths =
            tdl_engine::resolve_download_paths(&req.base_dir, &req.relative_path, task.id, false)
                .expect("paths");
        task.media = Some(req.media.clone());
        task.destination = Some(paths.final_path.as_path().to_path_buf());
        task.staging_path = Some(paths.part_path.as_path().to_path_buf());
        task.state = TransferState::Paused;
        let mut staged = vec![0; payload.len()];
        // Resume with larger chunks than the original 128 KiB requests.
        let completed = if short_first {
            [4, 5, 6, 7]
        } else {
            [7, 4, 0, 5]
        };
        for i in completed {
            let range = i * BLOCK..(i + 1) * BLOCK;
            staged[range.clone()].copy_from_slice(&payload[range]);
            task.bitmap
                .mark_range_done((i * BLOCK) as u64, BLOCK as u64);
        }
        std::fs::write(paths.part_path.as_path(), &staged).expect("stage");
        engine
            .storage()
            .upsert_task_with_crc(
                &task,
                (!short_first).then(|| tdl_storage::compute_part_header_crc32(&staged[..4096])),
            )
            .await
            .expect("seed");
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            engine.run_download(req, engine.cancel_token()),
        )
        .await
        .expect("must finish")
        .expect("download");
        engine.shutdown().await.expect("shutdown");
        assert_eq!(result.task_id, task.id);
        assert_eq!(result.total_bytes, 1_048_576);
        assert_eq!(result.resumed_bytes, if restart { 0 } else { 524_288 });
        assert_eq!(
            Sha256::digest(std::fs::read(&result.destination).expect("read")),
            Sha256::digest(&payload)
        );
        assert!(!paths.part_path.as_path().exists());
        let mut actual = requests.lock().expect("requests").clone();
        actual.sort_unstable();
        let expected = if restart {
            vec![(0, 524_288), (524_288, 524_288)]
        } else if short_first {
            vec![(0, 524_288), (131_072, 262_144), (393_216, 131_072)]
        } else {
            vec![(131_072, 262_144), (393_216, 131_072), (786_432, 131_072)]
        };
        assert_eq!(
            actual, expected,
            "restart={restart} short_first={short_first}"
        );
    }
}

#[tokio::test]
async fn known_and_stream_downloads_clamp_padded_chunks_and_reject_wrong_offsets() {
    // 1. Non-4KiB-aligned file (5,000 bytes) where server pads response to 8,192 bytes:
    //    must clamp to 5,000 bytes and record exactly 1 transfer_history row.
    let real_payload = MockTelegramCluster::deterministic_bytes(5_000, 0x5C);
    let (tmp_pad, eng_pad) = setup_fault_engine(ChunkFaultMode::PadTrailing {
        real_bytes: real_payload.clone(),
        pad_to: 8_192,
    })
    .await;
    let out_dir = tmp_pad.path().join("out");
    let res = eng_pad
        .run_download(
            download_request(
                out_dir.clone(),
                dummy_media(Some(real_payload.len() as u64), "clamped.bin"),
            ),
            eng_pad.cancel_token(),
        )
        .await
        .expect("clamped download must succeed");
    assert_eq!(res.total_bytes, 5_000);
    let saved = std::fs::read(out_dir.join("clamped.bin")).expect("read clamped.bin");
    assert_eq!(
        saved.len(),
        5_000,
        "trailing padded bytes must be truncated"
    );
    assert_eq!(Sha256::digest(&saved), Sha256::digest(&real_payload));

    let hist = eng_pad
        .storage()
        .query_history(&Namespace::default(), 10)
        .await
        .expect("query_history");
    assert_eq!(
        hist.len(),
        1,
        "completed download must insert exactly 1 history row"
    );
    assert_eq!(hist[0].kind, TransferKind::Download);
    assert_eq!(hist[0].final_state, TransferState::Completed);

    eng_pad.shutdown().await.expect("shutdown");

    // 2. Mismatched chunk.offset on both known-size and unknown-size stream downloads fails closed.
    let (tmp_bad, eng_bad) =
        setup_fault_engine(ChunkFaultMode::WrongOffset { wrong_offset: 4096 }).await;
    let bad_dir = tmp_bad.path().join("bad_out");

    let known_err = eng_bad
        .run_download(
            download_request(bad_dir.clone(), dummy_media(Some(8_192), "bad_known.bin")),
            eng_bad.cancel_token(),
        )
        .await
        .expect_err("known-size download must reject wrong chunk.offset");
    assert!(
        matches!(known_err, EngineError::Protocol(_)),
        "got {known_err:?}"
    );

    let stream_err = eng_bad
        .run_download(
            download_request(bad_dir.clone(), dummy_media(None, "bad_stream.bin")),
            eng_bad.cancel_token(),
        )
        .await
        .expect_err("stream download must reject wrong chunk.offset");
    assert!(
        matches!(stream_err, EngineError::Protocol(_)),
        "got {stream_err:?}"
    );

    // Serve range reader must also fail closed when chunk.offset != req_off (even when
    // chunk.offset < cur && chunk_end > cur would otherwise cover the requested byte).
    let (tmp_srv, eng_srv) =
        setup_fault_engine(ChunkFaultMode::WrongOffset { wrong_offset: 0 }).await;
    let serve_entry = crate::common::serve_entry(90, 1, dummy_media(Some(16_384), "bad_serve.bin"));
    let reader = eng_srv.open_serve_reader_with_options(serve_entry, None);
    let serve_err = reader
        .read_range(4096, 4096, &eng_srv.cancel_token())
        .await
        .expect_err("serve reader must reject mismatched chunk.offset");
    assert!(
        matches!(serve_err, EngineError::Protocol(_)),
        "got {serve_err:?}"
    );
    eng_srv.shutdown().await.expect("shutdown");
    drop(tmp_srv);

    eng_bad.shutdown().await.expect("shutdown");

    let (tmp, engine) = setup_fault_engine(ChunkFaultMode::WrongEmptyOffset).await;
    let out = tmp.path().join("out");
    let err = engine
        .run_download(
            download_request(out.clone(), dummy_media(None, "empty.bin")),
            engine.cancel_token(),
        )
        .await
        .expect_err("a misplaced empty chunk is not EOF");
    assert!(matches!(err, EngineError::Protocol(_)));
    assert!(!out.join("empty.bin").exists());
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn premature_eof_and_short_master_chunks_are_integrity_errors() {
    // An empty chunk before the known end of the file.
    let (tmp_empty, eng_empty) = setup_fault_engine(ChunkFaultMode::Empty).await;
    let err = eng_empty
        .run_download(
            download_request(
                tmp_empty.path().join("out"),
                dummy_media(Some(8_192), "empty.bin"),
            ),
            eng_empty.cancel_token(),
        )
        .await
        .expect_err("premature EOF must fail the download");
    assert!(
        matches!(err, EngineError::Integrity(ref msg) if msg.contains("unexpected empty chunk")),
        "got {err:?}"
    );
    eng_empty.shutdown().await.expect("shutdown");

    // A short, unaligned chunk is retried on the master DC; a short answer there fails.
    let (tmp_short, eng_short) = setup_fault_engine(ChunkFaultMode::Short { max_len: 1_000 }).await;
    let err = eng_short
        .run_download(
            download_request(
                tmp_short.path().join("out"),
                dummy_media(Some(8_192), "short.bin"),
            ),
            eng_short.cancel_token(),
        )
        .await
        .expect_err("short master DC chunk must fail the download");
    assert!(
        matches!(err, EngineError::Integrity(ref msg) if msg.contains("master DC returned short chunk")),
        "got {err:?}"
    );
    eng_short.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn concurrent_active_destination_guard_and_case_folded_batch_collision() {
    let reached = Arc::new(Notify::new());
    let barrier = Arc::new(Barrier::new(2));
    let payload = MockTelegramCluster::deterministic_bytes(8_192, 0x3F);

    let (tmp, engine) = setup_fault_engine(ChunkFaultMode::BarrierHold {
        reached: Arc::clone(&reached),
        barrier: Arc::clone(&barrier),
        bytes: payload.clone(),
    })
    .await;
    let out_dir = tmp.path().join("active_guard");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let req1 = KernelDownloadRequest {
        create_base_dir: false,
        ..download_request(
            out_dir.clone(),
            dummy_media(Some(payload.len() as u64), "same.bin"),
        )
    };
    let req2 = req1.clone();
    let eng1 = engine.clone();
    let first_handle =
        tokio::spawn(async move { eng1.run_download(req1, eng1.cancel_token()).await });

    // Task 1 is inside get_file_chunk, holding its ActiveDestGuard.
    tokio::time::timeout(Duration::from_secs(10), reached.notified())
        .await
        .expect("the first download reaches get_file_chunk");

    let dup_err = engine
        .run_download(req2, engine.cancel_token())
        .await
        .expect_err("concurrent download to same destination must be rejected");
    assert!(
        matches!(dup_err, EngineError::InvalidInput(ref msg) if msg.contains("active download")),
        "got {dup_err:?}"
    );

    // Release barrier so first download finishes cleanly.
    barrier.wait().await;
    let res1 = first_handle
        .await
        .expect("join first")
        .expect("first download succeeds");
    assert_eq!(res1.total_bytes, payload.len() as u64);

    engine.shutdown().await.expect("shutdown");

    #[cfg(any(target_os = "macos", windows))]
    {
        use crate::common::setup_engine;
        use tdl_engine::DownloadOptions;
        use tdl_testkit::{MockChannelSpec, MockMessageSpec};

        let cluster = MockTelegramCluster::start().await;

        cluster
            .seed_channel(MockChannelSpec::broadcast(
                2001,
                200_111,
                "Case DL",
                Some("casedl2001"),
            ))
            .await;
        cluster.seed_file(9501, payload.clone()).await;
        cluster.seed_file(9502, payload.clone()).await;
        cluster
            .seed_message(MockMessageSpec::new(2001, 71, "upper").with_file(9501, "Report.bin"))
            .await;
        cluster
            .seed_message(MockMessageSpec::new(2001, 72, "lower").with_file(9502, "report.bin"))
            .await;

        let (tmp_ci, eng_ci, back_ci) = setup_engine(&cluster, AppConfig::default()).await;
        let summary = eng_ci
            .submit_download(
                DownloadOptions {
                    sources: vec![
                        "https://t.me/c/2001/71".into(),
                        "https://t.me/c/2001/72".into(),
                    ],
                    dir: tmp_ci.path().join("case_out"),
                    template: "{{ .FileName }}".into(),
                    ..DownloadOptions::default()
                },
                eng_ci.cancel_token(),
            )
            .await
            .expect("submit_download case collision");
        assert_eq!(summary.completed.len(), 1);
        assert_eq!(summary.failed.len(), 1);
        assert!(
            summary.failed[0]
                .1
                .to_string()
                .contains("duplicate destination")
        );

        eng_ci.shutdown().await.expect("shutdown");
        back_ci.shutdown().await;
    }
}

mod migration;
mod refresh;
mod stream_races;
