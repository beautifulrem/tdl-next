use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use rustls_pki_types::pem::PemObject as _;
use rustls_pki_types::{CertificateDer, ServerName};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, lookup_host};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsConnector;
use url::Url;

use crate::error::ProtocolError;

/// Proxy configuration for MTProto connections.
///
/// By default, `HttpConnect { tls: true, .. }` enforces strict TLS certificate
/// and hostname verification (`tls_verify = true`) using the system root store
/// (`rustls-native-certs`), plus any optional PEM CA certificates in `custom_ca_pem`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProxyConfig {
    #[default]
    Direct,
    Socks5 {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<String>,
        remote_dns: bool,
    },
    HttpConnect {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<String>,
        tls: bool,
        tls_verify: bool,
        custom_ca_pem: Option<Vec<u8>>,
    },
}

impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Direct => f.write_str("Direct"),
            Self::Socks5 {
                host,
                port,
                username,
                password,
                remote_dns,
            } => f
                .debug_struct("Socks5")
                .field("host", host)
                .field("port", port)
                .field("username", username)
                .field("password", &password.as_ref().map(|_| "[REDACTED]"))
                .field("remote_dns", remote_dns)
                .finish(),
            Self::HttpConnect {
                host,
                port,
                username,
                password,
                tls,
                tls_verify,
                custom_ca_pem,
            } => f
                .debug_struct("HttpConnect")
                .field("host", host)
                .field("port", port)
                .field("username", username)
                .field("password", &password.as_ref().map(|_| "[REDACTED]"))
                .field("tls", tls)
                .field("tls_verify", tls_verify)
                .field("custom_ca_pem_len", &custom_ca_pem.as_ref().map(Vec::len))
                .finish(),
        }
    }
}

impl ProxyConfig {
    /// Parses `socks5://`, `socks5h://`, `http://`, or `https://` proxy URLs.
    ///
    /// TLS verification is strictly enabled by default for `https://`.
    pub fn from_url(raw: &str) -> Result<Self, ProtocolError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Self::Direct);
        }
        let parsed = Url::parse(trimmed)
            .map_err(|e| ProtocolError::ProxyError(format!("invalid proxy URL: {e}")))?;

        let host = parsed
            .host_str()
            .ok_or_else(|| ProtocolError::ProxyError("proxy URL missing host".to_string()))?
            .trim_matches(['[', ']'])
            .to_string();
        let username = if parsed.username().is_empty() {
            None
        } else {
            Some(decode_percent_utf8(parsed.username())?)
        };
        let password = match parsed.password() {
            Some(raw_pw) => Some(decode_percent_utf8(raw_pw)?),
            None => None,
        };

        match parsed.scheme() {
            "socks5" | "socks5h" => {
                let port = parsed.port().unwrap_or(1080);
                Ok(Self::Socks5 {
                    host,
                    port,
                    username,
                    password,
                    remote_dns: parsed.scheme() == "socks5h",
                })
            }
            "http" => {
                let port = parsed.port().unwrap_or(8080);
                Ok(Self::HttpConnect {
                    host,
                    port,
                    username,
                    password,
                    tls: false,
                    tls_verify: true,
                    custom_ca_pem: None,
                })
            }
            "https" => {
                let port = parsed.port().unwrap_or(443);
                Ok(Self::HttpConnect {
                    host,
                    port,
                    username,
                    password,
                    tls: true,
                    tls_verify: true,
                    custom_ca_pem: None,
                })
            }
            other => Err(ProtocolError::ProxyError(format!(
                "unsupported proxy scheme '{other}'"
            ))),
        }
    }

    /// Returns true if a proxy is configured (`!= Direct`).
    pub fn is_proxied(&self) -> bool {
        !matches!(self, Self::Direct)
    }

    /// Attaches or clears `custom_ca_pem` on [`ProxyConfig::HttpConnect`] without altering `tls_verify`.
    pub fn with_custom_ca_pem(self, pem: Option<Vec<u8>>) -> Self {
        match self {
            Self::HttpConnect {
                host,
                port,
                username,
                password,
                tls,
                tls_verify,
                ..
            } => Self::HttpConnect {
                host,
                port,
                username,
                password,
                tls,
                tls_verify,
                custom_ca_pem: pem,
            },
            other => other,
        }
    }
}

/// Authenticated ephemeral loopback SOCKS5 bridge (`127.0.0.1:0`).
///
/// Allows `grammers-mtsender` (which natively supports only `socks5://`) to tunnel
/// uniformly through `socks5://`, `socks5h://`, `http://`, and `https://` proxies
/// with strict `rustls` certificate verification.
pub struct LoopbackSocksBridge {
    listen_addr: SocketAddr,
    username: String,
    password: String,
    task: JoinHandle<()>,
}

impl std::fmt::Debug for LoopbackSocksBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopbackSocksBridge")
            .field("listen_addr", &self.listen_addr)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

impl LoopbackSocksBridge {
    /// Starts the loopback SOCKS5 bridge forwarding to `config` without an explicit connect timeout.
    pub async fn start(config: ProxyConfig) -> Result<Self, ProtocolError> {
        Self::start_with_timeout(config, None).await
    }

    /// Starts the loopback SOCKS5 bridge forwarding to `config` with an optional upstream
    /// TCP/TLS/SOCKS5/HTTP CONNECT timeout.
    pub async fn start_with_timeout(
        config: ProxyConfig,
        connect_timeout: Option<Duration>,
    ) -> Result<Self, ProtocolError> {
        if matches!(config, ProxyConfig::Direct) {
            return Err(ProtocolError::ProxyError(
                "cannot start proxy bridge for ProxyConfig::Direct".to_string(),
            ));
        }

        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret)
            .map_err(|e| ProtocolError::ProxyError(format!("RNG failed: {e}")))?;
        let username = hex_encode(&secret[..16]);
        let password = hex_encode(&secret[16..]);

        let tls_connector = build_tls_connector(&config).await?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| ProtocolError::ProxyError(format!("bridge bind failed: {e}")))?;
        let listen_addr = listener
            .local_addr()
            .map_err(|e| ProtocolError::ProxyError(format!("bridge local_addr failed: {e}")))?;

        let shared_cfg = Arc::new(config);
        let auth_user = username.clone();
        let auth_pass = password.clone();
        let timeout_opt = connect_timeout.filter(|d| !d.is_zero());
        let task = tokio::spawn(async move {
            let mut tunnels = JoinSet::new();
            loop {
                tokio::select! {
                    accept_res = listener.accept() => {
                        let Ok((inbound, _peer)) = accept_res else {
                            break;
                        };
                        while tunnels.try_join_next().is_some() {}
                        let cfg = Arc::clone(&shared_cfg);
                        let tls = tls_connector.clone();
                        let u = auth_user.clone();
                        let p = auth_pass.clone();
                        tunnels.spawn(async move {
                            let _ = handle_socks5_client(inbound, &cfg, tls, &u, &p, timeout_opt).await;
                        });
                    }
                    Some(_) = tunnels.join_next(), if !tunnels.is_empty() => {}
                }
            }
        });

        Ok(Self {
            listen_addr,
            username,
            password,
            task,
        })
    }

    /// Returns the authenticated `socks5://user:pass@127.0.0.1:port` URL for `ConnectionParams`.
    pub fn socks5_url(&self) -> String {
        format!(
            "socks5://{}:{}@{}",
            self.username, self.password, self.listen_addr
        )
    }

    /// Returns the bound local socket address.
    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }
}

impl Drop for LoopbackSocksBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct CachedNativeRoots {
    store: Arc<rustls::RootCertStore>,
    first_error: Option<String>,
}

static NATIVE_PROXY_ROOTS: OnceLock<CachedNativeRoots> = OnceLock::new();

fn init_native_proxy_roots() -> &'static CachedNativeRoots {
    NATIVE_PROXY_ROOTS.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = roots.add(cert);
        }
        let first_error = native.errors.first().map(ToString::to_string);
        CachedNativeRoots {
            store: Arc::new(roots),
            first_error,
        }
    })
}

async fn load_native_proxy_roots() -> Result<&'static CachedNativeRoots, ProtocolError> {
    if let Some(cached) = NATIVE_PROXY_ROOTS.get() {
        return Ok(cached);
    }
    tokio::task::spawn_blocking(init_native_proxy_roots)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("native TLS root loader panicked: {e}")))
}

async fn build_tls_connector(config: &ProxyConfig) -> Result<Option<TlsConnector>, ProtocolError> {
    let ProxyConfig::HttpConnect {
        tls: true,
        tls_verify,
        custom_ca_pem,
        ..
    } = config
    else {
        return Ok(None);
    };

    if !*tls_verify {
        return Err(ProtocolError::ProxyError(
            "disabling TLS verification is prohibited; provide custom_ca_pem instead".to_string(),
        ));
    }

    let cached = load_native_proxy_roots().await?;
    build_tls_connector_from_roots(custom_ca_pem.as_deref(), cached)
}

fn build_tls_connector_from_roots(
    custom_ca_pem: Option<&[u8]>,
    cached: &CachedNativeRoots,
) -> Result<Option<TlsConnector>, ProtocolError> {
    let roots_arc: Arc<rustls::RootCertStore> = if let Some(pem_bytes) = custom_ca_pem {
        let mut roots = (*cached.store).clone();
        let mut added = 0usize;
        for cert_res in CertificateDer::pem_slice_iter(pem_bytes) {
            let cert = cert_res.map_err(|e| {
                ProtocolError::ProxyError(format!("invalid custom CA PEM certificate: {e}"))
            })?;
            roots.add(cert).map_err(|e| {
                ProtocolError::ProxyError(format!("failed to trust custom CA certificate: {e}"))
            })?;
            added += 1;
        }
        if added == 0 {
            return Err(ProtocolError::ProxyError(
                "custom_ca_pem contained no certificates".to_string(),
            ));
        }
        Arc::new(roots)
    } else {
        Arc::clone(&cached.store)
    };

    if roots_arc.is_empty() {
        let err_detail = cached.first_error.as_deref().unwrap_or("none");
        return Err(ProtocolError::ProxyError(format!(
            "no trusted TLS root certificates available (native errors: {err_detail})"
        )));
    }

    let tls_config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| ProtocolError::ProxyError(format!("TLS protocol setup failed: {e}")))?
    .with_root_certificates(roots_arc)
    .with_no_client_auth();

    Ok(Some(TlsConnector::from(Arc::new(tls_config))))
}

async fn handle_socks5_client(
    mut client: TcpStream,
    config: &ProxyConfig,
    tls: Option<TlsConnector>,
    expected_user: &str,
    expected_pass: &str,
    connect_timeout: Option<Duration>,
) -> Result<(), ProtocolError> {
    let target_authority = match connect_timeout {
        Some(dur) => tokio::time::timeout(
            dur,
            read_socks5_connect_request(&mut client, expected_user, expected_pass),
        )
        .await
        .map_err(|_| {
            ProtocolError::ProxyError(format!(
                "SOCKS5 bridge client handshake timed out after {dur:?}"
            ))
        })??,
        None => read_socks5_connect_request(&mut client, expected_user, expected_pass).await?,
    };

    // 4. Dial upstream through configured proxy (bounded by connect_timeout if configured)
    match dial_upstream(config, tls, &target_authority, connect_timeout).await {
        Ok(mut upstream) => {
            client
                .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .map_err(|e| ProtocolError::ProxyError(e.to_string()))?;
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            Ok(())
        }
        Err(err) => {
            let _ = client
                .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            Err(err)
        }
    }
}

async fn read_socks5_connect_request(
    client: &mut TcpStream,
    expected_user: &str,
    expected_pass: &str,
) -> Result<String, ProtocolError> {
    // 1. SOCKS5 greeting: [VER=5, NMETHODS, METHODS...]
    let mut head = [0u8; 2];
    client
        .read_exact(&mut head)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 greeting read failed: {e}")))?;
    if head[0] != 0x05 {
        return Err(ProtocolError::ProxyError(
            "invalid SOCKS5 version".to_string(),
        ));
    }
    let mut methods = vec![0u8; head[1] as usize];
    client
        .read_exact(&mut methods)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 methods read failed: {e}")))?;

    // Strictly require RFC 1929 username/password auth (0x02).
    if !methods.contains(&0x02) {
        let _ = client.write_all(&[0x05, 0xFF]).await;
        return Err(ProtocolError::ProxyError(
            "SOCKS5 client must support username/password auth".to_string(),
        ));
    }
    client
        .write_all(&[0x05, 0x02])
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 auth select write failed: {e}")))?;

    // 2. RFC 1929 sub-negotiation: [VER=1, ULEN, UNAME, PLEN, PASSWD]
    let mut auth_hdr = [0u8; 2];
    client
        .read_exact(&mut auth_hdr)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 auth header failed: {e}")))?;
    if auth_hdr[0] != 0x01 {
        let _ = client.write_all(&[0x01, 0x01]).await;
        return Err(ProtocolError::ProxyError(
            "invalid RFC1929 auth version".to_string(),
        ));
    }
    let mut ubuf = vec![0u8; auth_hdr[1] as usize];
    client
        .read_exact(&mut ubuf)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 user read failed: {e}")))?;
    let plen = client
        .read_u8()
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 pass len read failed: {e}")))?;
    let mut pbuf = vec![0u8; plen as usize];
    client
        .read_exact(&mut pbuf)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 pass read failed: {e}")))?;

    if !constant_time_eq(&ubuf, expected_user.as_bytes())
        || !constant_time_eq(&pbuf, expected_pass.as_bytes())
    {
        let _ = client.write_all(&[0x01, 0x01]).await;
        return Err(ProtocolError::ProxyError(
            "SOCKS5 bridge authentication rejected".to_string(),
        ));
    }
    client
        .write_all(&[0x01, 0x00])
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 auth ack write failed: {e}")))?;

    // 3. SOCKS5 CONNECT request: [VER=5, CMD=1, RSV=0, ATYP, DST.ADDR, DST.PORT]
    let mut req = [0u8; 4];
    client
        .read_exact(&mut req)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 req header failed: {e}")))?;
    if req[0] != 0x05 || req[1] != 0x01 {
        let _ = client
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err(ProtocolError::ProxyError(
            "only SOCKS5 CONNECT is supported".to_string(),
        ));
    }

    let target_host = match req[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            client
                .read_exact(&mut ip)
                .await
                .map_err(|e| ProtocolError::ProxyError(e.to_string()))?;
            IpAddr::V4(Ipv4Addr::from(ip)).to_string()
        }
        0x04 => {
            let mut ip = [0u8; 16];
            client
                .read_exact(&mut ip)
                .await
                .map_err(|e| ProtocolError::ProxyError(e.to_string()))?;
            IpAddr::V6(Ipv6Addr::from(ip)).to_string()
        }
        0x03 => {
            let len = client
                .read_u8()
                .await
                .map_err(|e| ProtocolError::ProxyError(e.to_string()))?;
            let mut domain = vec![0u8; len as usize];
            client
                .read_exact(&mut domain)
                .await
                .map_err(|e| ProtocolError::ProxyError(e.to_string()))?;
            let domain_str = String::from_utf8(domain)
                .map_err(|e| ProtocolError::ProxyError(format!("invalid domain: {e}")))?;
            if domain_str.is_empty()
                || domain_str
                    .bytes()
                    .any(|b| b.is_ascii_control() || b == b' ')
            {
                return Err(ProtocolError::ProxyError(
                    "invalid SOCKS5 target domain".to_string(),
                ));
            }
            domain_str
        }
        _ => {
            let _ = client
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(ProtocolError::ProxyError(
                "unsupported SOCKS5 address type".to_string(),
            ));
        }
    };
    let target_port = client
        .read_u16()
        .await
        .map_err(|e| ProtocolError::ProxyError(e.to_string()))?;
    Ok(format_authority(&target_host, target_port))
}

trait AsyncReadWrite: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> AsyncReadWrite for T {}

async fn dial_upstream(
    config: &ProxyConfig,
    tls: Option<TlsConnector>,
    target_authority: &str,
    connect_timeout: Option<Duration>,
) -> Result<Box<dyn AsyncReadWrite>, ProtocolError> {
    let fut = dial_upstream_inner(config, tls, target_authority);
    match connect_timeout.filter(|d| !d.is_zero()) {
        Some(dur) => tokio::time::timeout(dur, fut).await.map_err(|_| {
            ProtocolError::ProxyError(format!(
                "proxy upstream connect/handshake timed out after {dur:?}"
            ))
        })?,
        None => fut.await,
    }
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
            let stream = match username.as_deref() {
                Some(u) => tokio_socks::tcp::Socks5Stream::connect_with_password(
                    proxy_addr.as_str(),
                    resolved_target.as_str(),
                    u,
                    password.as_deref().unwrap_or(""),
                )
                .await
                .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 connect failed: {e}")))?,
                None => tokio_socks::tcp::Socks5Stream::connect(
                    proxy_addr.as_str(),
                    resolved_target.as_str(),
                )
                .await
                .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 connect failed: {e}")))?,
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

async fn http_connect_handshake<S>(
    stream: &mut S,
    target_authority: &str,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<(), ProtocolError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut req = format!(
        "CONNECT {target_authority} HTTP/1.1\r\nHost: {target_authority}\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if let Some(u) = username {
        let p = password.unwrap_or("");
        let creds = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"));
        req.push_str(&format!("Proxy-Authorization: Basic {creds}\r\n"));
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
    let status_code = status_line
        .split_whitespace()
        .nth(1)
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

fn decode_percent_utf8(raw: &str) -> Result<String, ProtocolError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ProtocolError::ProxyError(
                    "malformed percent-encoding in proxy credentials".to_string(),
                ));
            }
            let hi = (bytes[i + 1] as char).to_digit(16).ok_or_else(|| {
                ProtocolError::ProxyError(
                    "invalid hex digit in proxy credential percent-encoding".to_string(),
                )
            })?;
            let lo = (bytes[i + 2] as char).to_digit(16).ok_or_else(|| {
                ProtocolError::ProxyError(
                    "invalid hex digit in proxy credential percent-encoding".to_string(),
                )
            })?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|e| {
        ProtocolError::ProxyError(format!("proxy credentials are not valid UTF-8: {e}"))
    })
}

fn format_authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proxy_urls_with_strict_tls_default() {
        assert_eq!(
            ProxyConfig::from_url("").expect("empty"),
            ProxyConfig::Direct
        );
        assert_eq!(
            ProxyConfig::from_url("socks5://user:pass@127.0.0.1:9050").expect("socks5"),
            ProxyConfig::Socks5 {
                host: "127.0.0.1".into(),
                port: 9050,
                username: Some("user".into()),
                password: Some("pass".into()),
                remote_dns: false,
            }
        );
        assert_eq!(
            ProxyConfig::from_url("https://proxy.example:8443").expect("https"),
            ProxyConfig::HttpConnect {
                host: "proxy.example".into(),
                port: 8443,
                username: None,
                password: None,
                tls: true,
                tls_verify: true,
                custom_ca_pem: None,
            }
        );
        assert!(ProxyConfig::from_url("ftp://127.0.0.1:21").is_err());

        // Percent-encoded special characters in username & password must be decoded.
        assert_eq!(
            ProxyConfig::from_url("socks5://user%40corp:p%3Ass%23word%251@127.0.0.1:1080")
                .expect("percent-encoded"),
            ProxyConfig::Socks5 {
                host: "127.0.0.1".into(),
                port: 1080,
                username: Some("user@corp".into()),
                password: Some("p:ss#word%1".into()),
                remote_dns: false,
            }
        );
        // Username without `:password` preserves username and None password.
        assert_eq!(
            ProxyConfig::from_url("socks5h://token_only@127.0.0.1:1080").expect("user only"),
            ProxyConfig::Socks5 {
                host: "127.0.0.1".into(),
                port: 1080,
                username: Some("token_only".into()),
                password: None,
                remote_dns: true,
            }
        );
    }

    #[tokio::test]
    async fn refuses_disabled_tls_verification() {
        let bad = ProxyConfig::HttpConnect {
            host: "127.0.0.1".into(),
            port: 8443,
            username: None,
            password: None,
            tls: true,
            tls_verify: false,
            custom_ca_pem: None,
        };
        assert!(build_tls_connector(&bad).await.is_err());
    }

    #[test]
    fn debug_redacts_proxy_passwords() {
        let socks =
            ProxyConfig::from_url("socks5://alice:supersecret99@127.0.0.1:1080").expect("socks5");
        let dbg_socks = format!("{socks:?}");
        assert!(dbg_socks.contains("[REDACTED]"));
        assert!(!dbg_socks.contains("supersecret99"));

        let http =
            ProxyConfig::from_url("https://bob:hunter2secret@proxy.example:443").expect("https");
        let dbg_http = format!("{http:?}");
        assert!(dbg_http.contains("[REDACTED]"));
        assert!(!dbg_http.contains("hunter2secret"));
    }

    #[tokio::test]
    async fn debug_redacts_loopback_bridge_password_and_connect_preserves_early_payload() {
        let bridge = LoopbackSocksBridge::start(
            ProxyConfig::from_url("socks5://127.0.0.1:1080").expect("url"),
        )
        .await
        .expect("bridge start");
        let bridge_dbg = format!("{bridge:?}");
        assert!(bridge_dbg.contains("[REDACTED]"));
        assert!(!bridge_dbg.contains(&bridge.password));

        let (mut client, mut server) = tokio::io::duplex(1024);
        let srv = tokio::spawn(async move {
            let mut req_buf = [0u8; 256];
            let _ = server.read(&mut req_buf).await.expect("read req");
            server
                .write_all(b"HTTP/1.1 200 Connection established\r\nProxy-Agent: mock\r\n\r\nEARLY_PAYLOAD_BYTES")
                .await
                .expect("write resp+payload");
        });

        http_connect_handshake(&mut client, "149.154.167.50:443", None, None)
            .await
            .expect("connect handshake");
        let mut tail = [0u8; 19];
        client
            .read_exact(&mut tail)
            .await
            .expect("read early payload");
        assert_eq!(&tail, b"EARLY_PAYLOAD_BYTES");
        srv.await.expect("server task");
    }
}
