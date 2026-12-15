use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tdl_core::{AppConfig, MediaDescriptor, Namespace, OriginRef, TransferId};
use tdl_engine::{CancelToken, EngineConfig, EngineEvent, EngineHandle, KernelDownloadRequest};
use tdl_protocol::{
    BackendConfig, FileLocation, GrammersBackend, MediaPool, MtprotoBackend, TdlSession,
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
        ..download_request(
            base_dir,
            MediaDescriptor {
                file_name: Some(file_name.to_string()),
                mime_type: Some("application/octet-stream".to_string()),
                size: Some(size),
                location,
                origin: OriginRef::Unknown,
            },
        )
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
    let make_box = |tag: &[u8; 4], payload: &[u8]| -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        out
    };
    let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2avc1mp41");
    let mut mvhd_p = vec![0u8; 100];
    mvhd_p[12..16].copy_from_slice(&timescale.to_be_bytes());
    mvhd_p[16..20].copy_from_slice(&duration.to_be_bytes());
    let mvhd = make_box(b"mvhd", &mvhd_p);

    let mut tkhd_p = vec![0u8; 84];
    tkhd_p[76..80].copy_from_slice(&u32::from(width).wrapping_shl(16).to_be_bytes());
    tkhd_p[80..84].copy_from_slice(&u32::from(height).wrapping_shl(16).to_be_bytes());
    let tkhd = make_box(b"tkhd", &tkhd_p);

    let mut hdlr_p = vec![0u8; 24];
    hdlr_p[8..12].copy_from_slice(b"vide");
    let hdlr = make_box(b"hdlr", &hdlr_p);

    let mut sample_entry = vec![0u8; 78];
    sample_entry[24..26].copy_from_slice(&width.to_be_bytes());
    sample_entry[26..28].copy_from_slice(&height.to_be_bytes());
    let sample = make_box(b"avc1", &sample_entry);
    let mut stsd_p = vec![0u8; 8];
    stsd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&sample);
    let stsd = make_box(b"stsd", &stsd_p);
    let mdia = make_box(
        b"mdia",
        &[hdlr, make_box(b"minf", &make_box(b"stbl", &stsd))].concat(),
    );
    let trak = make_box(b"trak", &[tkhd, mdia].concat());
    let moov = make_box(b"moov", &[mvhd, trak].concat());
    let mdat = make_box(b"mdat", &[0xde, 0xad, 0xbe, 0xef]);
    [ftyp, mdat, moov].concat()
}
