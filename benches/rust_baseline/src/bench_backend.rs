use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, MediaDescriptor, Namespace, PeerIdKind, PeerRefData};
use tdl_engine::{
    DownloadOptions, EngineConfig, EngineHandle, KernelDownloadRequest, ServeAllowlist,
    ServeMediaEntry,
};
use tdl_protocol::{
    FileLocation, MediaPool, MediaSummary, MessageSummary, MtprotoBackend, OriginRef,
};
use tdl_serve::{ServeAuthMode, ServeConfig, ServeHandle, start_serve};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};

pub use tdl_testkit::{
    InMemBackend as BenchInMemBackend, InMemFaultConfig as BenchFaultConfig, deterministic_byte,
    fill_deterministic,
};

/// Computes the exact SHA-256 of a `total_size` deterministic payload using only a 1 MiB buffer.
pub fn sha256_deterministic_stream(total_size: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut offset = 0u64;
    while offset < total_size {
        let len = (total_size - offset).min(buf.len() as u64) as usize;
        fill_deterministic(&mut buf[..len], offset);
        hasher.update(&buf[..len]);
        offset += len as u64;
    }
    hasher.finalize().into()
}

/// Streams a file on disk through SHA-256 using a 1 MiB buffer.
pub fn sha256_file_stream(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

pub fn transfer_dirs(root: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    let out = root.join("out");
    std::fs::create_dir_all(&out)?;
    Ok((root.join("state"), out))
}

/// Opens an isolated `EngineHandle` using `EncryptedFileOnly` `SecretStore` (never touching OS Keychain).
pub async fn open_bench_engine(
    data_dir: &Path,
    mut app: AppConfig,
    backend: Arc<BenchInMemBackend>,
) -> Result<EngineHandle, Box<dyn std::error::Error>> {
    app.data_dir = data_dir.to_path_buf();
    let storage = StorageHandle::open(StorageOptions::in_data_dir(data_dir)).await?;
    let secrets = SecretStore::open(data_dir, SecretBackendMode::EncryptedFileOnly)?;
    let cfg = EngineConfig::from_app_config(app)?;
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        backend as Arc<dyn MediaPool>,
    )
    .await?;
    Ok(engine)
}

/// Seed a synthetic download together with the digest used to verify its output.
pub async fn seed_checked_file(
    cluster: &tdl_testkit::MockTelegramCluster,
    id: i64,
    size: u64,
    seed: u8,
) -> (FileLocation, [u8; 32]) {
    let bytes = tdl_testkit::MockTelegramCluster::deterministic_bytes(size as usize, seed);
    let hash = Sha256::digest(&bytes).into();
    (cluster.seed_file(id, bytes).await, hash)
}

/// Seeds `specs` (`(size, file_name)`) on the standard benchmark channel (`https://t.me/bench/{id}`)
/// and returns the corresponding source URLs.
pub fn seed_bench_messages(
    backend: &mut BenchInMemBackend,
    specs: &[(u64, String)],
) -> Vec<String> {
    let peer = PeerRefData {
        id: 1000,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    let mut sources = Vec::with_capacity(specs.len());
    for (idx, (size, name)) in specs.iter().enumerate() {
        let msg_id = (idx + 1) as i32;
        backend.seed_message(peer.clone(), msg_id, (idx + 1) as i64, *size, name);
        sources.push(format!("https://t.me/bench/{msg_id}"));
    }
    sources
}

/// Builds standard benchmark [`DownloadOptions`] for batch download scenarios.
pub fn bench_download_options(dir: PathBuf, sources: Vec<String>) -> DownloadOptions {
    DownloadOptions {
        namespace: default_ns(),
        dir,
        template: "{{ .MessageID }}_{{ .FileName }}".to_string(),
        sources,
        overwrite: true,
        restart: true,
        ..DownloadOptions::default()
    }
}

/// Starts a loopback `tdl-serve` instance exposing one deterministic in-memory document.
pub async fn start_bench_serve(
    state_dir: &Path,
    backend: Arc<BenchInMemBackend>,
    dialog_id: i64,
    message_id: i32,
    file_name: &str,
    file_id: i64,
    total_size: u64,
) -> Result<(EngineHandle, ServeHandle, String, String, reqwest::Client), Box<dyn std::error::Error>>
{
    let loc = backend.doc_location(file_id);
    let engine = open_bench_engine(state_dir, AppConfig::default(), backend).await?;
    let allowlist = ServeAllowlist::new([ServeMediaEntry {
        dialog_id,
        message_id,
        file_name: file_name.to_string(),
        mime_type: "application/octet-stream".to_string(),
        total_size,
        mtime: Some(1_700_000_000),
        media: MediaDescriptor {
            file_name: Some(file_name.to_string()),
            mime_type: Some("application/octet-stream".to_string()),
            size: Some(total_size),
            location: loc,
            origin: OriginRef::Unknown,
        },
    }]);
    let srv = start_serve(
        engine.clone(),
        allowlist,
        ServeConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            allow_non_loopback: false,
            auth_mode: ServeAuthMode::GenerateEphemeral,
            ..ServeConfig::default()
        },
    )
    .await?;
    let url = format!("{}/{dialog_id}/{message_id}", srv.base_url());
    let token = srv.token().as_str().to_string();
    // reqwest is built with `rustls-no-provider` (the feature tdl-engine selects, because
    // tdln hands its update client a preconfigured TLS config), so a plain client needs a
    // process-wide provider. Installing it again is a harmless no-op.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder().no_proxy().build()?;
    Ok((engine, srv, url, token, client))
}

/// Builds a synthetic `result.json` matching Go's `writeSyntheticDesktopExport`.
pub fn write_synthetic_desktop_export(
    path: &Path,
    chat_id: i64,
    count: usize,
) -> std::io::Result<u64> {
    use std::io::{BufWriter, Write};

    let file = File::create(path)?;
    let mut w = BufWriter::with_capacity(64 * 1024, file);
    writeln!(w, "{{")?;
    writeln!(w, " \"name\": \"Synthetic Bench Chat\",")?;
    writeln!(w, " \"type\": \"private_group\",")?;
    writeln!(w, " \"id\": {chat_id},")?;
    writeln!(w, " \"messages\": [")?;
    for i in 0..count {
        let id = i + 1;
        let comma = if i + 1 < count { "," } else { "" };
        if i % 2 == 0 {
            writeln!(
                w,
                "  {{\n   \"id\": {id},\n   \"type\": \"message\",\n   \"date\": \"2024-01-01T12:00:00\",\n   \"date_unixtime\": \"1704110400\",\n   \"from\": \"Alice\",\n   \"from_id\": \"user1\",\n   \"photo\": \"photos/photo_{id}.jpg\",\n   \"width\": 1280,\n   \"height\": 960,\n   \"text\": \"Photo caption {id}\"\n  }}{comma}"
            )?;
        } else {
            writeln!(
                w,
                "  {{\n   \"id\": {id},\n   \"type\": \"message\",\n   \"date\": \"2024-01-01T12:01:00\",\n   \"date_unixtime\": \"1704110460\",\n   \"from\": \"Bob\",\n   \"from_id\": \"user2\",\n   \"file\": \"files/clip_{id}.mp4\",\n   \"text\": \"Video caption {id}\"\n  }}{comma}"
            )?;
        }
    }
    writeln!(w, " ]")?;
    write!(w, "}}")?;
    w.flush()?;
    Ok(std::fs::metadata(path)?.len())
}

/// Builds `n` synthetic `MessageSummary` items matching Go's `makeSyntheticMessages`.
pub fn make_synthetic_messages(n: usize) -> Vec<MessageSummary> {
    let peer = PeerRefData {
        id: 1,
        kind: PeerIdKind::Chat,
        access_hash: None,
    };
    let mut msgs = Vec::with_capacity(n);
    for i in 0..n {
        let ext = if i % 3 == 0 { ".jpg" } else { ".mp4" };
        let size = 512 * 1024 + ((i as u64) % 8) * 512 * 1024;
        msgs.push(MessageSummary {
            id: (i + 1) as i32,
            peer: peer.clone(),
            from_id: Some(1000 + (i as i64 % 10)),
            reply_to_msg_id: None,
            reply_to_top_id: None,
            grouped_id: None,
            date: 1_704_110_400 + i as i32,
            text: format!("Synthetic message payload #{}", i + 1),
            media: Some(MediaSummary {
                file_name: Some(format!("media_{:04}{ext}", i + 1)),
                mime_type: Some("video/mp4".to_string()),
                size: Some(size),
                location: FileLocation::Document {
                    dc_id: 2,
                    id: 50_000 + i as i64,
                    access_hash: 123_456,
                    file_reference: vec![1, 2, 3, 4],
                    thumb_size: None,
                },
                origin: OriginRef::Unknown,
                video_meta: None,
                audio_meta: None,
            }),
            alt_videos: Vec::new(),
            views: Some(100 + i as i32),
            forwards: Some((i % 17) as i32),
            mentioned: false,
            silent: i % 5 == 0,
            from_scheduled: false,
            pinned: false,
            noforwards: false,
            entities: Vec::new(),
        });
    }
    msgs
}

/// Default `Namespace` helper.
pub fn default_ns() -> Namespace {
    Namespace::default()
}

/// Builds a standard benchmark [`KernelDownloadRequest`] for `name` inside `base_dir`.
pub fn bench_download_request(
    base_dir: PathBuf,
    name: impl Into<String>,
    size: u64,
    location: FileLocation,
) -> KernelDownloadRequest {
    let name = name.into();
    KernelDownloadRequest {
        task_id: None,
        namespace: default_ns(),
        media: MediaDescriptor {
            file_name: Some(name.clone()),
            mime_type: Some("application/octet-stream".into()),
            size: Some(size),
            location,
            origin: OriginRef::Unknown,
        },
        base_dir,
        relative_path: PathBuf::from(name),
        create_base_dir: false,
        overwrite: true,
        restart: true,
        pause_on_cancel: true,
        takeout: None,
    }
}
