use std::fs::File;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, SystemTime};

use reqwest::Url;
use sha2::{Digest as _, Sha256};
use tdl_protocol::{ProtocolError, ProxyConfig, build_tls_client_config, encode_hex_lower};

use tdl_core::{AppConfig, read_bounded_ca_pem, redact_url_credentials};

use super::{DEFAULT_UPDATE_BASE_URL, MAX_RELEASE_JSON_BYTES, UPDATE_REPO_NAME, UPDATE_REPO_OWNER};
use crate::CancelToken;
use crate::error::EngineError;

pub(super) fn has_custom_update_base(app: &AppConfig, override_base: Option<&str>) -> bool {
    override_base.is_some_and(|s| !s.trim().is_empty()) || app.update_base_url.is_some()
}

fn is_disallowed_ipv4(v4: Ipv4Addr) -> bool {
    let oct = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || oct[0] == 0
        || (oct[0] == 100 && (oct[1] & 0xc0) == 64) // CGNAT 100.64.0.0/10 (RFC 6598)
        || oct[0] >= 240 // reserved (240.0.0.0/4)
}

fn is_disallowed_update_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return true;
    };
    let clean = host.trim_matches(['[', ']']).trim_end_matches('.');
    if clean.is_empty()
        || clean.eq_ignore_ascii_case("localhost")
        || clean.to_ascii_lowercase().ends_with(".localhost")
    {
        return true;
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => is_disallowed_ipv4(v4),
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_unicast_link_local()
                    || v6.is_unique_local()
                    || v6.is_multicast()
                    || v6.to_ipv4_mapped().is_some_and(is_disallowed_ipv4)
            }
        };
    }
    false
}

pub(super) fn parse_and_validate_asset_url(
    raw: &str,
    allow_custom_base: bool,
) -> Result<Url, EngineError> {
    let safe_raw = redact_url_credentials(raw);
    let url = Url::parse(raw).map_err(|e| {
        EngineError::InvalidResponse(format!("invalid release asset URL '{safe_raw}': {e}"))
    })?;
    if !allow_custom_base {
        let safe = redact_url_credentials(url.as_str());
        if url.scheme() != "https" {
            return Err(EngineError::Protocol(format!(
                "refusing non-HTTPS release asset URL '{safe}'"
            )));
        }
        if is_disallowed_update_host(&url) {
            return Err(EngineError::Protocol(format!(
                "refusing private/loopback release asset URL '{safe}'"
            )));
        }
    }
    Ok(url)
}

pub(super) async fn build_update_http_client(
    app: &AppConfig,
    allow_custom_base: bool,
) -> Result<reqwest::Client, EngineError> {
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
        let ca_display = ca_path_owned.display().to_string();
        custom_pem = Some(
            tokio::task::spawn_blocking(move || read_bounded_ca_pem(&ca_path_owned))
                .await
                .map_err(|e| EngineError::Io(format!("read custom CA PEM task panicked: {e}")))?
                .map_err(|e| {
                    EngineError::InvalidInput(format!(
                        "failed to read custom CA PEM '{ca_display}': {e}"
                    ))
                })?,
        );
    }

    let tls_cfg = build_tls_client_config(custom_pem.as_deref())
        .await
        .map_err(|e| match e {
            ProtocolError::InvalidInput(msg) => EngineError::InvalidInput(msg),
            other => EngineError::Protocol(other.to_string()),
        })?;

    let mut builder = reqwest::Client::builder()
        .user_agent(format!("tdl-next/{}", env!("CARGO_PKG_VERSION")))
        .tls_backend_preconfigured(tls_cfg)
        .redirect(update_redirect_policy(allow_custom_base))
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
            builder = builder.proxy(build_reqwest_proxy(
                scheme,
                host,
                *port,
                username.as_deref(),
                password.as_deref(),
                "SOCKS5",
            )?);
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
            builder = builder.proxy(build_reqwest_proxy(
                scheme,
                host,
                *port,
                username.as_deref(),
                password.as_deref(),
                "HTTP",
            )?);
        }
    }

    builder
        .build()
        .map_err(|e| EngineError::Protocol(format!("failed to construct HTTP client: {e}")))
}

fn update_redirect_policy(allow_custom_base: bool) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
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
    })
}

fn build_reqwest_proxy(
    scheme: &str,
    host: &str,
    port: u16,
    username: Option<&str>,
    password: Option<&str>,
    label: &str,
) -> Result<reqwest::Proxy, EngineError> {
    let url = format_proxy_url(scheme, host, port);
    let mut proxy = reqwest::Proxy::all(&url)
        .map_err(|e| EngineError::InvalidInput(format!("invalid {label} proxy URL: {e}")))?;
    if username.is_some() || password.is_some() {
        proxy = proxy.basic_auth(username.unwrap_or(""), password.unwrap_or(""));
    }
    Ok(proxy)
}

fn format_proxy_url(scheme: &str, host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

fn build_repo_url(
    app: &AppConfig,
    override_base: Option<&str>,
    suffix: &str,
) -> Result<Url, EngineError> {
    let base_trimmed = resolve_update_base(app, override_base)?;
    let endpoint = format!("{base_trimmed}/repos/{UPDATE_REPO_OWNER}/{UPDATE_REPO_NAME}/{suffix}");
    Url::parse(&endpoint).map_err(|e| {
        let safe = redact_url_credentials(&endpoint);
        EngineError::InvalidInput(format!("invalid release URL '{safe}': {e}"))
    })
}

pub(super) fn build_release_url(
    app: &AppConfig,
    override_base: Option<&str>,
    tag: Option<&str>,
) -> Result<Url, EngineError> {
    let suffix = match tag {
        Some(raw_tag) => {
            let validated_tag = validate_release_tag(raw_tag)?;
            // Release tags for this repository are `v`-prefixed; accept bare versions too.
            let normalized_tag = format!("v{}", super::strip_v_prefix(validated_tag));
            format!("releases/tags/{normalized_tag}")
        }
        None => "releases/latest".to_string(),
    };
    build_repo_url(app, override_base, &suffix)
}

pub(super) fn build_release_list_url(
    app: &AppConfig,
    override_base: Option<&str>,
) -> Result<Url, EngineError> {
    build_repo_url(app, override_base, "releases?per_page=30")
}

fn resolve_update_base<'a>(
    app: &'a AppConfig,
    override_base: Option<&'a str>,
) -> Result<&'a str, EngineError> {
    let raw_base = override_base
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(app.update_base_url.as_deref())
        .unwrap_or(DEFAULT_UPDATE_BASE_URL);

    let parsed = Url::parse(raw_base).map_err(|e| {
        let safe = redact_url_credentials(raw_base);
        EngineError::InvalidInput(format!("invalid update base URL '{safe}': {e}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        let safe = redact_url_credentials(raw_base);
        return Err(EngineError::InvalidInput(format!(
            "update base URL must be http(s) with a host, got '{safe}'"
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
    let semver_part = super::strip_v_prefix(tag);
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

async fn send_update_get(
    req: reqwest::RequestBuilder,
    url: &Url,
    kind: &str,
    cancel: &CancelToken,
) -> Result<reqwest::Response, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let safe_url = redact_url_credentials(url.as_str());
    let resp = tokio::select! {
        r = req.send() => r.map_err(|e| EngineError::Protocol(format!("{kind} request '{safe_url}' failed: {}", e.without_url())))?,
        () = cancel.cancelled() => return Err(EngineError::Canceled),
    };
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(EngineError::NotFound(format!(
            "{kind} not found at {safe_url}"
        )));
    }
    if !status.is_success() {
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| retry_after_seconds(s, SystemTime::now()));
        return Err(EngineError::HttpStatus {
            status: status.as_u16(),
            retry_after,
            detail: format!("{kind} request '{safe_url}' returned HTTP {status}"),
        });
    }
    Ok(resp)
}

/// Seconds from a `Retry-After` header value (delta-seconds or HTTP-date), rounding partial
/// seconds up; unparseable values give `None`.
fn retry_after_seconds(raw: &str, now: SystemTime) -> Option<u64> {
    let value = raw.trim();
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().ok();
    }
    let delta = httpdate::parse_http_date(value)
        .ok()?
        .duration_since(now)
        .unwrap_or_default();
    Some(delta.as_secs() + u64::from(delta.subsec_nanos() != 0))
}

pub(super) async fn fetch_release_metadata<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &Url,
    github_token: Option<&str>,
    cancel: &CancelToken,
) -> Result<T, EngineError> {
    let mut req = client
        .get(url.clone())
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .timeout(Duration::from_secs(30));

    if should_send_github_token(url)
        && let Some(tok) = github_token.filter(|t| !t.trim().is_empty())
    {
        req = req.bearer_auth(tok.trim());
    }

    let resp = send_update_get(req, url, "update metadata", cancel).await?;
    let body = read_bounded_response(resp, MAX_RELEASE_JSON_BYTES, cancel).await?;
    serde_json::from_slice::<T>(&body)
        .map_err(|e| EngineError::InvalidResponse(format!("invalid release metadata JSON: {e}")))
}

pub(super) async fn download_bounded_bytes(
    client: &reqwest::Client,
    url: &Url,
    max_bytes: usize,
    cancel: &CancelToken,
) -> Result<Vec<u8>, EngineError> {
    let req = client.get(url.clone()).timeout(Duration::from_secs(30));
    let resp = send_update_get(req, url, "asset", cancel).await?;
    read_bounded_response(resp, max_bytes, cancel).await
}

async fn next_bounded_chunk(
    resp: &mut reqwest::Response,
    written: &mut u64,
    max_bytes: u64,
    label: &str,
    cancel: &CancelToken,
) -> Result<Option<bytes::Bytes>, EngineError> {
    let chunk_res = tokio::select! {
        item = resp.chunk() => item,
        () = cancel.cancelled() => return Err(EngineError::Canceled),
    };
    let Some(chunk) = chunk_res
        .map_err(|e| EngineError::Protocol(format!("{label} stream error: {}", e.without_url())))?
    else {
        return Ok(None);
    };
    *written = written.saturating_add(chunk.len() as u64);
    if *written > max_bytes {
        return Err(EngineError::Integrity(format!(
            "{label} exceeded limit of {max_bytes} bytes"
        )));
    }
    Ok(Some(chunk))
}

async fn read_bounded_response(
    mut resp: reqwest::Response,
    max_bytes: usize,
    cancel: &CancelToken,
) -> Result<Vec<u8>, EngineError> {
    let limit = max_bytes as u64;
    if let Some(len) = resp.content_length()
        && len > limit
    {
        return Err(EngineError::Integrity(format!(
            "response size {len} exceeds limit {max_bytes}"
        )));
    }
    let mut out = Vec::new();
    let mut written = 0u64;
    while let Some(chunk) =
        next_bounded_chunk(&mut resp, &mut written, limit, "response body", cancel).await?
    {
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
    let mut resp = send_update_get(client.get(url.clone()), url, "archive", cancel).await?;
    if let Some(len) = resp.content_length()
        && len > max_bytes
    {
        return Err(EngineError::Integrity(format!(
            "archive size {len} exceeds limit {max_bytes}"
        )));
    }

    let mut std_file = out_file.try_clone()?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    while let Some(chunk) =
        next_bounded_chunk(&mut resp, &mut written, max_bytes, "archive", cancel).await?
    {
        hasher.update(&chunk);
        std_file = tokio::task::spawn_blocking(move || {
            std_file.write_all(&chunk)?;
            Ok::<File, std::io::Error>(std_file)
        })
        .await
        .map_err(|e| EngineError::Io(format!("archive write task panicked: {e}")))??;
    }
    tokio::task::spawn_blocking(move || std_file.sync_data())
        .await
        .map_err(|e| EngineError::Io(format!("archive fsync task panicked: {e}")))??;
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(encode_hex_lower(&digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_blocks_trailing_dot_localhost_cgnat_and_v4_mapped_specials() {
        for blocked in [
            "https://localhost./a",
            "https://sub.LOCALHOST./a",
            "https://100.64.0.1/a",
            "https://224.0.0.1/a",
            "https://240.0.0.1/a",
            "https://[::ffff:0.0.0.0]/a",
            "https://[::ffff:255.255.255.255]/a",
            "https://[::ffff:100.64.0.5]/a",
        ] {
            assert!(
                parse_and_validate_asset_url(blocked, false).is_err(),
                "expected SSRF rejection for {blocked}"
            );
        }
        assert!(parse_and_validate_asset_url("https://github.com/a", false).is_ok());
    }

    #[test]
    fn release_tag_validation_rejects_multi_v_and_normalizes_single_v() {
        let app = AppConfig::default();
        assert!(validate_release_tag("vv1.2.3").is_err());
        assert!(validate_release_tag("vvv0.1.7").is_err());
        assert!(build_release_url(&app, None, Some("vv1.2.3")).is_err());
        assert_eq!(
            build_release_url(&app, None, Some(" 1.2.3 "))
                .expect("bare semver")
                .path(),
            "/repos/beautifulrem/tdl-next/releases/tags/v1.2.3"
        );
        assert_eq!(
            build_release_url(&app, None, Some(" v1.2.3 "))
                .expect("single-v semver")
                .path(),
            "/repos/beautifulrem/tdl-next/releases/tags/v1.2.3"
        );
    }

    #[test]
    fn retry_after_seconds_accepts_integers_and_http_dates() {
        let when = httpdate::parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").expect("date");
        assert_eq!(retry_after_seconds("37", when), Some(37));
        // An already-elapsed HTTP date yields zero, not a parse failure.
        assert_eq!(
            retry_after_seconds("Wed, 21 Oct 2015 07:28:00 GMT", when),
            Some(0)
        );
        // Sub-second remainders round up.
        assert_eq!(
            retry_after_seconds(
                "Wed, 21 Oct 2015 07:28:00 GMT",
                when - Duration::from_millis(1500)
            ),
            Some(2)
        );
        for bad in ["+30", "1.5", "99999999999999999999999999", "garbage"] {
            assert_eq!(retry_after_seconds(bad, when), None, "{bad}");
        }
    }
}
