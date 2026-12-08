use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use zeroize::Zeroizing;

use super::http_connect::dial_upstream;
use super::{ProxyConfig, format_authority};
use crate::constant_time_eq;
use crate::error::ProtocolError;
use crate::timeout::with_timeout;

/// Performs an RFC 1928 / RFC 1929 SOCKS5 client CONNECT handshake over `stream`.
///
/// Supports single-sided or empty-side RFC 1929 credentials (`0..=255` byte `ULEN`/`PLEN`,
/// e.g. `socks5h://token_only@...` or `socks5://:pass@...`) while zeroizing the auth frame.
pub(super) async fn socks5_client_handshake(
    stream: &mut TcpStream,
    target_authority: &str,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<(), ProtocolError> {
    let connect_req = encode_socks5_connect_request(target_authority)?;
    let use_auth = username.is_some() || password.is_some();
    let user_bytes = username.unwrap_or("").as_bytes();
    let pass_bytes = password.unwrap_or("").as_bytes();
    if use_auth && (user_bytes.len() > 255 || pass_bytes.len() > 255) {
        return Err(ProtocolError::ProxyError(
            "SOCKS5 username and password must each be at most 255 bytes".to_string(),
        ));
    }

    let greeting: &[u8] = if use_auth {
        &[0x05, 0x02, 0x02, 0x00]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream
        .write_all(greeting)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 greeting write failed: {e}")))?;
    let mut choice = [0u8; 2];
    stream
        .read_exact(&mut choice)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 greeting reply failed: {e}")))?;
    if choice[0] != 0x05 {
        return Err(ProtocolError::ProxyError(
            "invalid SOCKS5 server version".to_string(),
        ));
    }
    match choice[1] {
        0x00 => {}
        0x02 if use_auth => {
            let mut auth =
                Zeroizing::new(Vec::with_capacity(3 + user_bytes.len() + pass_bytes.len()));
            auth.push(0x01);
            auth.push(user_bytes.len() as u8);
            auth.extend_from_slice(user_bytes);
            auth.push(pass_bytes.len() as u8);
            auth.extend_from_slice(pass_bytes);
            stream
                .write_all(&auth)
                .await
                .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 auth write failed: {e}")))?;
            let mut ack = [0u8; 2];
            stream
                .read_exact(&mut ack)
                .await
                .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 auth reply failed: {e}")))?;
            if ack[0] != 0x01 || ack[1] != 0x00 {
                return Err(ProtocolError::ProxyError(
                    "SOCKS5 username/password authentication rejected".to_string(),
                ));
            }
        }
        0xFF => {
            return Err(ProtocolError::ProxyError(
                "SOCKS5 proxy rejected offered authentication methods".to_string(),
            ));
        }
        other => {
            return Err(ProtocolError::ProxyError(format!(
                "SOCKS5 proxy selected unsupported authentication method {other:#04x}"
            )));
        }
    }

    stream
        .write_all(&connect_req)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 CONNECT write failed: {e}")))?;
    let mut rep = [0u8; 4];
    stream
        .read_exact(&mut rep)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 CONNECT reply failed: {e}")))?;
    if rep[0] != 0x05 {
        return Err(ProtocolError::ProxyError(
            "invalid SOCKS5 CONNECT reply version".to_string(),
        ));
    }
    if rep[1] != 0x00 {
        return Err(ProtocolError::ProxyError(format!(
            "SOCKS5 CONNECT failed with reply code {:#04x}",
            rep[1]
        )));
    }
    let tail_len = match rep[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let domain_len = stream
                .read_u8()
                .await
                .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 bind len failed: {e}")))?;
            usize::from(domain_len) + 2
        }
        other => {
            return Err(ProtocolError::ProxyError(format!(
                "SOCKS5 proxy returned unsupported bind address type {other:#04x}"
            )));
        }
    };
    let mut discard = vec![0u8; tail_len];
    stream
        .read_exact(&mut discard)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 bind addr read failed: {e}")))?;
    Ok(())
}

pub(super) fn encode_socks5_connect_request(
    target_authority: &str,
) -> Result<Vec<u8>, ProtocolError> {
    let mut req = Vec::with_capacity(32);
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(addr) = target_authority.parse::<SocketAddr>() {
        match addr {
            SocketAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.ip().octets());
                req.extend_from_slice(&v4.port().to_be_bytes());
            }
            SocketAddr::V6(v6) => {
                if v6.scope_id() != 0 {
                    return Err(ProtocolError::ProxyError(format!(
                        "scoped IPv6 target '{target_authority}' is not supported by SOCKS5"
                    )));
                }
                if let Some(v4) = v6.ip().to_ipv4_mapped() {
                    req.push(0x01);
                    req.extend_from_slice(&v4.octets());
                } else {
                    req.push(0x04);
                    req.extend_from_slice(&v6.ip().octets());
                }
                req.extend_from_slice(&v6.port().to_be_bytes());
            }
        }
        return Ok(req);
    }

    if target_authority.starts_with('[') {
        return Err(ProtocolError::ProxyError(format!(
            "invalid bracketed SOCKS5 target '{target_authority}'"
        )));
    }
    let (host, port_str) = target_authority.rsplit_once(':').ok_or_else(|| {
        ProtocolError::ProxyError(format!("invalid SOCKS5 target '{target_authority}'"))
    })?;
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ProtocolError::ProxyError(format!(
            "invalid SOCKS5 target port in '{target_authority}'"
        )));
    }
    let port: u16 = port_str.parse().map_err(|_| {
        ProtocolError::ProxyError(format!(
            "invalid SOCKS5 target port in '{target_authority}'"
        ))
    })?;
    let host_bytes = host.as_bytes();
    if host_bytes.is_empty()
        || host_bytes.len() > 255
        || host_bytes.iter().any(|&b| {
            b.is_ascii_control() || b.is_ascii_whitespace() || matches!(b, b':' | b'[' | b']')
        })
    {
        return Err(ProtocolError::ProxyError(format!(
            "invalid SOCKS5 target host in '{target_authority}'"
        )));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    req.push(0x01);
                    req.extend_from_slice(&v4.octets());
                } else {
                    req.push(0x04);
                    req.extend_from_slice(&v6.octets());
                }
            }
        }
        req.extend_from_slice(&port.to_be_bytes());
        return Ok(req);
    }
    req.push(0x03);
    req.push(host_bytes.len() as u8);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&port.to_be_bytes());
    Ok(req)
}

pub(super) async fn handle_socks5_client(
    mut client: TcpStream,
    config: &ProxyConfig,
    tls: Option<TlsConnector>,
    expected_user: &str,
    expected_pass: &str,
    connect_timeout: Option<Duration>,
) -> Result<(), ProtocolError> {
    const DEFAULT_BRIDGE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
    let handshake_timeout = Some(crate::timeout::capped(
        connect_timeout,
        DEFAULT_BRIDGE_HANDSHAKE_TIMEOUT,
    ));
    let target_authority = with_timeout(
        handshake_timeout,
        read_socks5_connect_request(&mut client, expected_user, expected_pass),
    )
    .await
    .map_err(|dur| {
        ProtocolError::ProxyError(format!(
            "SOCKS5 bridge client handshake timed out after {dur:?}"
        ))
    })??;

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
    negotiate_socks5_auth(client, expected_user, expected_pass).await?;
    read_socks5_target(client).await
}

async fn negotiate_socks5_auth(
    client: &mut TcpStream,
    expected_user: &str,
    expected_pass: &str,
) -> Result<(), ProtocolError> {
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
    let mut pbuf = Zeroizing::new(vec![0u8; plen as usize]);
    client
        .read_exact(&mut pbuf)
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 pass read failed: {e}")))?;

    let user_ok = constant_time_eq(&ubuf, expected_user.as_bytes());
    let pass_ok = constant_time_eq(&pbuf, expected_pass.as_bytes());
    if !(user_ok & pass_ok) {
        let _ = client.write_all(&[0x01, 0x01]).await;
        return Err(ProtocolError::ProxyError(
            "SOCKS5 bridge authentication rejected".to_string(),
        ));
    }
    client
        .write_all(&[0x01, 0x00])
        .await
        .map_err(|e| ProtocolError::ProxyError(format!("SOCKS5 auth ack write failed: {e}")))?;
    Ok(())
}

async fn read_socks5_target(client: &mut TcpStream) -> Result<String, ProtocolError> {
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
            let v6 = Ipv6Addr::from(ip);
            match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4).to_string(),
                None => IpAddr::V6(v6).to_string(),
            }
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
                || domain_str.bytes().any(|b| {
                    b.is_ascii_control()
                        || b.is_ascii_whitespace()
                        || matches!(b, b':' | b'[' | b']')
                })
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn read_socks5_target_unwraps_ipv4_mapped_ipv6_to_ipv4() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let mapped = Ipv4Addr::new(198, 51, 100, 1).to_ipv6_mapped().octets();
        let writer = tokio::spawn(async move {
            let mut client = TcpStream::connect(addr).await.expect("connect");
            let mut req = Vec::with_capacity(22);
            req.extend_from_slice(&[0x05, 0x01, 0x00, 0x04]);
            req.extend_from_slice(&mapped);
            req.extend_from_slice(&443u16.to_be_bytes());
            client.write_all(&req).await.expect("write");
        });
        let (mut server, _) = listener.accept().await.expect("accept");
        let authority = read_socks5_target(&mut server)
            .await
            .expect("parse socks5 target");
        writer.await.expect("writer join");
        assert_eq!(authority, "198.51.100.1:443");
    }
}
