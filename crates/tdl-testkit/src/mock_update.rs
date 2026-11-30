use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::write::GzEncoder;
use http::{Method, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

use crate::mock_proxy::generate_ca_and_server_cert;

const ED25519_SPKI_PREFIX: &[u8] = &[
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

// Mirrors the assets published by `.github/workflows/release.yml`; a unit test asserts equality.
const SUPPORTED_ASSETS: &[(&str, &str)] = &[
    ("tdln_MacOS_arm64.tar.gz", "tdln"),
    ("tdln_MacOS_64bit.tar.gz", "tdln"),
    ("tdln_Linux_64bit.tar.gz", "tdln"),
    ("tdln_Linux_arm64.tar.gz", "tdln"),
    ("tdln_Windows_64bit.zip", "tdln.exe"),
];

/// Configurable fault-injection flags for [`MockUpdateServer`].
#[derive(Debug, Clone, Default)]
pub struct MockUpdateFaults {
    pub tamper_checksum: bool,
    pub tamper_archive: bool,
    pub include_signature: bool,
    pub use_asc_only: bool,
    pub tamper_signature: bool,
    pub omit_signature_asset: bool,
    pub return_404: bool,
    /// Mimics a repo whose only releases are pre-releases: `/releases/latest` returns 404
    /// while `/releases` lists a draft (`v99.0.0`, must be ignored) plus the configured tag.
    pub prerelease_only: bool,
    pub traversal_entry_name: Option<String>,
    pub symlink_entry: bool,
}

struct MockUpdateState {
    base_url: String,
    tag_name: Mutex<String>,
    binary_payload: Mutex<Vec<u8>>,
    faults: Mutex<MockUpdateFaults>,
    requested_paths: Mutex<Vec<String>>,
    saw_auth_header: AtomicBool,
    key_pair: Ed25519KeyPair,
    pub_key_bytes: [u8; 32],
}

/// Local mock GitHub Releases + asset server (`http://` or strict self-signed `https://`)
/// for offline `services::update` testing.
pub struct MockUpdateServer {
    addr: SocketAddr,
    tls: bool,
    ca_cert_pem: Option<Vec<u8>>,
    state: Arc<MockUpdateState>,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl std::fmt::Debug for MockUpdateServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockUpdateServer")
            .field("addr", &self.addr)
            .field("tls", &self.tls)
            .finish()
    }
}

impl MockUpdateServer {
    /// Starts a mock update server on `127.0.0.1:0` (`http` if `tls == false`, `https` if `tls == true`).
    pub async fn start(tls: bool) -> Self {
        Self::start_on("127.0.0.1:0", tls)
            .await
            .expect("bind mock update")
    }

    /// Starts a mock update server bound to `bind_addr`.
    pub async fn start_on(bind_addr: &str, tls: bool) -> io::Result<Self> {
        let listener = TcpListener::bind(bind_addr).await?;
        let addr = listener.local_addr()?;

        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("ed25519 pkcs8");
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("ed25519 keypair");
        let mut pub_key_bytes = [0u8; 32];
        pub_key_bytes.copy_from_slice(key_pair.public_key().as_ref());

        let (acceptor, ca_cert_pem) = if tls {
            let (pem_bytes, cert_chain, key_der) = generate_ca_and_server_cert();
            let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_no_client_auth()
            .with_single_cert(cert_chain, key_der)
            .expect("server cert");
            (
                Some(TlsAcceptor::from(Arc::new(server_cfg))),
                Some(pem_bytes),
            )
        } else {
            (None, None)
        };

        let scheme = if tls { "https" } else { "http" };
        let base_url = format!("{scheme}://{addr}");
        let state = Arc::new(MockUpdateState {
            base_url,
            tag_name: Mutex::new("v9.9.9".to_string()),
            binary_payload: Mutex::new(b"#!/bin/sh\necho tdl-next-updated\n".to_vec()),
            faults: Mutex::new(MockUpdateFaults::default()),
            requested_paths: Mutex::new(Vec::new()),
            saw_auth_header: AtomicBool::new(false),
            key_pair,
            pub_key_bytes,
        });

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let state_clone = Arc::clone(&state);
        let task = tokio::spawn(async move {
            let mut rx_accept = shutdown_rx.clone();
            loop {
                tokio::select! {
                    _ = rx_accept.changed() => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break };
                        let st = Arc::clone(&state_clone);
                        let acc = acceptor.clone();
                        let mut rx_conn = shutdown_rx.clone();
                        tokio::spawn(async move {
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let st_inner = Arc::clone(&st);
                                async move {
                                    Ok::<_, std::convert::Infallible>(handle_http(req, st_inner).await)
                                }
                            });
                            tokio::select! {
                                _ = rx_conn.changed() => {}
                                _ = async {
                                    if let Some(tls_acc) = acc {
                                        if let Ok(tls_stream) = tls_acc.accept(stream).await {
                                            let io = TokioIo::new(tls_stream);
                                            let _ = http1::Builder::new().serve_connection(io, svc).await;
                                        }
                                    } else {
                                        let io = TokioIo::new(stream);
                                        let _ = http1::Builder::new().serve_connection(io, svc).await;
                                    }
                                } => {}
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            tls,
            ca_cert_pem,
            state,
            shutdown_tx,
            task,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn base_url(&self) -> &str {
        &self.state.base_url
    }

    pub fn ca_cert_pem(&self) -> Option<&[u8]> {
        self.ca_cert_pem.as_deref()
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.state.pub_key_bytes
    }

    pub fn public_key_b64(&self) -> String {
        STANDARD.encode(self.state.pub_key_bytes)
    }

    pub fn public_key_pem(&self) -> String {
        let mut der = Vec::with_capacity(44);
        der.extend_from_slice(ED25519_SPKI_PREFIX);
        der.extend_from_slice(&self.state.pub_key_bytes);
        let b64 = STANDARD.encode(&der);
        format!("-----BEGIN PUBLIC KEY-----\n{b64}\n-----END PUBLIC KEY-----\n")
    }

    pub async fn set_tag(&self, tag: impl Into<String>) {
        *self.state.tag_name.lock().await = tag.into();
    }

    pub async fn set_binary_payload(&self, payload: Vec<u8>) {
        *self.state.binary_payload.lock().await = payload;
    }

    pub async fn configure_faults(&self, f: impl FnOnce(&mut MockUpdateFaults)) {
        let mut guard = self.state.faults.lock().await;
        f(&mut guard);
    }

    pub async fn requested_paths(&self) -> Vec<String> {
        self.state.requested_paths.lock().await.clone()
    }

    pub fn saw_authorization_header(&self) -> bool {
        self.state.saw_auth_header.load(Ordering::Acquire)
    }
}

impl Drop for MockUpdateServer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

fn build_single_asset(
    asset_name: &str,
    bin_name: &str,
    payload: &[u8],
    faults: &MockUpdateFaults,
) -> Vec<u8> {
    if asset_name.ends_with(".zip") {
        build_zip_archive(bin_name, payload, faults)
    } else {
        build_targz_archive(bin_name, payload, faults)
    }
}

async fn handle_http(req: Request<Incoming>, state: Arc<MockUpdateState>) -> Response<Full<Bytes>> {
    if req.headers().contains_key(http::header::AUTHORIZATION) {
        state.saw_auth_header.store(true, Ordering::Release);
    }
    let path = req.uri().path().to_string();
    state.requested_paths.lock().await.push(path.clone());

    if req.method() != Method::GET {
        return text_resp(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }

    let faults = state.faults.lock().await.clone();
    if faults.return_404 {
        return text_resp(StatusCode::NOT_FOUND, "not found");
    }

    let tag_name = state.tag_name.lock().await.clone();
    let payload = state.binary_payload.lock().await.clone();

    if path == "/repos/beautifulrem/tdl-next/releases/latest" && faults.prerelease_only {
        return text_resp(StatusCode::NOT_FOUND, "not found");
    }

    if path == "/repos/beautifulrem/tdl-next/releases/latest"
        || path == format!("/repos/beautifulrem/tdl-next/releases/tags/{tag_name}")
    {
        let json = release_json(&state.base_url, &tag_name, &faults, false, false);
        return json_resp(&json);
    }

    if path == "/repos/beautifulrem/tdl-next/releases" && faults.prerelease_only {
        let json = serde_json::json!([
            release_json(&state.base_url, "v99.0.0", &faults, true, false),
            release_json(&state.base_url, &tag_name, &faults, false, true),
        ]);
        return json_resp(&json);
    }

    if let Some(filename) = path.strip_prefix("/downloads/") {
        if let Some(&(_, bin_name)) = SUPPORTED_ASSETS.iter().find(|&&(n, _)| n == filename) {
            let mut bytes = build_single_asset(filename, bin_name, &payload, &faults);
            if faults.tamper_archive && !bytes.is_empty() {
                let last = bytes.len() - 1;
                bytes[last] ^= 0xff;
            }
            return Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/octet-stream")
                .body(Full::new(Bytes::from(bytes)))
                .unwrap_or_else(|_| text_resp(StatusCode::INTERNAL_SERVER_ERROR, "resp failed"));
        }

        if matches!(
            filename,
            "tdln_checksums.txt" | "tdln_checksums.txt.sig" | "tdln_checksums.txt.asc"
        ) {
            if filename != "tdln_checksums.txt"
                && (!faults.include_signature || faults.omit_signature_asset)
            {
                return text_resp(StatusCode::NOT_FOUND, "signature omitted");
            }

            let mut archives: HashMap<&'static str, Vec<u8>> = HashMap::new();
            for &(asset_name, bin_name) in SUPPORTED_ASSETS {
                archives.insert(
                    asset_name,
                    build_single_asset(asset_name, bin_name, &payload, &faults),
                );
            }

            let mut checksums_txt = String::new();
            for &(asset_name, _) in SUPPORTED_ASSETS {
                if let Some(bytes) = archives.get(asset_name) {
                    let mut digest = tdl_protocol::encode_hex_lower(&Sha256::digest(bytes));
                    if faults.tamper_checksum {
                        digest = "0".repeat(64);
                    }
                    checksums_txt.push_str(&format!("{digest}  {asset_name}\n"));
                }
            }

            if filename == "tdln_checksums.txt" {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(http::header::CONTENT_TYPE, "text/plain")
                    .body(Full::new(Bytes::from(checksums_txt)))
                    .unwrap_or_else(|_| {
                        text_resp(StatusCode::INTERNAL_SERVER_ERROR, "resp failed")
                    });
            }

            let sig = state.key_pair.sign(checksums_txt.as_bytes());
            let mut sig_bytes = sig.as_ref().to_vec();
            if faults.tamper_signature && !sig_bytes.is_empty() {
                sig_bytes[0] ^= 0xff;
            }
            if filename == "tdln_checksums.txt.sig" {
                return Response::builder()
                    .status(StatusCode::OK)
                    .body(Full::new(Bytes::from(sig_bytes)))
                    .unwrap_or_else(|_| {
                        text_resp(StatusCode::INTERNAL_SERVER_ERROR, "resp failed")
                    });
            }
            let b64 = STANDARD.encode(&sig_bytes);
            let asc = format!(
                "-----BEGIN TDLN ED25519 SIGNATURE-----\n{b64}\n-----END TDLN ED25519 SIGNATURE-----\n"
            );
            return Response::builder()
                .status(StatusCode::OK)
                .body(Full::new(Bytes::from(asc)))
                .unwrap_or_else(|_| text_resp(StatusCode::INTERNAL_SERVER_ERROR, "resp failed"));
        }
    }

    text_resp(StatusCode::NOT_FOUND, "not found")
}

fn release_json(
    base_url: &str,
    tag_name: &str,
    faults: &MockUpdateFaults,
    draft: bool,
    prerelease: bool,
) -> serde_json::Value {
    let mut assets = Vec::new();
    for &(asset_name, _) in SUPPORTED_ASSETS {
        assets.push(serde_json::json!({
            "name": asset_name,
            "browser_download_url": format!("{base_url}/downloads/{asset_name}"),
        }));
    }
    assets.push(serde_json::json!({
        "name": "tdln_checksums.txt",
        "browser_download_url": format!("{base_url}/downloads/tdln_checksums.txt"),
    }));
    if faults.include_signature && !faults.omit_signature_asset {
        if !faults.use_asc_only {
            assets.push(serde_json::json!({
                "name": "tdln_checksums.txt.sig",
                "browser_download_url": format!("{base_url}/downloads/tdln_checksums.txt.sig"),
            }));
        }
        assets.push(serde_json::json!({
            "name": "tdln_checksums.txt.asc",
            "browser_download_url": format!("{base_url}/downloads/tdln_checksums.txt.asc"),
        }));
    }
    serde_json::json!({
        "tag_name": tag_name,
        "draft": draft,
        "prerelease": prerelease,
        "assets": assets,
    })
}

fn json_resp(json: &serde_json::Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(json.to_string())))
        .unwrap_or_else(|_| text_resp(StatusCode::INTERNAL_SERVER_ERROR, "resp build failed"))
}

fn text_resp(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .body(Full::new(Bytes::from(msg.to_string())))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

fn build_targz_archive(bin_name: &str, payload: &[u8], faults: &MockUpdateFaults) -> Vec<u8> {
    let gz = GzEncoder::new(Vec::new(), Compression::fast());
    let mut tar_builder = tar::Builder::new(gz);

    if faults.symlink_entry {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        let _ = tar_builder.append_link(&mut header, "evil_link", "/etc/passwd");
    }

    let entry_name = faults.traversal_entry_name.as_deref().unwrap_or(bin_name);
    let mut header = tar::Header::new_gnu();
    header.set_size(payload.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    let _ = header.set_path(entry_name);
    if faults.traversal_entry_name.is_some() {
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(payload.len() as u64);
        hdr.set_mode(0o755);
        let name_bytes = entry_name.as_bytes();
        let copy_len = name_bytes.len().min(100);
        hdr.as_gnu_mut().expect("gnu header").name[..copy_len]
            .copy_from_slice(&name_bytes[..copy_len]);
        hdr.set_cksum();
        let _ = tar_builder.append(&hdr, payload);
    } else {
        let _ = tar_builder.append_data(&mut header, entry_name, payload);
    }

    let gz_done = tar_builder.into_inner().expect("tar finish");
    gz_done.finish().expect("gzip finish")
}

fn build_zip_archive(bin_name: &str, payload: &[u8], faults: &MockUpdateFaults) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o755);

        if faults.symlink_entry {
            let _ = zw.add_symlink("evil_link", "/etc/passwd", opts);
        }

        let entry_name = faults.traversal_entry_name.as_deref().unwrap_or(bin_name);
        let _ = zw.start_file(entry_name, opts);
        let _ = zw.write_all(payload);
        let _ = zw.finish();
    }
    buf.into_inner()
}

/// `(archive, binary)` pairs built by the release matrix in `.github/workflows/release.yml`,
/// the source of truth that the update service and this mock are tested against.
pub fn release_workflow_assets() -> BTreeSet<(String, String)> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../.github/workflows/release.yml"
    );
    let raw = std::fs::read_to_string(path).expect("release.yml must be readable");
    let mut pairs = BTreeSet::new();
    let mut pending_asset: Option<String> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("asset:") {
            pending_asset = Some(value.trim().to_string());
        } else if let Some(value) = trimmed.strip_prefix("bin:")
            && let Some(asset) = pending_asset.take()
        {
            pairs.insert((asset, value.trim().to_string()));
        }
    }
    pairs
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{SUPPORTED_ASSETS, release_workflow_assets};

    #[test]
    fn supported_assets_match_release_workflow_matrix() {
        let assets_pairs: BTreeSet<(String, String)> = SUPPORTED_ASSETS
            .iter()
            .map(|(archive, binary)| (archive.to_string(), binary.to_string()))
            .collect();
        assert_eq!(assets_pairs, release_workflow_assets());
    }
}
