use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, Write};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use ring::signature::{ED25519, UnparsedPublicKey};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tar::Archive;
use tdl_core::validate_path_segment;
use tdl_protocol::ProxyConfig;
use tempfile::NamedTempFile;
use url::Url;
use zip::ZipArchive;

use crate::cancel::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};

pub const UPDATE_REPO_OWNER: &str = "beautifulrem";
pub const UPDATE_REPO_NAME: &str = "tdl-next";
pub const DEFAULT_UPDATE_BASE_URL: &str = "https://api.github.com";
pub const CHECKSUM_ASSET_NAME: &str = "tdl_checksums.txt";
pub const SIG_ASSET_NAME: &str = "tdl_checksums.txt.sig";
pub const ASC_ASSET_NAME: &str = "tdl_checksums.txt.asc";

const MAX_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 1024 * 1024;
const MAX_SIG_BYTES: usize = 16 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_BINARY_BYTES: u64 = 256 * 1024 * 1024;

const ED25519_SPKI_PREFIX: &[u8] = &[
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Ed25519 public key formats accepted by `services::update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePublicKey {
    Raw32([u8; 32]),
    Base64(String),
    SpkiPem(String),
}

impl UpdatePublicKey {
    /// Decodes this key into raw 32-byte Ed25519 public key material.
    pub fn to_raw_32(&self) -> Result<[u8; 32], EngineError> {
        match self {
            Self::Raw32(bytes) => Ok(*bytes),
            Self::Base64(b64) => {
                let raw = STANDARD.decode(b64.trim()).map_err(|e| {
                    EngineError::InvalidInput(format!("invalid base64 Ed25519 public key: {e}"))
                })?;
                if raw.len() != 32 {
                    return Err(EngineError::InvalidInput(format!(
                        "Ed25519 public key must be 32 bytes, got {}",
                        raw.len()
                    )));
                }
                let mut out = [0u8; 32];
                out.copy_from_slice(&raw);
                Ok(out)
            }
            Self::SpkiPem(pem) => {
                let der = decode_pem_block(pem, "PUBLIC KEY")?;
                if der.len() == 44 && der.starts_with(ED25519_SPKI_PREFIX) {
                    let mut out = [0u8; 32];
                    out.copy_from_slice(&der[12..44]);
                    Ok(out)
                } else {
                    Err(EngineError::InvalidInput(
                        "invalid Ed25519 SPKI PEM public key".to_string(),
                    ))
                }
            }
        }
    }
}

/// Options controlling `check_update` and `apply_update`.
#[derive(Clone, Default)]
pub struct UpdateOptions {
    pub target_version: Option<String>,
    pub force: bool,
    pub current_version: Option<String>,
    pub base_url: Option<String>,
    pub target_executable: Option<PathBuf>,
    pub signing_public_key: Option<UpdatePublicKey>,
    pub require_signature: bool,
    pub github_token: Option<String>,
}

impl std::fmt::Debug for UpdateOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateOptions")
            .field("target_version", &self.target_version)
            .field("force", &self.force)
            .field("current_version", &self.current_version)
            .field("base_url", &self.base_url)
            .field("target_executable", &self.target_executable)
            .field("has_signing_key", &self.signing_public_key.is_some())
            .field("require_signature", &self.require_signature)
            .field("has_github_token", &self.github_token.is_some())
            .finish()
    }
}

/// Result of checking GitHub Releases for a newer `beautifulrem/tdl-next` build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub asset_name: String,
    pub asset_url: String,
    pub checksum_url: String,
    pub signature_url: Option<String>,
    pub update_available: bool,
    pub forced: bool,
}

/// Result of applying a verified self-update binary swap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateApplyResult {
    pub check: UpdateCheckResult,
    pub updated: bool,
    pub binary_path: PathBuf,
    pub sha256_hex: String,
    pub signature_verified: bool,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionCompare {
    UpdateAvailable,
    UpToDate,
    UnknownCurrent,
}

/// Maps `(os, arch)` to `(release_archive_name, inner_binary_name)`.
pub fn asset_name_for(os: &str, arch: &str) -> Result<(&'static str, &'static str), EngineError> {
    match (os, arch) {
        ("macos", "aarch64") => Ok(("tdl_MacOS_arm64.tar.gz", "tdl")),
        ("macos", "x86_64") => Ok(("tdl_MacOS_64bit.tar.gz", "tdl")),
        ("linux", "x86_64") => Ok(("tdl_Linux_64bit.tar.gz", "tdl")),
        ("linux", "aarch64") => Ok(("tdl_Linux_arm64.tar.gz", "tdl")),
        ("linux", "x86") => Ok(("tdl_Linux_32bit.tar.gz", "tdl")),
        ("linux", "riscv64") => Ok(("tdl_Linux_riscv64.tar.gz", "tdl")),
        ("linux", "loongarch64") => Ok(("tdl_Linux_loong64.tar.gz", "tdl")),
        ("windows", "x86_64") => Ok(("tdl_Windows_64bit.zip", "tdl.exe")),
        ("windows", "x86") => Ok(("tdl_Windows_32bit.zip", "tdl.exe")),
        ("windows", "aarch64") => Ok(("tdl_Windows_arm64.zip", "tdl.exe")),
        _ => Err(EngineError::InvalidInput(format!(
            "unsupported platform for self-update: {os}/{arch}"
        ))),
    }
}

/// Compares `current` vs `target` semver versions (ignoring optional leading `'v'`).
pub fn compare_update_versions(current: &str, target: &str) -> Result<VersionCompare, EngineError> {
    let target_clean = target.trim().trim_start_matches('v');
    let target_ver = semver::Version::parse(target_clean).map_err(|e| {
        EngineError::Protocol(format!("invalid release tag semver '{target}': {e}"))
    })?;

    let cur_clean = current.trim().trim_start_matches('v');
    let Ok(cur_ver) = semver::Version::parse(cur_clean) else {
        return Ok(VersionCompare::UnknownCurrent);
    };

    if cur_ver < target_ver {
        Ok(VersionCompare::UpdateAvailable)
    } else {
        Ok(VersionCompare::UpToDate)
    }
}

/// Parses `tdl_checksums.txt` (`<64-hex>  [*]<filename>`).
pub fn parse_checksums_txt(raw: &str) -> Result<HashMap<String, String>, EngineError> {
    let mut map = HashMap::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(file_token) = parts.next() else {
            return Err(EngineError::Integrity(format!(
                "malformed checksum line {} in {CHECKSUM_ASSET_NAME}",
                idx + 1
            )));
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(EngineError::Integrity(format!(
                "invalid SHA-256 hex digest on line {} of {CHECKSUM_ASSET_NAME}",
                idx + 1
            )));
        }
        let filename = file_token.strip_prefix('*').unwrap_or(file_token);
        if filename.is_empty() {
            return Err(EngineError::Integrity(format!(
                "missing filename on line {} of {CHECKSUM_ASSET_NAME}",
                idx + 1
            )));
        }
        map.insert(filename.to_string(), hash.to_ascii_lowercase());
    }
    Ok(map)
}

pub(crate) async fn check_update(
    engine: &EngineHandle,
    opts: UpdateOptions,
    cancel: &CancelToken,
) -> Result<UpdateCheckResult, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let has_custom_base = has_custom_update_base(engine, opts.base_url.as_deref());
    let client = build_update_http_client(engine, has_custom_base)?;
    check_update_with_client(engine, &client, &opts, cancel).await
}

async fn check_update_with_client(
    engine: &EngineHandle,
    client: &reqwest::Client,
    opts: &UpdateOptions,
    cancel: &CancelToken,
) -> Result<UpdateCheckResult, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }

    let (asset_name, _) = asset_name_for(std::env::consts::OS, std::env::consts::ARCH)?;
    let release_url = build_release_url(
        engine,
        opts.base_url.as_deref(),
        opts.target_version.as_deref(),
    )?;
    let token = opts
        .github_token
        .clone()
        .or_else(|| std::env::var("GITHUB_TOKEN").ok().filter(|s| !s.is_empty()));

    let release = match fetch_release_metadata::<GithubRelease>(
        client,
        &release_url,
        token.as_deref(),
        cancel,
    )
    .await
    {
        // `/releases/latest` skips pre-releases, so it 404s until a stable release exists.
        // Without an explicit `--version`, fall back to the newest published (non-draft) release.
        Err(EngineError::NotFound(_)) if opts.target_version.is_none() => {
            let list_url = build_release_list_url(engine, opts.base_url.as_deref())?;
            let releases = fetch_release_metadata::<Vec<GithubRelease>>(
                client,
                &list_url,
                token.as_deref(),
                cancel,
            )
            .await?;
            select_newest_release(releases).ok_or_else(|| {
                EngineError::NotFound(format!(
                    "no published releases found for {UPDATE_REPO_OWNER}/{UPDATE_REPO_NAME}"
                ))
            })?
        }
        other => other?,
    };
    let current_version = opts
        .current_version
        .clone()
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());

    let cmp = compare_update_versions(&current_version, &release.tag_name)?;
    let update_available = matches!(
        cmp,
        VersionCompare::UpdateAvailable | VersionCompare::UnknownCurrent
    );

    let asset = release
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| {
            EngineError::NotFound(format!(
                "release '{}' missing asset '{asset_name}'",
                release.tag_name
            ))
        })?;
    let checksum = release
        .assets
        .iter()
        .find(|a| a.name == CHECKSUM_ASSET_NAME)
        .ok_or_else(|| {
            EngineError::NotFound(format!(
                "release '{}' missing checksum asset '{CHECKSUM_ASSET_NAME}'",
                release.tag_name
            ))
        })?;
    let sig_asset = release
        .assets
        .iter()
        .find(|a| a.name == SIG_ASSET_NAME)
        .or_else(|| release.assets.iter().find(|a| a.name == ASC_ASSET_NAME));

    Ok(UpdateCheckResult {
        current_version,
        latest_version: release.tag_name,
        asset_name: asset_name.to_string(),
        asset_url: asset.browser_download_url.clone(),
        checksum_url: checksum.browser_download_url.clone(),
        signature_url: sig_asset.map(|a| a.browser_download_url.clone()),
        update_available,
        forced: opts.force,
    })
}

pub(crate) async fn apply_update(
    engine: &EngineHandle,
    opts: UpdateOptions,
    cancel: &CancelToken,
) -> Result<UpdateApplyResult, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }

    let target_exe_opt = opts.target_executable.clone();
    let (exe_path, parent_dir) = tokio::task::spawn_blocking(move || {
        resolve_and_preflight_executable(target_exe_opt.as_deref())
    })
    .await
    .map_err(|e| EngineError::Io(format!("preflight executable task panicked: {e}")))??;

    let has_custom_base = has_custom_update_base(engine, opts.base_url.as_deref());
    let client = build_update_http_client(engine, has_custom_base)?;
    let check = check_update_with_client(engine, &client, &opts, cancel).await?;

    if !check.update_available && !opts.force {
        return Ok(UpdateApplyResult {
            check,
            updated: false,
            binary_path: exe_path,
            sha256_hex: String::new(),
            signature_verified: false,
        });
    }

    let checksums_url = parse_and_validate_asset_url(&check.checksum_url, has_custom_base)?;
    let checksums_bytes =
        download_bounded_bytes(&client, &checksums_url, MAX_CHECKSUM_BYTES, cancel).await?;

    let signature_verified = verify_release_signature(
        engine,
        &client,
        &checksums_bytes,
        check.signature_url.as_deref(),
        opts.signing_public_key.as_ref(),
        opts.require_signature,
        has_custom_base,
        cancel,
    )
    .await?;

    let checksums_str = std::str::from_utf8(&checksums_bytes)
        .map_err(|_| EngineError::Integrity(format!("{CHECKSUM_ASSET_NAME} is not valid UTF-8")))?;
    let checksums = parse_checksums_txt(checksums_str)?;
    let expected_sha256 = checksums.get(&check.asset_name).ok_or_else(|| {
        EngineError::Integrity(format!(
            "{CHECKSUM_ASSET_NAME} missing digest for '{}'",
            check.asset_name
        ))
    })?;

    let asset_url = parse_and_validate_asset_url(&check.asset_url, has_custom_base)?;

    let parent_for_tmp = parent_dir.clone();
    let mut archive_tmp = tokio::task::spawn_blocking(move || {
        NamedTempFile::new_in(&parent_for_tmp)
            .map_err(|e| EngineError::from_io_with_path(parent_for_tmp.display().to_string(), e))
    })
    .await
    .map_err(|e| EngineError::Io(format!("create temp archive task panicked: {e}")))??;

    let actual_sha256 = stream_download_and_hash(
        &client,
        &asset_url,
        archive_tmp.as_file_mut(),
        MAX_ARCHIVE_BYTES,
        cancel,
    )
    .await?;

    if !constant_time_eq_ascii(&actual_sha256, expected_sha256) {
        return Err(EngineError::Integrity(format!(
            "SHA-256 mismatch for '{}': expected {expected_sha256}, got {actual_sha256}",
            check.asset_name
        )));
    }

    let (_, bin_name) = asset_name_for(std::env::consts::OS, std::env::consts::ARCH)?;
    let asset_name_owned = check.asset_name.clone();
    let exe_for_swap = exe_path.clone();
    let parent_for_swap = parent_dir.clone();

    tokio::task::spawn_blocking(move || -> Result<(), EngineError> {
        archive_tmp.as_file_mut().rewind().map_err(|e| {
            EngineError::from_io_with_path(archive_tmp.path().display().to_string(), e)
        })?;
        let mut staged_bin = NamedTempFile::new_in(&parent_for_swap).map_err(|e| {
            EngineError::from_io_with_path(parent_for_swap.display().to_string(), e)
        })?;

        if asset_name_owned.ends_with(".zip") {
            extract_binary_from_zip(archive_tmp.as_file(), bin_name, staged_bin.as_file_mut())?;
        } else if asset_name_owned.ends_with(".tar.gz") {
            extract_binary_from_targz(archive_tmp.as_file(), bin_name, staged_bin.as_file_mut())?;
        } else {
            return Err(EngineError::InvalidInput(format!(
                "unsupported update archive format '{asset_name_owned}'"
            )));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            staged_bin
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o755))
                .map_err(|e| {
                    EngineError::from_io_with_path(staged_bin.path().display().to_string(), e)
                })?;
        }
        staged_bin.as_file().sync_all().map_err(|e| {
            EngineError::from_io_with_path(staged_bin.path().display().to_string(), e)
        })?;

        swap_executable_atomically(staged_bin, &exe_for_swap, &parent_for_swap)
    })
    .await
    .map_err(|e| EngineError::Io(format!("update archive extract/swap task panicked: {e}")))??;

    Ok(UpdateApplyResult {
        check,
        updated: true,
        binary_path: exe_path,
        sha256_hex: actual_sha256,
        signature_verified,
    })
}

fn has_custom_update_base(engine: &EngineHandle, override_base: Option<&str>) -> bool {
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

fn parse_and_validate_asset_url(raw: &str, allow_custom_base: bool) -> Result<Url, EngineError> {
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

fn build_update_http_client(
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

    let mut root_store = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = root_store.add(cert);
    }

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
        custom_pem = Some(std::fs::read(ca_path).map_err(|e| {
            EngineError::InvalidInput(format!(
                "failed to read custom CA PEM '{}': {e}",
                ca_path.display()
            ))
        })?);
    }
    if let Some(pem_bytes) = custom_pem {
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
    }

    if root_store.is_empty() {
        return Err(EngineError::Protocol(
            "no trusted TLS root certificates available for self-update".to_string(),
        ));
    }

    let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| EngineError::Protocol(format!("rustls TLS version setup failed: {e}")))?
    .with_root_certificates(root_store)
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
        .use_preconfigured_tls(tls_cfg)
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

fn build_release_url(
    engine: &EngineHandle,
    override_base: Option<&str>,
    tag: Option<&str>,
) -> Result<Url, EngineError> {
    let base_trimmed = resolve_update_base(engine, override_base)?;

    let endpoint = match tag {
        Some(raw_tag) => {
            let validated_tag = validate_release_tag(raw_tag)?;
            format!(
                "{base_trimmed}/repos/{UPDATE_REPO_OWNER}/{UPDATE_REPO_NAME}/releases/tags/{validated_tag}"
            )
        }
        None => {
            format!("{base_trimmed}/repos/{UPDATE_REPO_OWNER}/{UPDATE_REPO_NAME}/releases/latest")
        }
    };
    Url::parse(&endpoint)
        .map_err(|e| EngineError::InvalidInput(format!("invalid release URL '{endpoint}': {e}")))
}

fn build_release_list_url(
    engine: &EngineHandle,
    override_base: Option<&str>,
) -> Result<Url, EngineError> {
    let base_trimmed = resolve_update_base(engine, override_base)?;
    let endpoint =
        format!("{base_trimmed}/repos/{UPDATE_REPO_OWNER}/{UPDATE_REPO_NAME}/releases?per_page=30");
    Url::parse(&endpoint)
        .map_err(|e| EngineError::InvalidInput(format!("invalid release URL '{endpoint}': {e}")))
}

/// Picks the highest-semver non-draft release (pre-releases included); tags that are not
/// valid semver are ignored.
fn select_newest_release(releases: Vec<GithubRelease>) -> Option<GithubRelease> {
    releases
        .into_iter()
        .filter(|r| !r.draft)
        .filter_map(|r| {
            let ver = semver::Version::parse(r.tag_name.trim().trim_start_matches('v')).ok()?;
            Some((ver, r))
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, r)| r)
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

async fn fetch_release_metadata<T: serde::de::DeserializeOwned>(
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

async fn download_bounded_bytes(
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

async fn stream_download_and_hash(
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
        out_file.write_all(&chunk)?;
    }
    out_file.flush()?;
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(encode_hex_lower(&digest))
}

#[allow(clippy::too_many_arguments)]
async fn verify_release_signature(
    engine: &EngineHandle,
    client: &reqwest::Client,
    checksums_bytes: &[u8],
    signature_url: Option<&str>,
    signing_key: Option<&UpdatePublicKey>,
    require_signature: bool,
    allow_custom_base: bool,
    cancel: &CancelToken,
) -> Result<bool, EngineError> {
    if require_signature && signing_key.is_none() {
        return Err(EngineError::InvalidInput(
            "require_signature is enabled without a signing_public_key".to_string(),
        ));
    }

    let Some(key) = signing_key else {
        if signature_url.is_some() {
            engine.bus().emit(EngineEvent::LogNotice {
                level: NoticeLevel::Warn,
                task_id: None,
                message: "release provides Ed25519 signature asset, but no signing_public_key is configured; verifying SHA-256 only".to_string(),
            });
        }
        return Ok(false);
    };

    let Some(sig_url_str) = signature_url else {
        return Err(EngineError::Integrity(
            "release missing required Ed25519 signature asset".to_string(),
        ));
    };

    let sig_url = parse_and_validate_asset_url(sig_url_str, allow_custom_base)?;
    let sig_raw = download_bounded_bytes(client, &sig_url, MAX_SIG_BYTES, cancel).await?;
    let sig_64 = decode_signature_bytes(&sig_raw, sig_url_str)?;
    let pk_32 = key.to_raw_32()?;

    UnparsedPublicKey::new(&ED25519, &pk_32)
        .verify(checksums_bytes, &sig_64)
        .map_err(|_| {
            EngineError::Integrity("release Ed25519 signature verification failed".to_string())
        })?;

    Ok(true)
}

fn decode_signature_bytes(raw: &[u8], source_hint: &str) -> Result<[u8; 64], EngineError> {
    if !source_hint.ends_with(".asc") && raw.len() == 64 {
        let mut out = [0u8; 64];
        out.copy_from_slice(raw);
        return Ok(out);
    }

    if let Ok(text) = std::str::from_utf8(raw)
        && text.contains("-----BEGIN TDL ED25519 SIGNATURE-----")
    {
        let decoded = decode_pem_block(text, "TDL ED25519 SIGNATURE")?;
        if decoded.len() != 64 {
            return Err(EngineError::Integrity(format!(
                "armored Ed25519 signature must decode to 64 bytes, got {}",
                decoded.len()
            )));
        }
        let mut out = [0u8; 64];
        out.copy_from_slice(&decoded);
        return Ok(out);
    }

    if raw.len() == 64 {
        let mut out = [0u8; 64];
        out.copy_from_slice(raw);
        return Ok(out);
    }

    Err(EngineError::Integrity(format!(
        "invalid Ed25519 signature payload ({} bytes)",
        raw.len()
    )))
}

fn decode_pem_block(pem: &str, label: &str) -> Result<Vec<u8>, EngineError> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start_idx = pem
        .find(&begin)
        .ok_or_else(|| EngineError::InvalidInput(format!("missing '{begin}' marker")))?;
    let after_begin = &pem[start_idx + begin.len()..];
    let end_idx = after_begin
        .find(&end)
        .ok_or_else(|| EngineError::InvalidInput(format!("missing '{end}' marker")))?;
    let body: String = after_begin[..end_idx]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    STANDARD
        .decode(body)
        .map_err(|e| EngineError::InvalidInput(format!("invalid PEM base64 body: {e}")))
}

fn resolve_and_preflight_executable(
    override_exe: Option<&Path>,
) -> Result<(PathBuf, PathBuf), EngineError> {
    let raw_exe = match override_exe {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe()?,
    };

    let parent_raw = raw_exe.parent().ok_or_else(|| {
        EngineError::InvalidInput(format!(
            "executable '{}' has no parent directory",
            raw_exe.display()
        ))
    })?;
    let parent_dir = if parent_raw.as_os_str().is_empty() {
        std::env::current_dir()?
    } else {
        std::fs::canonicalize(parent_raw)
            .map_err(|e| EngineError::from_io_with_path(parent_raw.display().to_string(), e))?
    };

    let file_name = raw_exe.file_name().ok_or_else(|| {
        EngineError::InvalidInput(format!(
            "executable '{}' has no file name",
            raw_exe.display()
        ))
    })?;

    let resolved_exe = if raw_exe.exists() {
        std::fs::canonicalize(&raw_exe)
            .map_err(|e| EngineError::from_io_with_path(raw_exe.display().to_string(), e))?
    } else {
        parent_dir.join(file_name)
    };

    let exe_str = resolved_exe.to_string_lossy();
    if exe_str.contains("/Cellar/") || exe_str.contains("\\Cellar\\") {
        return Err(EngineError::PermissionDenied(format!(
            "self-update is disabled for Homebrew-managed installations ('{exe_str}')"
        )));
    }

    let resolved_parent = resolved_exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or(parent_dir);

    probe_dir_writable(&resolved_parent, file_name)?;

    Ok((resolved_exe, resolved_parent))
}

fn probe_dir_writable(dir: &Path, file_name: &std::ffi::OsStr) -> Result<(), EngineError> {
    let pid = std::process::id();
    let probe_name = format!(".{}.write_probe.{pid}", file_name.to_string_lossy());
    let probe_path = dir.join(probe_name);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    match opts.open(&probe_path) {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe_path);
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(EngineError::from_io_with_path(dir.display().to_string(), e)),
    }
}

/// Extracts `bin_name` from a `.tar.gz` file into `out_file`, rejecting traversal, symlinks,
/// hardlinks, and oversized payloads.
pub fn extract_binary_from_targz(
    archive_file: &File,
    bin_name: &str,
    out_file: &mut File,
) -> Result<(), EngineError> {
    let mut cloned = archive_file.try_clone()?;
    cloned.rewind()?;
    let gz = GzDecoder::new(cloned);
    let mut archive = Archive::new(gz);
    let mut found = false;

    let entries = archive
        .entries()
        .map_err(|e| EngineError::Integrity(format!("invalid tar.gz archive: {e}")))?;

    for entry_res in entries {
        let mut entry =
            entry_res.map_err(|e| EngineError::Integrity(format!("corrupt tar entry: {e}")))?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err(EngineError::UnsafePath(
                "update archive contains forbidden symlink or hardlink entry".to_string(),
            ));
        }

        let path = entry
            .path()
            .map_err(|e| EngineError::UnsafePath(format!("invalid tar entry path: {e}")))?;
        let single_name = validate_archive_entry_path(&path)?;

        if !entry_type.is_file() {
            continue;
        }
        if single_name.as_deref() == Some(bin_name) {
            if found {
                return Err(EngineError::Integrity(format!(
                    "archive contains duplicate '{bin_name}' entries"
                )));
            }
            copy_bounded(&mut entry, out_file, MAX_BINARY_BYTES)?;
            found = true;
        }
    }

    if !found {
        return Err(EngineError::NotFound(format!(
            "binary '{bin_name}' not found in tar.gz archive"
        )));
    }
    Ok(())
}

/// Extracts `bin_name` from a `.zip` file into `out_file`, rejecting traversal, symlinks,
/// and oversized payloads.
pub fn extract_binary_from_zip(
    archive_file: &File,
    bin_name: &str,
    out_file: &mut File,
) -> Result<(), EngineError> {
    let mut cloned = archive_file.try_clone()?;
    cloned.rewind()?;
    let mut archive = ZipArchive::new(cloned)
        .map_err(|e| EngineError::Integrity(format!("invalid zip archive: {e}")))?;
    let mut found = false;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| EngineError::Integrity(format!("corrupt zip entry: {e}")))?;

        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|m| (m & 0o170_000) == 0o120_000)
        {
            return Err(EngineError::UnsafePath(
                "update zip archive contains forbidden symlink entry".to_string(),
            ));
        }

        let entry_name = entry
            .name()
            .map_err(|e| EngineError::UnsafePath(format!("invalid zip entry name: {e}")))?;
        let single_name = validate_archive_entry_path(Path::new(entry_name.as_ref()))?;
        if entry.is_dir() {
            continue;
        }
        if single_name.as_deref() == Some(bin_name) {
            if found {
                return Err(EngineError::Integrity(format!(
                    "zip archive contains duplicate '{bin_name}' entries"
                )));
            }
            if entry.size() > MAX_BINARY_BYTES {
                return Err(EngineError::Integrity(format!(
                    "zip entry '{bin_name}' declares size {} exceeding limit",
                    entry.size()
                )));
            }
            copy_bounded(&mut entry, out_file, MAX_BINARY_BYTES)?;
            found = true;
        }
    }

    if !found {
        return Err(EngineError::NotFound(format!(
            "binary '{bin_name}' not found in zip archive"
        )));
    }
    Ok(())
}

fn validate_archive_entry_path(path: &Path) -> Result<Option<String>, EngineError> {
    let raw = path.to_string_lossy();
    if raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        return Err(EngineError::UnsafePath(format!(
            "forbidden archive entry path '{raw}'"
        )));
    }

    let mut normal_segments = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    EngineError::UnsafePath(format!("non-UTF-8 archive entry '{raw}'"))
                })?;
                validate_path_segment(s)?;
                normal_segments.push(s.to_string());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(EngineError::UnsafePath(format!(
                    "path traversal in archive entry '{raw}'"
                )));
            }
        }
    }

    if normal_segments.len() == 1 {
        Ok(normal_segments.pop())
    } else {
        Ok(None)
    }
}

fn copy_bounded<R: Read>(
    reader: &mut R,
    out_file: &mut File,
    max_bytes: u64,
) -> Result<(), EngineError> {
    let mut limited = reader.take(max_bytes.saturating_add(1));
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(EngineError::Integrity(format!(
                "extracted binary exceeds size limit of {max_bytes} bytes"
            )));
        }
        out_file.write_all(&buf[..n])?;
    }
    out_file.flush()?;
    Ok(())
}

fn swap_executable_atomically(
    staged: NamedTempFile,
    target: &Path,
    parent_dir: &Path,
) -> Result<(), EngineError> {
    #[cfg(not(windows))]
    {
        staged
            .persist(target)
            .map_err(|e| EngineError::from_io_with_path(target.display().to_string(), e.error))?;
        if let Ok(dir) = File::open(parent_dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        let _ = parent_dir;
        let mut old_os = target.as_os_str().to_os_string();
        old_os.push(".old");
        let old_path = PathBuf::from(old_os);
        let _ = std::fs::remove_file(&old_path);
        let staged_path = staged.into_temp_path();
        if target.exists() {
            std::fs::rename(target, &old_path)
                .map_err(|e| EngineError::from_io_with_path(target.display().to_string(), e))?;
        }
        if let Err(e) = std::fs::rename(&staged_path, target) {
            if old_path.exists() {
                let _ = std::fs::rename(&old_path, target);
            }
            return Err(EngineError::from_io_with_path(
                target.display().to_string(),
                e,
            ));
        }
        let _ = std::fs::remove_file(&old_path);
        Ok(())
    }
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn constant_time_eq_ascii(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod release_selection_tests {
    use super::{GithubRelease, select_newest_release};

    fn rel(tag: &str, draft: bool) -> GithubRelease {
        GithubRelease {
            tag_name: tag.to_string(),
            draft,
            assets: Vec::new(),
        }
    }

    #[test]
    fn picks_highest_semver_including_prereleases() {
        let picked = select_newest_release(vec![
            rel("v0.1.0-rc.1", false),
            rel("v0.1.0-rc.2", false),
            rel("v0.0.9", false),
        ])
        .map(|r| r.tag_name);
        assert_eq!(picked.as_deref(), Some("v0.1.0-rc.2"));
    }

    #[test]
    fn skips_drafts_and_non_semver_tags() {
        let picked = select_newest_release(vec![
            rel("v9.0.0", true),
            rel("nightly", false),
            rel("v0.1.0-rc.1", false),
        ])
        .map(|r| r.tag_name);
        assert_eq!(picked.as_deref(), Some("v0.1.0-rc.1"));
    }

    #[test]
    fn empty_or_all_drafts_yields_none() {
        assert!(select_newest_release(Vec::new()).is_none());
        assert!(select_newest_release(vec![rel("v1.0.0", true)]).is_none());
    }
}
