use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tdl_core::{AppConfig, MediaDescriptor, OriginRef};
use tdl_engine::{EngineConfig, EngineHandle, ServeMediaEntry};
use tdl_protocol::{BackendConfig, FileLocation, GrammersBackend, MtprotoBackend};
use tdl_serve::{ServeAuthMode, ServeConfig};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::MockTelegramCluster;
use tempfile::tempdir;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

pub(crate) async fn setup_engine(
    cluster: &MockTelegramCluster,
    app: AppConfig,
) -> (tempfile::TempDir, EngineHandle, Arc<GrammersBackend>) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let mut app_cfg = app;
    app_cfg.data_dir = data_dir.clone();
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
        .await
        .expect("open storage");
    let secrets =
        SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("open secrets");

    let backend = Arc::new(
        GrammersBackend::connect(
            cluster.build_client_session(),
            BackendConfig {
                max_lanes_per_dc: app_cfg.pool_size,
                ..BackendConfig::default()
            },
        )
        .await
        .expect("connect backend"),
    );

    let mut cfg = EngineConfig::from_app_config(app_cfg).expect("engine config");
    cfg.disk.progress_emit_interval = Duration::ZERO;
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await
    .expect("open engine");

    (tmp, engine, backend)
}

pub(crate) fn test_serve_config() -> ServeConfig {
    ServeConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        allow_non_loopback: false,
        auth_mode: ServeAuthMode::GenerateEphemeral,
        ..ServeConfig::default()
    }
}

pub(crate) fn make_entry(
    dialog_id: i64,
    message_id: i32,
    file_name: &str,
    mime_type: &str,
    total_size: u64,
    location: FileLocation,
) -> ServeMediaEntry {
    ServeMediaEntry {
        dialog_id,
        message_id,
        file_name: file_name.to_string(),
        mime_type: mime_type.to_string(),
        total_size,
        mtime: Some(1_700_000_000),
        media: MediaDescriptor {
            file_name: Some(file_name.to_string()),
            mime_type: Some(mime_type.to_string()),
            size: Some(total_size),
            location,
            origin: OriginRef::Unknown,
        },
    }
}

pub(crate) async fn read_http_response_head_and_prefix(
    sock: &mut TcpStream,
) -> (String, usize, Vec<u8>) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf))
            .await
            .expect("timed out reading HTTP response headers")
            .expect("read HTTP response headers");
        assert!(n > 0, "unexpected EOF while reading response headers");
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let content_len = head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .expect("Content-Length header present");
    let body_prefix = raw[header_end..].to_vec();
    (head, content_len, body_prefix)
}

/// Plain-HTTP test client; reqwest is built with `rustls-no-provider`, so ring is installed first.
pub(crate) fn http_client() -> reqwest::Client {
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http_client")
}
