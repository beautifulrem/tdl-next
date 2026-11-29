use std::fs::File;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::StreamExt;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject as _;
use sha2::{Digest as _, Sha256};
use tdl_protocol::{ProxyConfig, encode_hex_lower};
use tokio::io::AsyncWriteExt;
use url::Url;

use super::{DEFAULT_UPDATE_BASE_URL, MAX_RELEASE_JSON_BYTES, UPDATE_REPO_NAME, UPDATE_REPO_OWNER};
use crate::cancel::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;

pub(super) fn has_custom_update_base(engine: &EngineHandle, override_base: Option<&str>) -> bool {
    override_base.is_some_and(|s| !s.trim().is_empty())
        || engine.config().test_harness.update_base_url.is_some()
        || engine.config().app.update_base_url.is_some()
}

fn is_disallowed_update_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return true;
    };
    let clean = host.trim_matches(['[', ']']);
    if clean.eq_ignore_ascii_case("localhost") || clean.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_unicast_link_local()
                    || v6.is_unique_local()
                    || v6
                        .to_ipv4_mapped()
                        .is_some_and(|v4| v4.is_loopback() || v4.is_private() || v4.is_link_local())
            }
        };
    }
    false
}

pub(super) fn parse_and_validate_asset_url(
    raw: &str,
    allow_custom_base: bool,
) -> Result<Url, EngineError> {
    let url = Url::parse(raw)
        .map_err(|e| EngineError::Protocol(format!("invalid release asset URL '{raw}': {e}")))?;
    if !allow_custom_base {
        if url.scheme() != "https" {
            return Err(EngineError::Protocol(format!(
                "refusing non-HTTPS release asset URL '{url}'"
            )));
        }
        if is_disallowed_update_host(&url) {
            return Err(EngineError::Protocol(format!(
                "refusing private/loopback release asset URL '{url}'"
            )));
        }
    }
    Ok(url)
}

static UPDATE_NATIVE_ROOTS: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();

fn init_update_native_roots() -> Arc<rustls::RootCertStore> {
    Arc::clone(UPDATE_NATIVE_ROOTS.get_or_init(|| {
        let mut store = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = store.add(cert);
        }
        Arc::new(store)
    }))
}

async fn load_update_native_roots() -> Result<Arc<rustls::RootCertStore>, EngineError> {
    if let Some(cached) = UPDATE_NATIVE_ROOTS.get() {
        return Ok(Arc::clone(cached));
    }
    tokio::task::spawn_blocking(init_update_native_roots)
        .await
        .map_err(|e| EngineError::Io(format!("native TLS root loader panicked: {e}")))
}

pub(super) async fn build_update_http_client(
    engine: &EngineHandle,
    allow_custom_base: bool,
) -> Result<reqwest::Client, EngineError> {
    let app = &engine.config().app;

    if let ProxyConfig::HttpConnect {
        tls: true,
        tls_verify: false,
        ..
    } = app.proxy
    {
        return Err(EngineError::InvalidInput(
            "disabling TLS verification for HTTPS proxy is forbidden".to_string(),
        ));
    }

    let native_roots = load_update_native_roots().await?;

    let mut custom_pem: Option<Vec<u8>> = match &app.proxy {
        ProxyConfig::HttpConnect {
            custom_ca_pem: Some(pem),
            ..
        } => Some(pem.clone()),
        _ => None,
    };
    if custom_pem.is_none()
        && let Some(ref ca_path) = app.custom_ca_pem_path
    {
        let ca_path_owned = ca_path.clone();
        custom_pem = Some(tokio::fs::read(&ca_path_owned).await.map_err(|e| {
            EngineError::InvalidInput(format!(
                "failed to read custom CA PEM '{}': {e}",
                ca_path_owned.display()
            ))
        })?);
    }
    let root_store_arc: Arc<rustls::RootCertStore> = if let Some(pem_bytes) = custom_pem {
        let mut root_store = (*native_roots).clone();
        let mut added = 0usize;
        for cert_res in CertificateDer::pem_slice_iter(&pem_bytes) {
            let cert = cert_res.map_err(|e| {
                EngineError::InvalidInput(format!("invalid custom CA PEM certificate: {e}"))
            })?;
            root_store.add(cert).map_err(|e| {
                EngineError::InvalidInput(format!("failed to trust custom CA certificate: {e}"))
            })?;
            added += 1;
        }
        if added == 0 {
            return Err(EngineError::InvalidInput(
                "custom CA PEM contained zero certificates".to_string(),
            ));
        }
        Arc::new(root_store)
    } else {
        native_roots
    };

    if root_store_arc.is_empty() {
        return Err(EngineError::Protocol(
            "no trusted TLS root certificates available for self-update".to_string(),
        ));
    }

    let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| EngineError::Protocol(format!("rustls TLS version setup failed: {e}")))?
    .with_root_certificates(root_store_arc)
    .with_no_client_auth();

    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many HTTP redirects during self-update");
        }
        if attempt
            .previous()
            .last()
            .is_some_and(|prev| prev.scheme() == "https")
            && attempt.url().scheme() != "https"
        {
            return attempt.error("refusing HTTPS to HTTP redirect downgrade");
        }
        if !allow_custom_base {
            if attempt.url().scheme() != "https" {
                return attempt.error("refusing non-HTTPS redirect target during self-update");
            }
            if is_disallowed_update_host(attempt.url()) {
                return attempt.error("refusing redirect to loopback or private host");
            }
        }
        attempt.follow()
    });

    let mut builder = reqwest::Client::builder()
        .user_agent(format!("tdl-next/{}", env!("CARGO_PKG_VERSION")))
        .tls_backend_preconfigured(tls_cfg)
        .redirect(redirect_policy)
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(600));

    match &app.proxy {
        ProxyConfig::Direct => {
            builder = builder.no_proxy();
        }
        ProxyConfig::Socks5 {
            host,
            port,
            username,
            password,
            remote_dns,
        } => {
            let scheme = if *remote_dns { "socks5h" } else { "socks5" };
            let url = format_proxy_url(scheme, host, *port);
            let mut proxy = reqwest::Proxy::all(&url)
                .map_err(|e| EngineError::InvalidInput(format!("invalid SOCKS5 proxy URL: {e}")))?;
            if let Some(user) = username {
                proxy = proxy.basic_auth(user, password.as_deref().unwrap_or(""));
            }
            builder = builder.proxy(proxy);
        }
        ProxyConfig::HttpConnect {
            host,
            port,
            username,
            password,
            tls,
            ..
        } => {
            let scheme = if *tls { "https" } else { "http" };
            let url = format_proxy_url(scheme, host, *port);
            let mut proxy = reqwest::Proxy::all(&url)
                .map_err(|e| EngineError::InvalidInput(format!("invalid HTTP proxy URL: {e}")))?;
            if let Some(user) = username {
                proxy = proxy.basic_auth(user, password.as_deref().unwrap_or(""));
            }
            builder = builder.proxy(proxy);
        }
    }

    builder
        .build()
        .map_err(|e| EngineError::Protocol(format!("failed to construct HTTP client: {e}")))
}

fn format_proxy_url(scheme: &str, host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

pub(super) fn build_release_url(
    engine: &EngineHandle,
    override_base: Option<&str>,
    tag: Option<&str>,
) -> Result<Url, EngineError> {
    let base_trimmed = resolve_update_base(engine, override_base)?;

    let endpoint = match tag {
        Some(raw_tag) => {
            let validated_tag = validate_release_tag(raw_tag)?;
            // Release tags for this repository are `v`-prefixed; accept bare versions too.
            let normalized_tag = if validated_tag.starts_with('v') {
                validated_tag.to_string()
            } else {
                format!("v{validated_tag}")
            };
            format!(
                "{base_trimmed}/repos/{UPDATE_REPO_OWNER}/{UPDATE_REPO_NAME}/releases/tags/{normalized_tag}"
            )
        }
        None => {
            format!("{base_trimmed}/repos/{UPDATE_REPO_OWNER}/{UPDATE_REPO_NAME}/releases/latest")
        }
    };
    Url::parse(&endpoint)
        .map_err(|e| EngineError::InvalidInput(format!("invalid release URL '{endpoint}': {e}")))
}

pub(super) fn build_release_list_url(
    engine: &EngineHandle,
    override_base: Option<&str>,
) -> Result<Url, EngineError> {
    let base_trimmed = resolve_update_base(engine, override_base)?;
    let endpoint =
        format!("{base_trimmed}/repos/{UPDATE_REPO_OWNER}/{UPDATE_REPO_NAME}/releases?per_page=30");
    Url::parse(&endpoint)
        .map_err(|e| EngineError::InvalidInput(format!("invalid release URL '{endpoint}': {e}")))
}

fn resolve_update_base<'a>(
    engine: &'a EngineHandle,
    override_base: Option<&'a str>,
) -> Result<&'a str, EngineError> {
    let raw_base = override_base
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(engine.config().test_harness.update_base_url.as_deref())
        .or(engine.config().app.update_base_url.as_deref())
        .unwrap_or(DEFAULT_UPDATE_BASE_URL);

    let parsed = Url::parse(raw_base).map_err(|e| {
        EngineError::InvalidInput(format!("invalid update base URL '{raw_base}': {e}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(EngineError::InvalidInput(format!(
            "update base URL must be http(s) with a host, got '{raw_base}'"
        )));
    }
    Ok(raw_base.trim_end_matches('/'))
}

fn validate_release_tag(raw: &str) -> Result<&str, EngineError> {
    let tag = raw.trim();
    if tag.is_empty()
        || tag.contains("..")
        || tag.chars().any(|c| {
            c == '/'
                || c == '\\'
                || c == '?'
                || c == '#'
                || c == '%'
                || c.is_whitespace()
                || c.is_control()
        })
    {
        return Err(EngineError::InvalidInput(format!(
            "invalid release tag '{raw}'"
        )));
    }
    let semver_part = tag.trim_start_matches('v');
    semver::Version::parse(semver_part).map_err(|e| {
        EngineError::InvalidInput(format!("release tag '{raw}' is not valid semver: {e}"))
    })?;
    Ok(tag)
}

fn should_send_github_token(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("api.github.com"))
}

pub(super) async fn fetch_release_metadata<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &Url,
    github_token: Option<&str>,
    cancel: &CancelToken,
) -> Result<T, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let mut req = client
        .get(url.clone())
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .timeout(Duration::from_secs(30));

    if should_send_github_token(url)
        && let Some(tok) = github_token.filter(|t| !t.trim().is_empty())
    {
        req = req.bearer_auth(tok.trim());
    }

    let resp = tokio::select! {
        r = req.send() => r.map_err(|e| EngineError::Protocol(format!("update metadata request failed: {e}")))?,
        () = cancel.cancelled() => return Err(EngineError::Canceled),
    };

    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(EngineError::NotFound(format!("release not found at {url}")));
    }
    if !status.is_success() {
        return Err(EngineError::Protocol(format!(
            "update metadata request returned HTTP {status}"
        )));
    }

    let body = read_bounded_response(resp, MAX_RELEASE_JSON_BYTES, cancel).await?;
    serde_json::from_slice::<T>(&body)
        .map_err(|e| EngineError::Protocol(format!("invalid release metadata JSON: {e}")))
}

pub(super) async fn download_bounded_bytes(
    client: &reqwest::Client,
    url: &Url,
    max_bytes: usize,
    cancel: &CancelToken,
) -> Result<Vec<u8>, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let req = client.get(url.clone()).timeout(Duration::from_secs(30));
    let resp = tokio::select! {
        r = req.send() => r.map_err(|e| EngineError::Protocol(format!("download '{url}' failed: {e}")))?,
        () = cancel.cancelled() => return Err(EngineError::Canceled),
    };

    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(EngineError::NotFound(format!("asset not found at {url}")));
    }
    if !status.is_success() {
        return Err(EngineError::Protocol(format!(
            "asset request '{url}' returned HTTP {status}"
        )));
    }
    read_bounded_response(resp, max_bytes, cancel).await
}

async fn read_bounded_response(
    resp: reqwest::Response,
    max_bytes: usize,
    cancel: &CancelToken,
) -> Result<Vec<u8>, EngineError> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(EngineError::Integrity(format!(
            "response size {len} exceeds limit {max_bytes}"
        )));
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    loop {
        let next_item = tokio::select! {
            item = stream.next() => item,
            () = cancel.cancelled() => return Err(EngineError::Canceled),
        };
        let Some(chunk_res) = next_item else {
            break;
        };
        let chunk = chunk_res
            .map_err(|e| EngineError::Protocol(format!("error reading HTTP body: {e}")))?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(EngineError::Integrity(format!(
                "response body exceeded limit of {max_bytes} bytes"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub(super) async fn stream_download_and_hash(
    client: &reqwest::Client,
    url: &Url,
    out_file: &mut File,
    max_bytes: u64,
    cancel: &CancelToken,
) -> Result<String, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let req = client.get(url.clone());
    let resp = tokio::select! {
        r = req.send() => r.map_err(|e| EngineError::Protocol(format!("archive download '{url}' failed: {e}")))?,
        () = cancel.cancelled() => return Err(EngineError::Canceled),
    };

    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(EngineError::NotFound(format!("archive not found at {url}")));
    }
    if !status.is_success() {
        return Err(EngineError::Protocol(format!(
            "archive download '{url}' returned HTTP {status}"
        )));
    }
    if let Some(len) = resp.content_length()
        && len > max_bytes
    {
        return Err(EngineError::Integrity(format!(
            "archive size {len} exceeds limit {max_bytes}"
        )));
    }

    let mut async_file = tokio::fs::File::from_std(out_file.try_clone()?);
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    let mut stream = resp.bytes_stream();
    loop {
        let next_item = tokio::select! {
            item = stream.next() => item,
            () = cancel.cancelled() => return Err(EngineError::Canceled),
        };
        let Some(chunk_res) = next_item else {
            break;
        };
        let chunk =
            chunk_res.map_err(|e| EngineError::Protocol(format!("archive stream error: {e}")))?;
        written = written.saturating_add(chunk.len() as u64);
        if written > max_bytes {
            return Err(EngineError::Integrity(format!(
                "archive stream exceeded limit of {max_bytes} bytes"
            )));
        }
        hasher.update(&chunk);
        async_file.write_all(&chunk).await?;
    }
    async_file.flush().await?;
    let std_file = async_file.into_std().await;
    tokio::task::spawn_blocking(move || std_file.sync_data())
        .await
        .map_err(|e| EngineError::Io(format!("archive fsync task panicked: {e}")))??;
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(encode_hex_lower(&digest))
}
