#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use tdl_core::AppConfig;
use tdl_engine::{EngineConfig, EngineHandle};
use tdl_protocol::{BackendConfig, GrammersBackend, MediaPool, MtprotoBackend, TdlSession};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::MockTelegramCluster;
use tempfile::tempdir;

pub async fn setup_engine(
    cluster: &MockTelegramCluster,
    mut app: AppConfig,
) -> (tempfile::TempDir, EngineHandle, Arc<GrammersBackend>) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    app.data_dir = data_dir.clone();
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let backend = Arc::new(
        GrammersBackend::connect(
            cluster.build_client_session(),
            BackendConfig {
                max_lanes_per_dc: app.pool_size,
                ..BackendConfig::default()
            },
        )
        .await
        .expect("connect backend"),
    );

    let mut cfg = EngineConfig::from_app_config(app).expect("engine config");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await
    .expect("open engine");

    (tmp, engine, backend)
}

pub async fn setup_engine_with_session(
    session: Arc<TdlSession>,
    cluster: &MockTelegramCluster,
    mut app: AppConfig,
) -> (tempfile::TempDir, EngineHandle, Arc<GrammersBackend>) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    app.data_dir = data_dir.clone();

    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let mut cfg = EngineConfig::from_app_config(app).expect("engine cfg");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let backend_cfg = BackendConfig {
        endpoint_override: Some((1, cluster.dc1_primary.addr)),
        test_dc_pubkey_pem: Some(cluster.dc_public_key_pem().to_string()),
        test_cdn_pubkey_pem: Some(cluster.cdn_public_key_pem().to_string()),
        ..cfg.to_backend_config()
    };

    let backend = Arc::new(
        GrammersBackend::connect(session, backend_cfg)
            .await
            .expect("connect backend"),
    );

    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn MediaPool>,
    )
    .await
    .expect("open engine");

    (tmp, engine, backend)
}

pub fn minimal_png_bytes() -> Vec<u8> {
    let mut b = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    b.extend_from_slice(&[0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R']);
    b.extend_from_slice(&[0u8; 256]);
    b
}

pub fn minimal_jpeg_bytes() -> Vec<u8> {
    let mut b = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00,
    ];
    b.extend_from_slice(&[0x11u8; 200]);
    b.extend_from_slice(&[0xFF, 0xD9]);
    b
}

pub fn synthetic_mp4_bytes(width: u16, height: u16, timescale: u32, duration: u32) -> Vec<u8> {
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
