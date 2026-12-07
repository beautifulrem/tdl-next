use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use base64::Engine as _;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, lookup_host};
use tokio_rustls::TlsConnector;
use zeroize::Zeroizing;

use super::{ProxyConfig, format_authority};
use crate::error::ProtocolError;
use crate::timeout::with_timeout;

pub(super) trait AsyncReadWrite:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send
{
}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> AsyncReadWrite for T {}

pub(super) async fn dial_upstream(
    config: &ProxyConfig,
    tls: Option<TlsConnector>,
    target_authority: &str,
    connect_timeout: Option<Duration>,
) -> Result<Box<dyn AsyncReadWrite>, ProtocolError> {
    with_timeout(
        connect_timeout,
        dial_upstream_inner(config, tls, target_authority),
    )
    .await
    .map_err(|dur| {
        ProtocolError::ProxyError(format!(
            "proxy upstream connect/handshake timed out after {dur:?}"
        ))
    })?
}

async fn dial_upstream_inner(
    config: &ProxyConfig,
    tls: Option<TlsConnector>,
    target_authority: &str,
) -> Result<Box<dyn AsyncReadWrite>, ProtocolError> {
    match config {
        ProxyConfig::Direct => Err(ProtocolError::ProxyError("direct mode".to_string())),
        ProxyConfig::Socks5 {
            host,
            port,
            username,
            password,
            remote_dns,
        } => {
            let proxy_addr = format_authority(host, *port);
            let resolved_target = if !*remote_dns && target_authority.parse::<SocketAddr>().is_err()
            {
                let addr = lookup_host(target_authority)
                    .await
                    .map_err(|e| {
                        ProtocolError::ProxyError(format!(
                            "local DNS lookup failed for '{target_authority}': {e}"
                        ))
                    })?
                    .next()
                    .ok_or_else(|| {
                        ProtocolError::ProxyError(format!(
                            "local DNS returned no addresses for '{target_authority}'"
                        ))
                    })?;
                addr.to_string()
            } else {
                target_authority.to_string()
            };
            let tcp = TcpStream::connect(&proxy_addr)
                .await
                .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 proxy TCP failed: {e}")))?;
            let stream = if username.is_some() || password.is_some() {
                tokio_socks::tcp::Socks5Stream::connect_with_password_and_socket(
                    tcp,
                    resolved_target.as_str(),
                    username.as_deref().unwrap_or(""),
                    password.as_deref().unwrap_or(""),
                )
                .await
                .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 connect failed: {e}")))?
            } else {
                tokio_socks::tcp::Socks5Stream::connect_with_socket(tcp, resolved_target.as_str())
                    .await
                    .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 connect failed: {e}")))?
            };
            Ok(Box::new(stream))
        }
        ProxyConfig::HttpConnect {
            host,
            port,
            username,
            password,
            tls: use_tls,
            ..
        } => {
            let proxy_addr = format_authority(host, *port);
            let tcp = TcpStream::connect(&proxy_addr)
                .await
                .map_err(|e| ProtocolError::ProxyError(format!("HTTP proxy TCP failed: {e}")))?;

            if *use_tls {
                let connector = tls.ok_or_else(|| {
                    ProtocolError::ProxyError("missing TLS connector".to_string())
                })?;
                let server_name = ServerName::try_from(host.clone()).map_err(|e| {
                    ProtocolError::ProxyError(format!("invalid TLS server name '{host}': {e}"))
                })?;
                let mut tls_stream = connector.connect(server_name, tcp).await.map_err(|e| {
                    ProtocolError::ProxyError(format!("HTTPS proxy TLS handshake failed: {e}"))
                })?;
                http_connect_handshake(
                    &mut tls_stream,
                    target_authority,
                    username.as_deref(),
                    password.as_deref(),
                )
                .await?;
                Ok(Box::new(tls_stream))
            } else {
                let mut tcp = tcp;
                http_connect_handshake(
                    &mut tcp,
                    target_authority,
                    username.as_deref(),
                    password.as_deref(),
                )
                .await?;
                Ok(Box::new(tcp))
            }
        }
    }
}

pub(super) async fn http_connect_handshake<S>(
    stream: &mut S,
    target_authority: &str,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<(), ProtocolError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    if target_authority.is_empty()
        || target_authority
            .bytes()
            .any(|b| b.is_ascii_control() || b == b' ')
    {
        return Err(ProtocolError::ProxyError(
            "invalid HTTP CONNECT target authority".to_string(),
        ));
    }
    let mut req = Zeroizing::new(format!(
        "CONNECT {target_authority} HTTP/1.1\r\nHost: {target_authority}\r\nProxy-Connection: Keep-Alive\r\n"
    ));
    if username.is_some() || password.is_some() {
        let u = username.unwrap_or("");
        let p = password.unwrap_or("");
        let raw_creds = Zeroizing::new(format!("{u}:{p}"));
        let creds =
            Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(raw_creds.as_bytes()));
        let _ = write!(
            &mut *req,
            "Proxy-Authorization: Basic {}\r\n",
            creds.as_str()
        );
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("HTTP CONNECT write failed: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("HTTP CONNECT flush failed: {e}")))?;

    const MAX_CONNECT_HEADER_BYTES: usize = 16 * 1024;
    let mut header_buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await.map_err(|e| {
            ProtocolError::ProxyError(format!("HTTP CONNECT response read failed: {e}"))
        })?;
        if n == 0 {
            return Err(ProtocolError::ProxyError(
                "HTTP CONNECT connection closed before header terminator".to_string(),
            ));
        }
        header_buf.push(byte[0]);
        if header_buf.ends_with(b"\r\n\r\n") || header_buf.ends_with(b"\n\n") {
            break;
        }
        if header_buf.len() >= MAX_CONNECT_HEADER_BYTES {
            return Err(ProtocolError::ProxyError(
                "HTTP CONNECT response headers exceeded 16 KiB limit".to_string(),
            ));
        }
    }

    let header_text = String::from_utf8_lossy(&header_buf);
    let status_line = header_text.lines().next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    let status_code = parts
        .next()
        .filter(|_| matches!(version, "HTTP/1.0" | "HTTP/1.1"))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            ProtocolError::ProxyError(format!(
                "malformed HTTP CONNECT status line: '{}'",
                status_line.trim()
            ))
        })?;

    if status_code != 200 {
        return Err(ProtocolError::ProxyError(format!(
            "HTTP CONNECT rejected with status {status_code}"
        )));
    }
    Ok(())
}
