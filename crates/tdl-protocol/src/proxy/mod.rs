use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use url::Url;
use zeroize::{Zeroize as _, Zeroizing};

use crate::error::ProtocolError;

mod http_connect;
mod socks;
#[cfg(test)]
mod tests;
mod tls;

use socks::handle_socks5_client;
pub use tls::build_tls_client_config;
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

impl Drop for ProxyConfig {
    fn drop(&mut self) {
        if let Self::Socks5 {
            password: Some(pw), ..
        }
        | Self::HttpConnect {
            password: Some(pw), ..
        } = self
        {
            pw.zeroize();
        }
    }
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
    /// Parses `socks5://`, `socks5h://`, `http://`, or `https://` proxy URLs; an empty
    /// string or `direct` / `none` / `off` means no proxy.
    ///
    /// TLS verification is strictly enabled by default for `https://`.
    pub fn from_url(raw: &str) -> Result<Self, ProtocolError> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || ["direct", "none", "off"]
                .iter()
                .any(|word| trimmed.eq_ignore_ascii_case(word))
        {
            return Ok(Self::Direct);
        }
        let parsed = parse_proxy_url(trimmed)?;

        let host = parsed
            .host_str()
            .ok_or_else(|| ProtocolError::ProxyError("proxy URL missing host".to_string()))?
            .trim_matches(['[', ']'])
            .to_string();
        if host.is_empty() {
            return Err(ProtocolError::ProxyError(
                "proxy URL missing host".to_string(),
            ));
        }
        let username = if parsed.username().is_empty() {
            None
        } else {
            Some(decode_percent_utf8(parsed.username())?)
        };
        let password = match parsed.password() {
            Some(raw_pw) => Some(decode_percent_utf8(raw_pw)?),
            None => None,
        };

        let cfg = match parsed.scheme() {
            "socks5" | "socks5h" => {
                let port = parsed.port().unwrap_or(1080);
                Self::Socks5 {
                    host,
                    port,
                    username,
                    password,
                    remote_dns: parsed.scheme() == "socks5h",
                }
            }
            "http" => {
                let port = parsed.port().unwrap_or_else(|| {
                    if url_has_explicit_port(trimmed) {
                        parsed.port_or_known_default().unwrap_or(8080)
                    } else {
                        8080
                    }
                });
                Self::HttpConnect {
                    host,
                    port,
                    username,
                    password,
                    tls: false,
                    tls_verify: true,
                    custom_ca_pem: None,
                }
            }
            "https" => {
                let port = parsed.port().unwrap_or(443);
                Self::HttpConnect {
                    host,
                    port,
                    username,
                    password,
                    tls: true,
                    tls_verify: true,
                    custom_ca_pem: None,
                }
            }
            other => {
                return Err(ProtocolError::ProxyError(format!(
                    "unsupported proxy scheme '{other}'"
                )));
            }
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates proxy invariants: non-empty host without whitespace/controls, port in `1..=65535`,
    /// SOCKS5 credential length limits (`<= 255` bytes), and strict TLS verification / server name
    /// for HTTPS proxies.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::Direct => Ok(()),
            Self::Socks5 {
                host,
                port,
                username,
                password,
                ..
            } => {
                validate_proxy_host_port(host, *port)?;
                if username.as_deref().is_some_and(|u| u.len() > 255)
                    || password.as_deref().is_some_and(|p| p.len() > 255)
                {
                    return Err(ProtocolError::ProxyError(
                        "SOCKS5 username and password must each be at most 255 bytes".to_string(),
                    ));
                }
                Ok(())
            }
            Self::HttpConnect {
                host,
                port,
                tls,
                tls_verify,
                ..
            } => {
                validate_proxy_host_port(host, *port)?;
                if *tls {
                    if !*tls_verify {
                        return Err(ProtocolError::ProxyError(
                            "disabling TLS verification for HTTPS proxy is forbidden".to_string(),
                        ));
                    }
                    rustls::pki_types::ServerName::try_from(host.as_str()).map_err(|e| {
                        ProtocolError::ProxyError(format!(
                            "invalid HTTPS proxy TLS server name '{host}': {e}"
                        ))
                    })?;
                }
                Ok(())
            }
        }
    }

    /// Scheme used by proxy URLs and diagnostics, or `direct` for an unproxied connection.
    pub const fn scheme(&self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Socks5 {
                remote_dns: true, ..
            } => "socks5h",
            Self::Socks5 { .. } => "socks5",
            Self::HttpConnect { tls: true, .. } => "https",
            Self::HttpConnect { .. } => "http",
        }
    }

    /// Configured proxy host and port, without the authentication fields.
    pub fn host_port(&self) -> Option<(&str, u16)> {
        match self {
            Self::Direct => None,
            Self::Socks5 { host, port, .. } | Self::HttpConnect { host, port, .. } => {
                Some((host, *port))
            }
        }
    }

    /// Returns true if a proxy is configured (`!= Direct`).
    pub(crate) fn is_proxied(&self) -> bool {
        !matches!(self, Self::Direct)
    }
}

fn parse_proxy_url(trimmed: &str) -> Result<Url, ProtocolError> {
    if trimmed.bytes().any(|b| b.is_ascii_control()) {
        return Err(ProtocolError::ProxyError(
            "invalid proxy URL: control characters are not allowed".to_string(),
        ));
    }
    let Some((raw_scheme, after_scheme)) = trimmed.split_once("://") else {
        return Err(ProtocolError::ProxyError(
            "invalid proxy URL: missing '://' authority separator".to_string(),
        ));
    };
    if !crate::is_rfc3986_scheme(raw_scheme)
        || after_scheme.is_empty()
        || after_scheme.starts_with(['/', '\\'])
    {
        return Err(ProtocolError::ProxyError(
            "invalid proxy URL: malformed scheme or empty authority after '://'".to_string(),
        ));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|e| ProtocolError::ProxyError(format!("invalid proxy URL: {e}")))?;
    if !raw_scheme.eq_ignore_ascii_case(parsed.scheme()) {
        return Err(ProtocolError::ProxyError(
            "invalid proxy URL: scheme must immediately precede '://'".to_string(),
        ));
    }
    Ok(parsed)
}

fn validate_proxy_host_port(host: &str, port: u16) -> Result<(), ProtocolError> {
    if host.is_empty()
        || host
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(ProtocolError::ProxyError(
            "proxy host must be non-empty and contain no whitespace or control characters"
                .to_string(),
        ));
    }
    if port == 0 {
        return Err(ProtocolError::ProxyError(
            "proxy port must be in 1..=65535".to_string(),
        ));
    }
    Ok(())
}

/// Returns `true` when `raw`'s authority explicitly carries a numeric `:port`.
///
/// `url::Url::parse` normalizes away WHATWG default ports (e.g. `:80` on `http://`), so
/// `Url::port()` returns `None` for both `http://proxy` and `http://proxy:80`. Checking the
/// raw authority lets portless `http://` keep the conventional `8080` proxy default without
/// rewriting an explicit `:80`.
fn url_has_explicit_port(raw: &str) -> bool {
    let Some((raw_scheme, after_scheme)) = raw.split_once("://") else {
        return false;
    };
    if !crate::is_rfc3986_scheme(raw_scheme) {
        return false;
    }
    let authority = after_scheme
        .split(['/', '?', '#', '\\'])
        .next()
        .unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let port_part = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split_once("]:").map(|(_, p)| p)
    } else {
        host_port.rsplit_once(':').map(|(_, p)| p)
    };
    port_part.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Authenticated ephemeral loopback SOCKS5 bridge (`127.0.0.1:0`).
///
/// Allows `grammers-mtsender` (which natively supports only `socks5://`) to tunnel
/// uniformly through `socks5://`, `socks5h://`, `http://`, and `https://` proxies
/// with strict `rustls` certificate verification.
pub(crate) struct LoopbackSocksBridge {
    listen_addr: SocketAddr,
    username: String,
    password: Zeroizing<String>,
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
    /// Starts the loopback SOCKS5 bridge forwarding to `config` with an optional upstream
    /// TCP/TLS/SOCKS5/HTTP CONNECT timeout.
    pub(crate) async fn start_with_timeout(
        config: ProxyConfig,
        connect_timeout: Option<Duration>,
    ) -> Result<Self, ProtocolError> {
        if matches!(config, ProxyConfig::Direct) {
            return Err(ProtocolError::ProxyError(
                "cannot start proxy bridge for ProxyConfig::Direct".to_string(),
            ));
        }
        config.validate()?;

        let mut secret = Zeroizing::new([0u8; 32]);
        getrandom::fill(secret.as_mut())
            .map_err(|e| ProtocolError::ProxyError(format!("RNG failed: {e}")))?;
        let username = crate::encode_hex_lower(&secret[..16]);
        let password = Zeroizing::new(crate::encode_hex_lower(&secret[16..]));

        let tls_connector = build_tls_connector(&config).await?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| ProtocolError::ProxyError(format!("bridge bind failed: {e}")))?;
        let listen_addr = listener
            .local_addr()
            .map_err(|e| ProtocolError::ProxyError(format!("bridge local_addr failed: {e}")))?;

        const MAX_BRIDGE_TUNNELS: usize = 256;

        let shared_cfg = Arc::new(config);
        let auth_user = username.clone();
        let auth_pass = password.clone();
        let timeout_opt = connect_timeout.filter(|d| !d.is_zero());
        let tunnel_sem = Arc::new(Semaphore::new(MAX_BRIDGE_TUNNELS));
        let task = tokio::spawn(async move {
            let mut tunnels = JoinSet::new();
            loop {
                let permit = tokio::select! {
                    p = Arc::clone(&tunnel_sem).acquire_owned() => match p {
                        Ok(permit) => permit,
                        Err(_) => break,
                    },
                    Some(_) = tunnels.join_next(), if !tunnels.is_empty() => continue,
                };
                tokio::select! {
                    accept_res = listener.accept() => {
                        let (inbound, _peer) = match accept_res {
                            Ok(conn) => conn,
                            Err(err) => {
                                drop(permit);
                                tracing::warn!(error = %err, "loopback SOCKS5 bridge accept failed");
                                if !matches!(
                                    err.kind(),
                                    std::io::ErrorKind::ConnectionAborted
                                        | std::io::ErrorKind::ConnectionReset
                                        | std::io::ErrorKind::Interrupted
                                ) {
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                }
                                continue;
                            }
                        };
                        while tunnels.try_join_next().is_some() {}
                        let cfg = Arc::clone(&shared_cfg);
                        let tls = tls_connector.clone();
                        let u = auth_user.clone();
                        let p = auth_pass.clone();
                        tunnels.spawn(async move {
                            let _permit = permit;
                            let _ = handle_socks5_client(inbound, &cfg, tls, &u, &p, timeout_opt).await;
                        });
                    }
                    Some(_) = tunnels.join_next(), if !tunnels.is_empty() => {
                        drop(permit);
                    }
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
    pub(crate) fn socks5_url(&self) -> Zeroizing<String> {
        let addr = self.listen_addr.to_string();
        let mut url = Zeroizing::new(String::with_capacity(
            "socks5://".len() + self.username.len() + 1 + self.password.len() + 1 + addr.len(),
        ));
        url.push_str("socks5://");
        url.push_str(&self.username);
        url.push(':');
        url.push_str(self.password.as_str());
        url.push('@');
        url.push_str(&addr);
        url
    }
}

impl Drop for LoopbackSocksBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn decode_percent_utf8(raw: &str) -> Result<String, ProtocolError> {
    let bytes = raw.as_bytes();
    let mut out = Zeroizing::new(Vec::with_capacity(bytes.len()));
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ProtocolError::ProxyError(
                    "malformed percent-encoding in proxy credentials".to_string(),
                ));
            }
            let byte = crate::decode_hex_byte([bytes[i + 1], bytes[i + 2]]).ok_or_else(|| {
                ProtocolError::ProxyError(
                    "invalid hex digit in proxy credential percent-encoding".to_string(),
                )
            })?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = std::mem::take(&mut *out);
    String::from_utf8(decoded).map_err(|e| {
        e.into_bytes().zeroize();
        ProtocolError::ProxyError("proxy credentials are not valid UTF-8".to_string())
    })
}

/// Formats a host and port, adding brackets to a bare IPv6 address.
pub fn format_authority(host: &str, port: u16) -> String {
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}
