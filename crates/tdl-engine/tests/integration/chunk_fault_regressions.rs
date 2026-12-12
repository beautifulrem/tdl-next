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
    ServeMediaEntry,
};
use tdl_protocol::{
    DownloadChunk, FileLocation, LaneLease, MediaSummary, ProtocolError, TakeoutSessionId,
};
use tdl_testkit::{InMemBackend, InMemHooks, MockTelegramCluster};
use tempfile::tempdir;
use tokio::sync::{Barrier, Notify};

use crate::common::{download_request, open_engine};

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
                let start = (offset as usize).min(real_bytes.len());
                let end = (start + limit as usize).min(real_bytes.len());
                let mut out = real_bytes[start..end].to_vec();
                if out.len() < *pad_to {
                    out.resize(*pad_to, 0xEE);
                }
                Ok(DownloadChunk {
                    offset,
                    bytes: out,
                    mtime: 0,
                })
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
                let start = (offset as usize).min(bytes.len());
                let end = (start + limit as usize).min(bytes.len());
                Ok(DownloadChunk {
                    offset,
                    bytes: bytes[start..end].to_vec(),
                    mtime: 0,
                })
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
        let start = offset as usize;
        let len = if self.short_first && offset == 0 {
            131_072
        } else {
            limit as usize
        };
        let end = (start + len).min(self.payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.payload[start..end].to_vec(),
            mtime: 0,
        }))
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
    let serve_entry = tdl_engine::ServeMediaEntry {
        dialog_id: 90,
        message_id: 1,
        file_name: "bad_serve.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        total_size: 16_384,
        mtime: None,
        media: dummy_media(Some(16_384), "bad_serve.bin"),
    };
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

/// Redirects the first request on DC 1 to DC 4 with `FILE_MIGRATE_4`, then serves `bytes` from
/// DC 4 once `release` is notified.
struct MigrateOnceHook {
    bytes: Vec<u8>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl InMemHooks for MigrateOnceHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        if location.dc_id() != 4 {
            return Some(Err(ProtocolError::FileMigrate { dc_id: 4 }));
        }
        self.release.notified().await;
        self.release.notify_one();
        let start = (offset as usize).min(self.bytes.len());
        let end = (start + limit as usize).min(self.bytes.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.bytes[start..end].to_vec(),
            mtime: 0,
        }))
    }
}

#[tokio::test]
async fn file_migrate_persists_the_new_dc_without_touching_the_state() {
    let payload = MockTelegramCluster::deterministic_bytes(8_192, 0x2D);
    let release = Arc::new(tokio::sync::Notify::new());
    let (tmp, engine) = setup_hooked_engine(MigrateOnceHook {
        bytes: payload.clone(),
        release: Arc::clone(&release),
    })
    .await;
    let task_id = tdl_core::TransferId::new();
    let req = KernelDownloadRequest {
        task_id: Some(task_id),
        ..download_request(
            tmp.path().join("out"),
            dummy_media(Some(payload.len() as u64), "migrated.bin"),
        )
    };
    let eng = engine.clone();
    let download = tokio::spawn(async move { eng.run_download(req, eng.cancel_token()).await });

    // The worker is parked on DC 4, after persisting the migration.
    let migrated = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(Some(task)) = engine.get_task(task_id).await
                && task.media.as_ref().is_some_and(|m| m.location.dc_id() == 4)
            {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the migrated location is persisted");
    assert_eq!(migrated.state, TransferState::Running);
    assert_eq!(migrated.attempt, 1);
    assert_eq!(
        migrated.media.as_ref().and_then(|m| m.size),
        Some(payload.len() as u64)
    );

    release.notify_one();
    let res = download
        .await
        .expect("join")
        .expect("download completes on DC 4");
    assert_eq!(
        Sha256::digest(std::fs::read(&res.destination).expect("read")),
        Sha256::digest(&payload)
    );
    let done = engine.get_task(task_id).await.expect("get").expect("task");
    assert_eq!(done.state, TransferState::Completed);
    assert_eq!(done.media.as_ref().map(|m| m.location.dc_id()), Some(4));

    engine.shutdown().await.expect("shutdown");
}

/// Awaits `op` on the runtime, canceling `cancel` and failing if it has not finished in time.
async fn finish_or_cancel<T: Send + 'static>(
    what: &str,
    cancel: &CancelToken,
    op: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    let handle = tokio::spawn(op);
    match tokio::time::timeout(Duration::from_secs(10), handle).await {
        Ok(joined) => joined.expect("join"),
        Err(_) => {
            cancel.cancel();
            panic!("{what} kept following FILE_MIGRATE instead of failing");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn endless_file_migrate_fails_instead_of_looping() {
    let (tmp, engine) = setup_fault_engine(ChunkFaultMode::Migrate { dc_id: 1 }).await;
    let out_dir = tmp.path().join("out");

    for (name, size) in [("known.bin", Some(8_192)), ("stream.bin", None)] {
        let cancel = engine.cancel_token();
        let eng = engine.clone();
        let req = download_request(out_dir.clone(), dummy_media(size, name));
        let op_cancel = cancel.clone();
        let res = finish_or_cancel(name, &cancel, async move {
            eng.run_download(req, op_cancel).await
        })
        .await;
        assert!(
            matches!(res, Err(EngineError::Protocol(ref msg)) if msg.contains("FILE_MIGRATE")),
            "{name}: got {res:?}"
        );
    }

    let entry = ServeMediaEntry {
        dialog_id: 2001,
        message_id: 1,
        file_name: "serve.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: 8_192,
        mtime: None,
        media: dummy_media(Some(8_192), "serve.bin"),
    };
    let reader = engine.open_serve_reader_with_options(entry, None);
    let cancel = engine.cancel_token();
    let op_cancel = cancel.clone();
    let res = finish_or_cancel("serve reader", &cancel, async move {
        reader.read_range(0, 4_096, &op_cancel).await
    })
    .await;
    assert!(
        matches!(res, Err(EngineError::Protocol(ref msg)) if msg.contains("FILE_MIGRATE")),
        "serve: got {res:?}"
    );

    engine.shutdown().await.expect("shutdown");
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
            .seed_channel(MockChannelSpec {
                id: 2001,
                access_hash: 200_111,
                title: "Case DL".into(),
                username: Some("casedl2001".into()),
                broadcast: true,
                megagroup: false,
                forum: false,
                noforwards: false,
                photo_id: None,
            })
            .await;
        cluster.seed_file(9501, payload.clone()).await;
        cluster.seed_file(9502, payload.clone()).await;
        cluster
            .seed_message(MockMessageSpec {
                id: 71,
                peer_id: 2001,
                grouped_id: None,
                text: "upper".into(),
                file_id: 9501,
                file_name: "Report.bin".into(),
                dc_id: 1,
            })
            .await;
        cluster
            .seed_message(MockMessageSpec {
                id: 72,
                peer_id: 2001,
                grouped_id: None,
                text: "lower".into(),
                file_id: 9502,
                file_name: "report.bin".into(),
                dc_id: 1,
            })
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
        assert!(summary.failed[0].1.contains("duplicate destination"));

        eng_ci.shutdown().await.expect("shutdown");
        back_ci.shutdown().await;
    }
}

/// Expires the file reference of the first chunk request, then makes the next `floods`
/// reference refreshes fail with `FLOOD_WAIT_0`.
struct RefreshFloodHook {
    payload: Vec<u8>,
    reported_size: u64,
    expired_once: AtomicBool,
    floods: AtomicU32,
    refreshes: AtomicU32,
}

#[async_trait]
impl InMemHooks for RefreshFloodHook {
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
        if !self.expired_once.swap(true, Ordering::AcqRel) {
            return Some(Err(ProtocolError::FileReferenceExpired));
        }
        let start = (offset as usize).min(self.payload.len());
        let end = (start + limit as usize).min(self.payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.payload[start..end].to_vec(),
            mtime: 0,
        }))
    }

    async fn on_refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Option<Result<Vec<MediaSummary>, ProtocolError>> {
        self.refreshes.fetch_add(1, Ordering::AcqRel);
        if self
            .floods
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
        {
            return Some(Err(ProtocolError::FloodWait {
                seconds: 0,
                premium: false,
            }));
        }
        let media = dummy_media(Some(self.reported_size), "serve.bin");
        Some(Ok(vec![MediaSummary {
            file_name: media.file_name,
            mime_type: media.mime_type,
            size: media.size,
            location: media.location,
            origin: origin.clone(),
            video_meta: None,
            audio_meta: None,
        }]))
    }
}

/// Reads all of `payload` through a serve reader whose first file-reference refreshes hit
/// `floods` flood waits, returning the result and the number of refresh calls.
async fn serve_read_through_refresh_floods(
    payload: &[u8],
    floods: u32,
) -> (Result<bytes::Bytes, EngineError>, u32) {
    let hook = Arc::new(RefreshFloodHook {
        payload: payload.to_vec(),
        reported_size: payload.len() as u64,
        expired_once: AtomicBool::new(false),
        floods: AtomicU32::new(floods),
        refreshes: AtomicU32::new(0),
    });
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    };
    let backend = Arc::new(InMemBackend::with_hooks(1, hook.clone()));
    let engine = open_engine(
        &data_dir,
        EngineConfig::from_app_config(app).expect("engine cfg"),
        &backend,
    )
    .await;

    let entry = ServeMediaEntry {
        dialog_id: 2001,
        message_id: 1,
        file_name: "serve.bin".into(),
        mime_type: "application/octet-stream".into(),
        total_size: payload.len() as u64,
        mtime: None,
        media: dummy_media(Some(payload.len() as u64), "serve.bin"),
    };
    let reader = engine.open_serve_reader_with_options(entry, None);
    let res = reader
        .read_range(0, payload.len(), &engine.cancel_token())
        .await;
    engine.shutdown().await.expect("shutdown");
    (res, hook.refreshes.load(Ordering::Acquire))
}

#[tokio::test]
async fn serve_reader_waits_out_refresh_flood_waits_within_its_budget() {
    let payload = MockTelegramCluster::deterministic_bytes(8_192, 0x6B);
    // Each flood wait lasts at least a second, so both readers run at once.
    let ((waited, waited_refreshes), (capped, capped_refreshes)) = tokio::join!(
        serve_read_through_refresh_floods(&payload, 1),
        serve_read_through_refresh_floods(&payload, 6),
    );
    assert_eq!(waited.expect("read after a refresh flood wait"), payload);
    assert_eq!(waited_refreshes, 2);
    assert!(
        matches!(
            capped,
            Err(EngineError::RateLimited {
                seconds: 0,
                premium: false
            })
        ),
        "got {capped:?}"
    );
    assert_eq!(capped_refreshes, 6);
}

struct SameSizePayloadSwapHook {
    old_payload: Vec<u8>,
    new_payload: Vec<u8>,
    expired_once: AtomicBool,
}

#[async_trait]
impl InMemHooks for SameSizePayloadSwapHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        let is_old = matches!(location, FileLocation::PeerPhoto { photo_id: 1001, .. });
        if is_old && offset == 4096 && !self.expired_once.swap(true, Ordering::AcqRel) {
            // Give offset 0 time to commit the old payload's mtime before triggering refresh.
            tokio::time::sleep(Duration::from_millis(25)).await;
            return Some(Err(ProtocolError::FileReferenceExpired));
        }
        if is_old && offset >= 8192 {
            // Simulate an in-flight old-payload chunk arriving after the refresh reset completes.
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        let (src, mtime) = if is_old {
            (&self.old_payload, 1_700_000_111)
        } else {
            (&self.new_payload, 1_700_000_222)
        };
        let start = (offset as usize).min(src.len());
        let end = (start + limit as usize).min(src.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: src[start..end].to_vec(),
            mtime,
        }))
    }

    async fn on_refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Option<Result<Vec<MediaSummary>, ProtocolError>> {
        let peer = tdl_core::PeerRefData {
            id: 42,
            kind: tdl_core::PeerIdKind::User,
            access_hash: Some(99),
        };
        Some(Ok(vec![MediaSummary {
            file_name: Some("swap.bin".into()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(self.new_payload.len() as u64),
            location: FileLocation::PeerPhoto {
                peer,
                photo_id: 2002,
                big: true,
                dc_id: 1,
            },
            origin: origin.clone(),
            video_meta: None,
            audio_meta: None,
        }]))
    }
}

#[tokio::test]
async fn same_size_payload_change_refresh_replaces_all_chunks_cleanly() {
    check_payload_swap(Some(16_384)).await;
}

#[tokio::test]
async fn stream_reset_reports_refreshed_size() {
    check_payload_swap(None).await;
}

async fn check_payload_swap(initial_size: Option<u64>) {
    let old_payload = vec![0xAAu8; 16_384];
    let new_payload = vec![0x55u8; 16_384];
    let hook = Arc::new(SameSizePayloadSwapHook {
        old_payload,
        new_payload: new_payload.clone(),
        expired_once: AtomicBool::new(false),
    });
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        threads: 4,
        part_size: 4096,
        ..AppConfig::default()
    };
    let mut engine_cfg = EngineConfig::from_app_config(app).expect("cfg");
    engine_cfg.adaptive.enabled = false;
    engine_cfg.disk.progress_emit_interval = Duration::ZERO;
    let backend = Arc::new(InMemBackend::with_hooks(1, hook));
    let engine = open_engine(&data_dir, engine_cfg, &backend).await;

    let peer = tdl_core::PeerRefData {
        id: 42,
        kind: tdl_core::PeerIdKind::User,
        access_hash: Some(99),
    };
    let mut media = dummy_media(initial_size, "swap.bin");
    media.location = FileLocation::PeerPhoto {
        peer,
        photo_id: 1001,
        big: true,
        dc_id: 1,
    };
    let mut events = engine.subscribe();
    let res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media,
                base_dir: tmp.path().to_path_buf(),
                relative_path: std::path::PathBuf::from("swap.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: false,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("same-size payload swap download");
    assert_eq!(std::fs::read(&res.destination).expect("read"), new_payload);
    assert_eq!(res.resumed_bytes, 0);
    assert_eq!(
        res.mtime,
        Some(1_700_000_222),
        "payload swap must replace stale old-payload mtime"
    );
    let disk_mtime = std::fs::metadata(&res.destination)
        .expect("stat")
        .modified()
        .expect("modified")
        .duration_since(std::time::UNIX_EPOCH)
        .expect("unix epoch")
        .as_secs();
    assert_eq!(disk_mtime, 1_700_000_222);
    let mut reset = false;
    let mut post_reset: Vec<(u64, u64)> = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let EngineEvent::TransferProgress(p) = event
            && p.task_id == res.task_id
            && p.state == TransferState::Running
        {
            if p.bytes_done == 0 && p.total_bytes == 16_384 {
                reset = true;
                continue;
            }
            if reset {
                post_reset.push((p.bytes_done, p.chunks_done));
            }
        }
    }
    assert!(reset, "missing reset progress with replacement size");
    if initial_size.is_some() {
        // Within one epoch, committed counters must be nondecreasing and consistent —
        // an emit interleaved before a sibling's bitmap mark would break both.
        let mut prev = 0;
        for (bytes, chunks) in &post_reset {
            assert!(
                *bytes >= prev,
                "progress moved backwards after reset: {post_reset:?}"
            );
            assert_eq!(
                *bytes,
                chunks * 4096,
                "bytes/chunks mismatch in {bytes}/{chunks}: {post_reset:?}"
            );
            prev = *bytes;
        }
        assert!(
            post_reset.iter().filter(|(b, _)| *b > 0).count() >= 2,
            "expected >=2 committed samples after reset: {post_reset:?}"
        );
    }
    engine.shutdown().await.expect("shutdown");
}

struct UnknownSizeSwapHook {
    old_payload: Vec<u8>,
    new_payload: Vec<u8>,
    expired_once: AtomicBool,
}

#[async_trait]
impl InMemHooks for UnknownSizeSwapHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        let is_old = matches!(location, FileLocation::PeerPhoto { photo_id: 3001, .. });
        if is_old && offset == 4096 && !self.expired_once.swap(true, Ordering::AcqRel) {
            return Some(Err(ProtocolError::FileReferenceExpired));
        }
        let src = if is_old {
            &self.old_payload
        } else {
            &self.new_payload
        };
        let start = (offset as usize).min(src.len());
        let end = (start + limit as usize).min(src.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: src[start..end].to_vec(),
            mtime: if is_old { 1_700_000_333 } else { 1_700_000_444 },
        }))
    }

    async fn on_refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Option<Result<Vec<MediaSummary>, ProtocolError>> {
        let peer = tdl_core::PeerRefData {
            id: 42,
            kind: tdl_core::PeerIdKind::User,
            access_hash: Some(99),
        };
        Some(Ok(vec![MediaSummary {
            file_name: Some("avatar.jpg".into()),
            mime_type: Some("image/jpeg".into()),
            size: None,
            location: FileLocation::PeerPhoto {
                peer,
                photo_id: 3002,
                big: true,
                dc_id: 1,
            },
            origin: origin.clone(),
            video_meta: None,
            audio_meta: None,
        }]))
    }
}

#[tokio::test]
async fn known_size_payload_swap_with_unknown_replacement_size_switches_to_stream() {
    for (label, new_len) in [("larger", 28_000usize), ("smaller", 6_000usize)] {
        let old_payload = vec![0xAAu8; 16_384];
        let new_payload: Vec<u8> = (0..new_len).map(|i| (i % 251) as u8).collect();
        let hook = Arc::new(UnknownSizeSwapHook {
            old_payload: old_payload.clone(),
            new_payload: new_payload.clone(),
            expired_once: AtomicBool::new(false),
        });
        let tmp = tempdir().expect("tempdir");
        let data_dir = tmp.path().join("state");
        let app = AppConfig {
            data_dir: data_dir.clone(),
            threads: 4,
            part_size: 4096,
            ..AppConfig::default()
        };
        let backend = Arc::new(InMemBackend::with_hooks(1, hook));
        let engine = open_engine(
            &data_dir,
            EngineConfig::from_app_config(app).expect("cfg"),
            &backend,
        )
        .await;

        let peer = tdl_core::PeerRefData {
            id: 42,
            kind: tdl_core::PeerIdKind::User,
            access_hash: Some(99),
        };
        let mut media = dummy_media(Some(old_payload.len() as u64), "avatar.jpg");
        media.location = FileLocation::PeerPhoto {
            peer,
            photo_id: 3001,
            big: true,
            dc_id: 1,
        };
        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: Namespace::default(),
                    media,
                    base_dir: tmp.path().to_path_buf(),
                    relative_path: std::path::PathBuf::from(format!("avatar_{label}.jpg")),
                    create_base_dir: true,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: false,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("unknown-size replacement download must succeed");
        assert_eq!(
            std::fs::read(&res.destination).expect("read"),
            new_payload,
            "case={label} must download exact replacement bytes"
        );
        assert_eq!(res.total_bytes, new_len as u64);
        assert_eq!(res.resumed_bytes, 0);
        assert_eq!(res.mtime, Some(1_700_000_444));
        engine.shutdown().await.expect("shutdown");
    }
}

struct SwitchToStreamRaceHook {
    new_payload: Vec<u8>,
    all_workers_entered: Arc<tokio::sync::Barrier>,
    waiting_rate_limit_rx: tokio::sync::watch::Receiver<bool>,
    switch_committed_rx: tokio::sync::watch::Receiver<bool>,
    expired_once: AtomicBool,
}

#[async_trait]
impl InMemHooks for SwitchToStreamRaceHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        let is_old = matches!(location, FileLocation::PeerPhoto { photo_id: 3001, .. });
        if is_old {
            return match offset {
                // Chunk 0 settles the initial probe so remaining workers spawn concurrently.
                0 => Some(Ok(DownloadChunk {
                    offset: 0,
                    bytes: vec![0xAAu8; limit as usize],
                    mtime: 1_700_000_333,
                })),
                4096 => {
                    self.all_workers_entered.wait().await;
                    Some(Err(ProtocolError::FloodWait {
                        seconds: 60,
                        premium: false,
                    }))
                }
                8192 => {
                    self.all_workers_entered.wait().await;
                    let mut rx = self.waiting_rate_limit_rx.clone();
                    let _ = rx.wait_for(|&seen| seen).await;
                    if !self.expired_once.swap(true, Ordering::AcqRel) {
                        Some(Err(ProtocolError::FileReferenceExpired))
                    } else {
                        Some(Err(ProtocolError::NotFound("stale old chunk".into())))
                    }
                }
                12288 => {
                    self.all_workers_entered.wait().await;
                    let mut rx = self.switch_committed_rx.clone();
                    let _ = rx.wait_for(|&committed| committed).await;
                    Some(Err(ProtocolError::NotFound(
                        "obsolete pre-swap worker error".into(),
                    )))
                }
                _ => {
                    self.all_workers_entered.wait().await;
                    let mut rx = self.waiting_rate_limit_rx.clone();
                    let _ = rx.wait_for(|&seen| seen).await;
                    Some(Err(ProtocolError::FileMigrate { dc_id: 2 }))
                }
            };
        }
        let start = (offset as usize).min(self.new_payload.len());
        let end = (start + limit as usize).min(self.new_payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.new_payload[start..end].to_vec(),
            mtime: 1_700_000_555,
        }))
    }

    async fn on_refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Option<Result<Vec<MediaSummary>, ProtocolError>> {
        let peer = tdl_core::PeerRefData {
            id: 42,
            kind: tdl_core::PeerIdKind::User,
            access_hash: Some(99),
        };
        Some(Ok(vec![MediaSummary {
            file_name: Some("avatar.jpg".into()),
            mime_type: Some("image/jpeg".into()),
            size: None,
            location: FileLocation::PeerPhoto {
                peer,
                photo_id: 3002,
                big: true,
                dc_id: 1,
            },
            origin: origin.clone(),
            video_meta: None,
            audio_meta: None,
        }]))
    }
}

struct FloodProgressHook {
    payload: Vec<u8>,
    both_started: Arc<Barrier>,
    waiting: Arc<Notify>,
    flooded: AtomicBool,
    tail_started: AtomicBool,
}

#[async_trait]
impl InMemHooks for FloodProgressHook {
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
        if offset == 4096 && !self.flooded.load(Ordering::Acquire) {
            tokio::time::timeout(Duration::from_secs(2), self.both_started.wait())
                .await
                .expect("both chunk workers must start");
        }
        if offset == 8192 && !self.tail_started.swap(true, Ordering::AcqRel) {
            tokio::time::timeout(Duration::from_secs(2), self.both_started.wait())
                .await
                .expect("both chunk workers must start");
            tokio::time::timeout(Duration::from_secs(2), self.waiting.notified())
                .await
                .expect("flood wait transition must be emitted");
        }
        if offset == 4096 && !self.flooded.swap(true, Ordering::AcqRel) {
            return Some(Err(ProtocolError::FloodWait {
                seconds: 1,
                premium: false,
            }));
        }
        let start = (offset as usize).min(self.payload.len());
        let end = (start + limit as usize).min(self.payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.payload[start..end].to_vec(),
            mtime: 1_700_000_000,
        }))
    }
}

#[tokio::test]
async fn chunk_success_during_flood_wait_keeps_waiting_rate_limit_progress() {
    let payload: Vec<u8> = (0..12_288usize).map(|i| ((i * 7) % 251) as u8).collect();
    let both_started = Arc::new(Barrier::new(2));
    let waiting = Arc::new(Notify::new());
    let hook = Arc::new(FloodProgressHook {
        payload: payload.clone(),
        both_started: Arc::clone(&both_started),
        waiting: Arc::clone(&waiting),
        flooded: AtomicBool::new(false),
        tail_started: AtomicBool::new(false),
    });

    let tmp = tempdir().expect("tempdir");
    let app = AppConfig {
        data_dir: tmp.path().join("state"),
        threads: 2,
        part_size: 4096,
        ..AppConfig::default()
    };
    let mut engine_cfg = EngineConfig::from_app_config(app).expect("cfg");
    engine_cfg.adaptive.enabled = false;
    engine_cfg.disk.progress_emit_interval = Duration::ZERO;
    let backend = Arc::new(InMemBackend::with_hooks(1, hook));
    let engine = open_engine(tmp.path(), engine_cfg, &backend).await;
    let mut events = engine.subscribe();
    let waiting_progress = Arc::new(AtomicBool::new(false));
    let running_after_waiting = Arc::new(AtomicBool::new(false));
    let watcher = {
        let waiting = Arc::clone(&waiting);
        let waiting_progress = Arc::clone(&waiting_progress);
        let running_after_waiting = Arc::clone(&running_after_waiting);
        tokio::spawn(async move {
            let mut is_waiting = false;
            while let Ok(event) = events.recv().await {
                match event {
                    tdl_engine::EngineEvent::TaskStateChanged {
                        to: TransferState::WaitingRateLimit,
                        ..
                    } => {
                        is_waiting = true;
                        waiting.notify_one();
                    }
                    tdl_engine::EngineEvent::TransferProgress(snapshot) if is_waiting => {
                        if snapshot.state == TransferState::WaitingRateLimit {
                            waiting_progress.store(true, Ordering::Release);
                        } else if snapshot.state == TransferState::Running {
                            running_after_waiting.store(true, Ordering::Release);
                        }
                    }
                    tdl_engine::EngineEvent::TaskStateChanged {
                        to: TransferState::Running,
                        ..
                    } => is_waiting = false,
                    _ => {}
                }
            }
        })
    };

    let result = tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_download(
            download_request(
                tmp.path().to_path_buf(),
                dummy_media(Some(12_288), "flood.bin"),
            ),
            engine.cancel_token(),
        ),
    )
    .await
    .expect("download must finish after flood wait")
    .expect("download");
    tokio::time::timeout(Duration::from_secs(2), async {
        while !waiting_progress.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("successful chunk during flood wait must emit WaitingRateLimit progress");
    assert!(
        !running_after_waiting.load(Ordering::Acquire),
        "chunk success must not overwrite WaitingRateLimit with Running"
    );
    assert_eq!(std::fs::read(&result.destination).expect("read"), payload);
    watcher.abort();
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn switch_to_stream_reconciles_waiting_rate_limit_and_survives_pre_swap_races() {
    let new_payload: Vec<u8> = (0..10_000usize).map(|i| ((i * 7) % 251) as u8).collect();
    let (waiting_rate_limit_tx, waiting_rate_limit_rx) = tokio::sync::watch::channel(false);
    let (switch_committed_tx, switch_committed_rx) = tokio::sync::watch::channel(false);
    let hook = Arc::new(SwitchToStreamRaceHook {
        new_payload: new_payload.clone(),
        all_workers_entered: Arc::new(tokio::sync::Barrier::new(4)),
        waiting_rate_limit_rx,
        switch_committed_rx,
        expired_once: AtomicBool::new(false),
    });

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        threads: 4,
        part_size: 4096,
        ..AppConfig::default()
    };
    let mut engine_cfg = EngineConfig::from_app_config(app).expect("cfg");
    engine_cfg.adaptive.enabled = false;
    let backend = Arc::new(InMemBackend::with_hooks(1, hook));
    let engine = open_engine(&data_dir, engine_cfg, &backend).await;

    let mut events = engine.subscribe();
    let watcher = tokio::spawn(async move {
        while let Ok(evt) = events.recv().await {
            match evt {
                tdl_engine::EngineEvent::TaskStateChanged {
                    to: TransferState::WaitingRateLimit,
                    ..
                } => {
                    let _ = waiting_rate_limit_tx.send(true);
                }
                tdl_engine::EngineEvent::LogNotice { message, .. }
                    if message.contains("switching to streaming download") =>
                {
                    let _ = switch_committed_tx.send(true);
                    break;
                }
                _ => {}
            }
        }
    });

    let peer = tdl_core::PeerRefData {
        id: 42,
        kind: tdl_core::PeerIdKind::User,
        access_hash: Some(99),
    };
    let mut media = dummy_media(Some(20_480), "avatar.jpg");
    media.location = FileLocation::PeerPhoto {
        peer,
        photo_id: 3001,
        big: true,
        dc_id: 2,
    };
    let res = tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media,
                base_dir: tmp.path().to_path_buf(),
                relative_path: std::path::PathBuf::from("avatar_race.jpg"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: false,
                takeout: None,
            },
            engine.cancel_token(),
        ),
    )
    .await
    .expect("SwitchToStream handoff must not stall on aborted FloodWait worker")
    .expect("SwitchToStream handoff must reconcile WaitingRateLimit and survive pre-swap errors");

    watcher.abort();
    assert_eq!(std::fs::read(&res.destination).expect("read"), new_payload);
    assert_eq!(res.total_bytes, new_payload.len() as u64);
    assert_eq!(res.mtime, Some(1_700_000_555));
    engine.shutdown().await.expect("shutdown");
}

struct KnownSwapEpochRaceHook {
    new_payload: Vec<u8>,
    all_workers_entered: Arc<tokio::sync::Barrier>,
    waiting_rate_limit_rx: tokio::sync::watch::Receiver<bool>,
    refresh_done_rx: tokio::sync::watch::Receiver<bool>,
    expired_once: AtomicBool,
}

#[async_trait]
impl InMemHooks for KnownSwapEpochRaceHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        let is_old = matches!(location, FileLocation::PeerPhoto { photo_id: 3101, .. });
        if is_old {
            return match offset {
                0 => Some(Ok(DownloadChunk {
                    offset: 0,
                    bytes: vec![0xBBu8; limit as usize],
                    mtime: 1_700_000_111,
                })),
                4096 => {
                    self.all_workers_entered.wait().await;
                    Some(Err(ProtocolError::FloodWait {
                        seconds: 60,
                        premium: false,
                    }))
                }
                8192 => {
                    self.all_workers_entered.wait().await;
                    let mut rx = self.waiting_rate_limit_rx.clone();
                    let _ = rx.wait_for(|&seen| seen).await;
                    if !self.expired_once.swap(true, Ordering::AcqRel) {
                        Some(Err(ProtocolError::FileReferenceExpired))
                    } else {
                        Some(Err(ProtocolError::NotFound("stale old chunk".into())))
                    }
                }
                _ => {
                    self.all_workers_entered.wait().await;
                    let mut rx = self.refresh_done_rx.clone();
                    let _ = rx.wait_for(|&done| done).await;
                    Some(Err(ProtocolError::NotFound(
                        "obsolete pre-swap known-size worker error".into(),
                    )))
                }
            };
        }
        let start = (offset as usize).min(self.new_payload.len());
        let end = (start + limit as usize).min(self.new_payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.new_payload[start..end].to_vec(),
            mtime: 1_700_000_666,
        }))
    }

    async fn on_refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Option<Result<Vec<MediaSummary>, ProtocolError>> {
        let peer = tdl_core::PeerRefData {
            id: 42,
            kind: tdl_core::PeerIdKind::User,
            access_hash: Some(99),
        };
        Some(Ok(vec![MediaSummary {
            file_name: Some("avatar.jpg".into()),
            mime_type: Some("image/jpeg".into()),
            size: Some(self.new_payload.len() as u64),
            location: FileLocation::PeerPhoto {
                peer,
                photo_id: 3102,
                big: true,
                dc_id: 1,
            },
            origin: origin.clone(),
            video_meta: None,
            audio_meta: None,
        }]))
    }
}

#[tokio::test]
async fn known_size_payload_swap_cancels_obsolete_flood_workers_and_ignores_pre_swap_errors() {
    let new_payload: Vec<u8> = (0..8_192usize).map(|i| ((i * 11) % 251) as u8).collect();
    let (waiting_rate_limit_tx, waiting_rate_limit_rx) = tokio::sync::watch::channel(false);
    let (refresh_done_tx, refresh_done_rx) = tokio::sync::watch::channel(false);
    let hook = Arc::new(KnownSwapEpochRaceHook {
        new_payload: new_payload.clone(),
        all_workers_entered: Arc::new(tokio::sync::Barrier::new(3)),
        waiting_rate_limit_rx,
        refresh_done_rx,
        expired_once: AtomicBool::new(false),
    });

    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        threads: 3,
        part_size: 4096,
        ..AppConfig::default()
    };
    let mut engine_cfg = EngineConfig::from_app_config(app).expect("cfg");
    engine_cfg.adaptive.enabled = false;
    let backend = Arc::new(InMemBackend::with_hooks(1, hook));
    let engine = open_engine(&data_dir, engine_cfg, &backend).await;

    let mut events = engine.subscribe();
    let watcher = tokio::spawn(async move {
        while let Ok(evt) = events.recv().await {
            match evt {
                tdl_engine::EngineEvent::TaskStateChanged {
                    to: TransferState::WaitingRateLimit,
                    ..
                } => {
                    let _ = waiting_rate_limit_tx.send(true);
                }
                tdl_engine::EngineEvent::LogNotice { message, .. }
                    if message == "refreshed expired file reference" =>
                {
                    let _ = refresh_done_tx.send(true);
                    break;
                }
                _ => {}
            }
        }
    });

    let peer = tdl_core::PeerRefData {
        id: 42,
        kind: tdl_core::PeerIdKind::User,
        access_hash: Some(99),
    };
    let mut media = dummy_media(Some(16_384), "avatar.jpg");
    media.location = FileLocation::PeerPhoto {
        peer,
        photo_id: 3101,
        big: true,
        dc_id: 2,
    };
    let res = tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media,
                base_dir: tmp.path().to_path_buf(),
                relative_path: std::path::PathBuf::from("avatar_known_swap.jpg"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: false,
                takeout: None,
            },
            engine.cancel_token(),
        ),
    )
    .await
    .expect("known-size payload swap must cancel obsolete FloodWait workers promptly")
    .expect("known-size payload swap must survive obsolete pre-swap errors");

    watcher.abort();
    assert_eq!(std::fs::read(&res.destination).expect("read"), new_payload);
    assert_eq!(res.total_bytes, new_payload.len() as u64);
    assert_eq!(res.mtime, Some(1_700_000_666));
    engine.shutdown().await.expect("shutdown");
}

struct StreamMediaAndAttemptHook {
    payload: Vec<u8>,
    expired_once: AtomicBool,
    flood_once: AtomicBool,
    old_id: i64,
    new_id: i64,
    flood_on_new: bool,
}

#[async_trait]
impl InMemHooks for StreamMediaAndAttemptHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        let photo_id = match location {
            FileLocation::PeerPhoto { photo_id, .. } => *photo_id,
            _ => return None,
        };
        if photo_id == self.old_id {
            if !self.flood_on_new && !self.flood_once.swap(true, Ordering::AcqRel) {
                return Some(Err(ProtocolError::FloodWait {
                    seconds: 0,
                    premium: false,
                }));
            }
            if offset == 0 && !self.flood_on_new {
                return Some(Ok(DownloadChunk {
                    offset: 0,
                    bytes: vec![0xCCu8; limit as usize],
                    mtime: 1_700_000_222,
                }));
            }
            if !self.expired_once.swap(true, Ordering::AcqRel) {
                return Some(Err(ProtocolError::FileReferenceExpired));
            }
        } else if photo_id == self.new_id
            && self.flood_on_new
            && !self.flood_once.swap(true, Ordering::AcqRel)
        {
            return Some(Err(ProtocolError::FloodWait {
                seconds: 0,
                premium: false,
            }));
        }
        let start = (offset as usize).min(self.payload.len());
        let end = (start + limit as usize).min(self.payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.payload[start..end].to_vec(),
            mtime: 1_700_000_777,
        }))
    }

    async fn on_refresh_file_reference(
        &self,
        origin: &OriginRef,
    ) -> Option<Result<Vec<MediaSummary>, ProtocolError>> {
        let peer = tdl_core::PeerRefData {
            id: 42,
            kind: tdl_core::PeerIdKind::User,
            access_hash: Some(99),
        };
        Some(Ok(vec![MediaSummary {
            file_name: Some("avatar.jpg".into()),
            mime_type: Some("image/jpeg".into()),
            size: None,
            location: FileLocation::PeerPhoto {
                peer,
                photo_id: self.new_id,
                big: true,
                dc_id: 1,
            },
            origin: origin.clone(),
            video_meta: None,
            audio_meta: None,
        }]))
    }
}

#[tokio::test]
async fn stream_flood_wait_preserves_refreshed_media_and_switch_preserves_attempt() {
    let payload: Vec<u8> = (0..6_000usize).map(|i| ((i * 13) % 251) as u8).collect();
    let peer = tdl_core::PeerRefData {
        id: 42,
        kind: tdl_core::PeerIdKind::User,
        access_hash: Some(99),
    };

    // Case 1: unknown-size stream refreshes location, then hits FloodWait before finalization.
    {
        let tmp = tempdir().expect("tempdir");
        let data_dir = tmp.path().join("state");
        let app = AppConfig {
            data_dir: data_dir.clone(),
            threads: 2,
            part_size: 4096,
            ..AppConfig::default()
        };
        let hook = Arc::new(StreamMediaAndAttemptHook {
            payload: payload.clone(),
            expired_once: AtomicBool::new(false),
            flood_once: AtomicBool::new(false),
            old_id: 4001,
            new_id: 4002,
            flood_on_new: true,
        });
        let backend = Arc::new(InMemBackend::with_hooks(1, hook));
        let engine = open_engine(
            &data_dir,
            EngineConfig::from_app_config(app).expect("cfg"),
            &backend,
        )
        .await;
        let mut media = dummy_media(None, "avatar.jpg");
        media.location = FileLocation::PeerPhoto {
            peer: peer.clone(),
            photo_id: 4001,
            big: true,
            dc_id: 1,
        };
        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: Namespace::default(),
                    media,
                    base_dir: tmp.path().to_path_buf(),
                    relative_path: std::path::PathBuf::from("stream_refreshed.jpg"),
                    create_base_dir: true,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: false,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("stream download must succeed");
        let stored = engine
            .storage()
            .get_task(res.task_id)
            .await
            .expect("get_task")
            .expect("task present");
        assert!(
            matches!(
                stored.media.as_ref().map(|m| &m.location),
                Some(FileLocation::PeerPhoto { photo_id: 4002, .. })
            ),
            "FloodStateTarget::Task must not clobber refreshed media location: {:?}",
            stored.media
        );
        assert!(
            stored.attempt >= 2,
            "expected incremented attempt, got {}",
            stored.attempt
        );
        engine.shutdown().await.expect("shutdown");
    }

    // Case 2: known-size download finishes a FloodWait (attempt 1 -> 2), then switches to stream.
    {
        let tmp = tempdir().expect("tempdir");
        let data_dir = tmp.path().join("state");
        let app = AppConfig {
            data_dir: data_dir.clone(),
            threads: 2,
            part_size: 4096,
            ..AppConfig::default()
        };
        let hook = Arc::new(StreamMediaAndAttemptHook {
            payload: payload.clone(),
            expired_once: AtomicBool::new(false),
            flood_once: AtomicBool::new(false),
            old_id: 5001,
            new_id: 5002,
            flood_on_new: false,
        });
        let backend = Arc::new(InMemBackend::with_hooks(1, hook));
        let engine = open_engine(
            &data_dir,
            EngineConfig::from_app_config(app).expect("cfg"),
            &backend,
        )
        .await;
        let mut media = dummy_media(Some(8_192), "avatar.jpg");
        media.location = FileLocation::PeerPhoto {
            peer,
            photo_id: 5001,
            big: true,
            dc_id: 1,
        };
        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: Namespace::default(),
                    media,
                    base_dir: tmp.path().to_path_buf(),
                    relative_path: std::path::PathBuf::from("switch_attempt.jpg"),
                    create_base_dir: true,
                    overwrite: true,
                    restart: false,
                    pause_on_cancel: false,
                    takeout: None,
                },
                engine.cancel_token(),
            )
            .await
            .expect("SwitchToStream download must succeed");
        let stored = engine
            .storage()
            .get_task(res.task_id)
            .await
            .expect("get_task")
            .expect("task present");
        assert!(
            matches!(
                stored.media.as_ref().map(|m| &m.location),
                Some(FileLocation::PeerPhoto { photo_id: 5002, .. })
            ),
            "SwitchToStream must persist new location: {:?}",
            stored.media
        );
        assert!(
            stored.attempt >= 2,
            "SwitchToStream must not regress tasks.attempt from 2 back to 1 (got {})",
            stored.attempt
        );
        engine.shutdown().await.expect("shutdown");
    }
}

struct StreamMigrateHook {
    payload: Vec<u8>,
}

#[async_trait]
impl InMemHooks for StreamMigrateHook {
    async fn on_get_file_chunk(
        &self,
        lease: &LaneLease,
        _location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        if lease.dc_id == 1 {
            return Some(Err(ProtocolError::FileMigrate { dc_id: 2 }));
        }
        let start = (offset as usize).min(self.payload.len());
        let end = (start + limit as usize).min(self.payload.len());
        Some(Ok(DownloadChunk {
            offset,
            bytes: self.payload[start..end].to_vec(),
            mtime: 1_700_000_888,
        }))
    }
}

#[tokio::test]
async fn stream_file_migrate_persists_migrated_dc_in_storage() {
    let payload: Vec<u8> = (0..5_000usize).map(|i| ((i * 17) % 251) as u8).collect();
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        threads: 2,
        part_size: 4096,
        ..AppConfig::default()
    };
    let hook = Arc::new(StreamMigrateHook {
        payload: payload.clone(),
    });
    let backend = Arc::new(InMemBackend::with_hooks(1, hook));
    let engine = open_engine(
        &data_dir,
        EngineConfig::from_app_config(app).expect("cfg"),
        &backend,
    )
    .await;

    let res = engine
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: dummy_media(None, "migrated.bin"),
                base_dir: tmp.path().to_path_buf(),
                relative_path: std::path::PathBuf::from("migrated.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: false,
                takeout: None,
            },
            engine.cancel_token(),
        )
        .await
        .expect("stream download must follow FILE_MIGRATE");
    assert_eq!(std::fs::read(&res.destination).expect("read"), payload);
    let stored = engine
        .storage()
        .get_task(res.task_id)
        .await
        .expect("get_task")
        .expect("task present");
    assert_eq!(
        stored.media.as_ref().map(|m| m.location.dc_id()),
        Some(2),
        "stream FILE_MIGRATE must persist migrated DC 2 in SQLite"
    );
    engine.shutdown().await.expect("shutdown");
}

struct PersistentSlowmodeHook {
    attempts: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl InMemHooks for PersistentSlowmodeHook {
    async fn on_get_file_chunk(
        &self,
        _lease: &LaneLease,
        _location: &FileLocation,
        _offset: u64,
        _limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Option<Result<DownloadChunk, ProtocolError>> {
        self.attempts.fetch_add(1, Ordering::AcqRel);
        Some(Err(ProtocolError::SlowmodeWait { seconds: 0 }))
    }
}

#[tokio::test]
async fn persistent_slowmode_wait_on_download_chunk_is_bounded() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tmp, engine) = setup_hooked_engine(PersistentSlowmodeHook {
        attempts: Arc::clone(&attempts),
    })
    .await;
    let req = download_request(tmp.path().join("out"), dummy_media(Some(4_096), "slow.bin"));
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        engine.run_download(req, engine.cancel_token()),
    )
    .await
    .expect("persistent SlowmodeWait must terminate instead of looping forever")
    .expect_err("persistent SlowmodeWait must fail after retry budget");
    assert!(
        matches!(err, EngineError::RateLimited { seconds: 0, .. }),
        "expected RateLimited, got {err:?}"
    );
    let expected_attempts = (engine.config().max_chunk_retries + 1) as usize;
    assert_eq!(attempts.load(Ordering::Acquire), expected_attempts);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stream_checks_size_learned_on_reference_refresh_before_publication() {
    for length in [4096, 12288, 524_288, 8192] {
        let (tmp, engine) = setup_hooked_engine(RefreshFloodHook {
            payload: vec![42; length],
            reported_size: 8192,
            expired_once: AtomicBool::new(false),
            floods: AtomicU32::new(0),
            refreshes: AtomicU32::new(0),
        })
        .await;
        let id = tdl_core::TransferId::new();
        let out = tmp.path().join("out");
        let req = KernelDownloadRequest {
            task_id: Some(id),
            ..download_request(out.clone(), dummy_media(None, "stream.bin"))
        };
        let result = engine.run_download(req, engine.cancel_token()).await;
        let stored = engine
            .get_task(id)
            .await
            .expect("load stream task")
            .expect("stream task exists");
        engine.shutdown().await.expect("shutdown");
        if length == 8192 {
            let done = result.expect("complete stream");
            assert_eq!(
                std::fs::read(done.destination).expect("read completed stream"),
                vec![42; length]
            );
            assert_eq!(stored.state, TransferState::Completed);
        } else {
            assert!(
                matches!(result, Err(EngineError::Integrity(_))),
                "{result:?}"
            );
            assert_eq!(stored.state, TransferState::Failed);
            assert!(!out.join("stream.bin").exists());
            if length > 8192 {
                let part = stored.staging_path.as_ref().expect("staging path");
                assert_eq!(
                    std::fs::metadata(part).expect("inspect staging file").len(),
                    0,
                    "oversized chunk must not reach disk"
                );
            }
        }
    }
}
