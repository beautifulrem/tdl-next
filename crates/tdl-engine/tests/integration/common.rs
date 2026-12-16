use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tdl_core::{AppConfig, MediaDescriptor, Namespace, OriginRef, TransferId};
use tdl_engine::{
    CancelToken, DownloadOptions, DownloadSummary, EngineConfig, EngineError, EngineEvent,
    EngineHandle, KernelDownloadRequest, KernelUploadRequest, ServeMediaEntry,
};
use tdl_protocol::{
    BackendConfig, DownloadChunk, FileLocation, GrammersBackend, MediaPool, MtprotoBackend,
    TdlSession,
};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::MockTelegramCluster;
use tempfile::tempdir;

/// Opens storage and secrets in `data_dir`, then an engine that sends both MTProto calls and
/// media chunks through `backend`.
pub(crate) async fn open_engine<B>(
    data_dir: &Path,
    cfg: EngineConfig,
    backend: &Arc<B>,
) -> EngineHandle
where
    B: MtprotoBackend + MediaPool + 'static,
{
    let storage = StorageHandle::open(StorageOptions::in_data_dir(data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");
    EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(backend) as Arc<dyn MediaPool>,
    )
    .await
    .expect("open engine")
}

pub(crate) async fn open_engine_with_config_in_dir(
    cluster: &MockTelegramCluster,
    data_dir: &Path,
    cfg: EngineConfig,
) -> (EngineHandle, Arc<GrammersBackend>) {
    let backend = Arc::new(
        GrammersBackend::connect(
            cluster.build_client_session(),
            BackendConfig {
                max_lanes_per_dc: cfg.app.pool_size,
                ..BackendConfig::default()
            },
        )
        .await
        .expect("connect backend"),
    );
    let engine = open_engine(data_dir, cfg, &backend).await;
    (engine, backend)
}

pub(crate) async fn open_engine_in_dir(
    cluster: &MockTelegramCluster,
    data_dir: &Path,
    mut app: AppConfig,
) -> (EngineHandle, Arc<GrammersBackend>) {
    app.data_dir = data_dir.to_path_buf();
    let mut cfg = EngineConfig::from_app_config(app).expect("engine config");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    open_engine_with_config_in_dir(cluster, data_dir, cfg).await
}

pub(crate) fn single_worker() -> AppConfig {
    AppConfig {
        threads: 1,
        ..AppConfig::default()
    }
}

pub(crate) async fn setup_engine(
    cluster: &MockTelegramCluster,
    app: AppConfig,
) -> (tempfile::TempDir, EngineHandle, Arc<GrammersBackend>) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let (engine, backend) = open_engine_in_dir(cluster, &data_dir, app).await;
    (tmp, engine, backend)
}

/// Downloads `media` into `base_dir` under its file name with the settings most tests share:
/// no task id, default namespace, create `base_dir`, overwrite, pause on cancel, no restart and
/// no takeout. Tests override the rest with struct-update syntax.
pub(crate) fn download_request(base_dir: PathBuf, media: MediaDescriptor) -> KernelDownloadRequest {
    let relative_path = PathBuf::from(media.file_name.as_deref().expect("media has a file name"));
    KernelDownloadRequest {
        task_id: None,
        namespace: Namespace::default(),
        media,
        base_dir,
        relative_path,
        create_base_dir: true,
        overwrite: true,
        restart: false,
        pause_on_cancel: true,
        takeout: None,
    }
}

pub(crate) fn assert_cooldown_dcs(
    events: &mut tokio::sync::broadcast::Receiver<EngineEvent>,
    expected: &[i32],
) {
    let mut observed = std::collections::BTreeSet::new();
    while !events.is_empty() {
        if let EngineEvent::RateLimitWait {
            dc_id: Some(dc), ..
        } = events.try_recv().expect("event")
        {
            observed.insert(dc);
        }
    }
    assert_eq!(
        observed,
        expected.iter().copied().collect(),
        "cooldown datacenters"
    );
}

pub(crate) fn serve_entry(
    dialog_id: i64,
    message_id: i32,
    media: MediaDescriptor,
) -> ServeMediaEntry {
    ServeMediaEntry {
        dialog_id,
        message_id,
        file_name: media.file_name.clone().expect("fixture name"),
        mime_type: media.mime_type.clone().expect("fixture MIME type"),
        total_size: media.size.expect("fixture size"),
        mtime: None,
        media,
    }
}

pub(crate) fn payload_chunk(payload: &[u8], offset: u64, limit: i32, mtime: i32) -> DownloadChunk {
    let start = (offset as usize).min(payload.len());
    let end = (start + limit as usize).min(payload.len());
    DownloadChunk {
        offset,
        bytes: payload[start..end].to_vec(),
        mtime,
    }
}

pub(crate) fn file_media(name: &str, size: u64, location: FileLocation) -> MediaDescriptor {
    MediaDescriptor {
        file_name: Some(name.into()),
        mime_type: Some("application/octet-stream".into()),
        size: Some(size),
        location,
        origin: OriginRef::Unknown,
    }
}

pub(crate) async fn seed_partial_cdn(
    cluster: &MockTelegramCluster,
    id: i64,
) -> (Vec<u8>, FileLocation) {
    use sha2::{Digest as _, Sha256};

    let payload = MockTelegramCluster::deterministic_bytes(20_000, 0x51);
    let loc = cluster.seed_file(id, payload.clone()).await;
    let hashes = [(0, 4096), (4096, 10_000)].map(|(start, end)| tdl_protocol::FileHashEntry {
        offset: start as u64,
        limit: (end - start) as i32,
        hash: Sha256::digest(&payload[start..end]).into(),
    });
    cluster
        .faults
        .update(|f| {
            f.cdn_redirect_files.insert(id);
            f.custom_cdn_hashes = Some(hashes.into());
        })
        .await;
    (payload, loc)
}

pub(crate) fn download_request_for_file(
    task_id: Option<TransferId>,
    base_dir: PathBuf,
    file_name: &str,
    size: u64,
    location: FileLocation,
    overwrite: bool,
    pause_on_cancel: bool,
) -> KernelDownloadRequest {
    KernelDownloadRequest {
        task_id,
        create_base_dir: false,
        overwrite,
        pause_on_cancel,
        ..download_request(base_dir, file_media(file_name, size, location))
    }
}

pub(crate) fn upload_request(
    task_id: Option<TransferId>,
    source_path: PathBuf,
    name: &str,
) -> KernelUploadRequest {
    KernelUploadRequest {
        task_id,
        namespace: Namespace::default(),
        source_path,
        upload_name: name.into(),
        mime_type: "application/octet-stream".into(),
        is_photo: false,
        caption: String::new(),
        restart: false,
        pause_on_cancel: true,
    }
}

pub(crate) struct ActiveDownload {
    pub(crate) id: TransferId,
    cancel: CancelToken,
    task: tokio::task::JoinHandle<Result<DownloadSummary, EngineError>>,
}

impl ActiveDownload {
    pub(crate) async fn start(engine: &EngineHandle, opts: &DownloadOptions) -> Self {
        // Subscribe for just this attempt. A previous task's final events must not
        // satisfy the next attempt's first-progress assertion.
        let mut events = engine.subscribe();
        let cancel = engine.cancel_token().child_token();
        let mut task = tokio::spawn({
            let engine = engine.clone();
            let opts = opts.clone();
            let token = cancel.clone();
            async move { engine.submit_download(opts, token).await }
        });
        let progress = async {
            loop {
                if let EngineEvent::TransferProgress(p) = events.recv().await.expect("progress")
                    && p.bytes_done > 0
                {
                    break p.task_id;
                }
            }
        };
        let id = tokio::select! {
            id = progress => id,
            result = &mut task => panic!("download exited before first chunk: {result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(10)) => {
                cancel.cancel();
                panic!("no progress after 10s");
            }
        };
        Self { id, cancel, task }
    }

    pub(crate) async fn pause(self) -> TransferId {
        self.cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("pause timed out")
            .expect("download task");
        assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
        self.id
    }
}

pub(crate) fn spawn_cancel_after_bytes(
    engine: &EngineHandle,
    task_id: TransferId,
    min_bytes: u64,
    cancel: CancelToken,
) {
    let mut rx = engine.subscribe();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let EngineEvent::TransferProgress(snap) = ev
                && snap.task_id == task_id
                && snap.bytes_done >= min_bytes
            {
                cancel.cancel();
                break;
            }
        }
    });
}

pub(crate) async fn setup_engine_with_session(
    session: Arc<TdlSession>,
    cluster: &MockTelegramCluster,
    mut app: AppConfig,
) -> (tempfile::TempDir, EngineHandle, Arc<GrammersBackend>) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    app.data_dir = data_dir.clone();

    let mut cfg = EngineConfig::from_app_config(app).expect("engine cfg");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let backend_cfg = cluster.backend_config(cfg.to_backend_config());

    let backend = Arc::new(
        GrammersBackend::connect(session, backend_cfg)
            .await
            .expect("connect backend"),
    );
    let engine = open_engine(&data_dir, cfg, &backend).await;
    (tmp, engine, backend)
}

pub(crate) fn minimal_png_bytes() -> Vec<u8> {
    let mut b = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    b.extend_from_slice(&[0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R']);
    b.extend_from_slice(&[0u8; 256]);
    b
}

pub(crate) fn minimal_jpeg_bytes() -> Vec<u8> {
    let mut b = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00,
    ];
    b.extend_from_slice(&[0x11u8; 200]);
    b.extend_from_slice(&[0xFF, 0xD9]);
    b
}

pub(crate) fn synthetic_mp4_bytes(
    width: u16,
    height: u16,
    timescale: u32,
    duration: u32,
) -> Vec<u8> {
    tdl_testkit::mp4::synthetic_mp4(width, height, timescale, duration, b"avc1", false)
}
