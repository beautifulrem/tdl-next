#[cfg(any(target_os = "macos", windows))]
mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest as _, Sha256};
use tdl_core::{
    AppConfig, MediaDescriptor, Namespace, OriginRef, PeerIdKind, PeerRefData, TransferKind,
    TransferState,
};
use tdl_engine::{EngineConfig, EngineError, EngineHandle, KernelDownloadRequest};
use tdl_protocol::{
    BackendConfig, CdnRedirectInfo, DownloadChunk, FileLocation, GrammersBackend, LaneLease,
    MediaLanePurpose, MediaPool, MediaPoolMetrics, MtprotoBackend, ProtocolError, TakeoutSessionId,
};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::MockTelegramCluster;
use tempfile::tempdir;
use tokio::sync::Barrier;

#[derive(Clone)]
enum ChunkFaultMode {
    PadTrailing {
        real_bytes: Vec<u8>,
        pad_to: usize,
    },
    WrongOffset {
        wrong_offset: u64,
    },
    BarrierHold {
        barrier: Arc<Barrier>,
        bytes: Vec<u8>,
    },
}

struct FaultMediaPool {
    mode: ChunkFaultMode,
    in_flight: Arc<AtomicUsize>,
}

impl FaultMediaPool {
    fn new(mode: ChunkFaultMode) -> Self {
        Self {
            mode,
            in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl MediaPool for FaultMediaPool {
    async fn acquire_lane(
        &self,
        dc_id: i32,
        _purpose: MediaLanePurpose,
    ) -> Result<LaneLease, ProtocolError> {
        Ok(LaneLease::new(
            dc_id,
            0,
            false,
            1,
            Arc::clone(&self.in_flight),
        ))
    }

    async fn get_file_chunk(
        &self,
        _lease: &LaneLease,
        _location: &FileLocation,
        offset: u64,
        limit: i32,
        _precise: bool,
        _cdn_supported: bool,
        _takeout_id: Option<TakeoutSessionId>,
    ) -> Result<DownloadChunk, ProtocolError> {
        match &self.mode {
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
                    file_type: "application/octet-stream".into(),
                    mtime: 0,
                })
            }
            ChunkFaultMode::WrongOffset { wrong_offset } => Ok(DownloadChunk {
                offset: *wrong_offset,
                bytes: vec![0xAA; (limit as usize).min(4096)],
                file_type: "application/octet-stream".into(),
                mtime: 0,
            }),
            ChunkFaultMode::BarrierHold { barrier, bytes } => {
                barrier.wait().await;
                let start = (offset as usize).min(bytes.len());
                let end = (start + limit as usize).min(bytes.len());
                Ok(DownloadChunk {
                    offset,
                    bytes: bytes[start..end].to_vec(),
                    file_type: "application/octet-stream".into(),
                    mtime: 0,
                })
            }
        }
    }

    async fn get_cdn_file_chunk(
        &self,
        _redirect: &CdnRedirectInfo,
        _master_dc_id: i32,
        _offset: u64,
        _limit: i32,
        _precise: bool,
    ) -> Result<DownloadChunk, ProtocolError> {
        Err(ProtocolError::ProtocolViolation("unused".into()))
    }

    async fn save_file_part(
        &self,
        _lease: &LaneLease,
        _file_id: i64,
        _part_index: i32,
        _bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn save_big_file_part(
        &self,
        _lease: &LaneLease,
        _file_id: i64,
        _part_index: i32,
        _total_parts: i32,
        _bytes: Vec<u8>,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn pool_metrics(&self) -> MediaPoolMetrics {
        MediaPoolMetrics::default()
    }
}

async fn setup_fault_engine(
    cluster: &MockTelegramCluster,
    mode: ChunkFaultMode,
) -> (tempfile::TempDir, EngineHandle, Arc<GrammersBackend>) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let app = AppConfig {
        data_dir: data_dir.clone(),
        ..AppConfig::default()
    };
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    let backend = Arc::new(
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect backend"),
    );
    let mut cfg = EngineConfig::from_app_config(app).expect("engine cfg");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    cfg.max_chunk_retries = 0;
    let pool = Arc::new(FaultMediaPool::new(mode));
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        pool,
    )
    .await
    .expect("open engine");
    (tmp, engine, backend)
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
        message_date: None,
        grouped_id: None,
        caption: None,
    }
}

#[tokio::test]
async fn known_and_stream_downloads_clamp_padded_chunks_and_reject_wrong_offsets() {
    let cluster = MockTelegramCluster::start().await;

    // 1. Non-4KiB-aligned file (5,000 bytes) where server pads response to 8,192 bytes:
    //    must clamp to 5,000 bytes and record exactly 1 transfer_history row.
    let real_payload = MockTelegramCluster::deterministic_bytes(5_000, 0x5C);
    let (tmp_pad, eng_pad, back_pad) = setup_fault_engine(
        &cluster,
        ChunkFaultMode::PadTrailing {
            real_bytes: real_payload.clone(),
            pad_to: 8_192,
        },
    )
    .await;
    let out_dir = tmp_pad.path().join("out");
    let res = eng_pad
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: dummy_media(Some(real_payload.len() as u64), "clamped.bin"),
                base_dir: out_dir.clone(),
                relative_path: PathBuf::from("clamped.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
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
    back_pad.shutdown().await;

    // 2. Mismatched chunk.offset on both known-size and unknown-size stream downloads fails closed.
    let (tmp_bad, eng_bad, back_bad) =
        setup_fault_engine(&cluster, ChunkFaultMode::WrongOffset { wrong_offset: 4096 }).await;
    let bad_dir = tmp_bad.path().join("bad_out");

    let known_err = eng_bad
        .run_download(
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: dummy_media(Some(8_192), "bad_known.bin"),
                base_dir: bad_dir.clone(),
                relative_path: PathBuf::from("bad_known.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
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
            KernelDownloadRequest {
                task_id: None,
                namespace: Namespace::default(),
                media: dummy_media(None, "bad_stream.bin"),
                base_dir: bad_dir.clone(),
                relative_path: PathBuf::from("bad_stream.bin"),
                create_base_dir: true,
                overwrite: true,
                restart: false,
                pause_on_cancel: true,
                takeout: None,
            },
            eng_bad.cancel_token(),
        )
        .await
        .expect_err("stream download must reject wrong chunk.offset");
    assert!(
        matches!(stream_err, EngineError::Protocol(_)),
        "got {stream_err:?}"
    );

    eng_bad.shutdown().await.expect("shutdown");
    back_bad.shutdown().await;
}

#[tokio::test]
async fn concurrent_active_destination_guard_and_case_folded_batch_collision() {
    let cluster = MockTelegramCluster::start().await;
    let barrier = Arc::new(Barrier::new(2));
    let payload = MockTelegramCluster::deterministic_bytes(8_192, 0x3F);

    let (tmp, engine, backend) = setup_fault_engine(
        &cluster,
        ChunkFaultMode::BarrierHold {
            barrier: Arc::clone(&barrier),
            bytes: payload.clone(),
        },
    )
    .await;
    let out_dir = tmp.path().join("active_guard");
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let req1 = KernelDownloadRequest {
        task_id: None,
        namespace: Namespace::default(),
        media: dummy_media(Some(payload.len() as u64), "same.bin"),
        base_dir: out_dir.clone(),
        relative_path: PathBuf::from("same.bin"),
        create_base_dir: false,
        overwrite: true,
        restart: false,
        pause_on_cancel: true,
        takeout: None,
    };
    let req2 = req1.clone();
    let eng1 = engine.clone();
    let first_handle =
        tokio::spawn(async move { eng1.run_download(req1, eng1.cancel_token()).await });

    // Yield briefly until task 1 reaches the barrier inside get_file_chunk while holding ActiveDestGuard.
    tokio::time::sleep(Duration::from_millis(40)).await;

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
    backend.shutdown().await;

    #[cfg(any(target_os = "macos", windows))]
    {
        use common::setup_engine;
        use tdl_engine::DownloadOptions;
        use tdl_testkit::{MockChannelSpec, MockMessageSpec};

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
                file_ref: vec![1, 2, 3, 4],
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
                file_ref: vec![1, 2, 3, 4],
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
