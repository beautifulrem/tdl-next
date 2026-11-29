use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};
use url::Url;

use crate::error::ProtocolError;

mod http_connect;
mod socks;
#[cfg(test)]
mod tests;
mod tls;

use socks::handle_socks5_client;
use tls::build_tls_connector;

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
