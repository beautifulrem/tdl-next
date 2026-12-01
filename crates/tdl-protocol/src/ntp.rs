use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::{UdpSocket, lookup_host};
use tokio::time::timeout;

use crate::error::ProtocolError;

/// Seconds between NTP epoch (1900-01-01) and Unix epoch (1970-01-01).
const NTP_TO_UNIX_SECONDS: u64 = 2_208_988_800;

/// Queries an NTP server over UDP (SNTP v4, RFC 4330) and returns the signed clock offset
/// in milliseconds (`server_time - local_time`).
pub(crate) async fn query_ntp_offset_ms(
    server: &str,
    request_timeout: Duration,
) -> Result<i64, ProtocolError> {
    let target_addr = resolve_ntp_target(server, request_timeout).await?;
    let bind_addr = if target_addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };

    let socket = UdpSocket::bind(bind_addr)
        .await
        .map_err(|e| ProtocolError::TransientDisconnect(format!("NTP bind failed: {e}")))?;
    socket
        .connect(target_addr)
        .await
        .map_err(|e| ProtocolError::TransientDisconnect(format!("NTP connect failed: {e}")))?;

    let mut packet = [0u8; 48];
    // LI = 0, VN = 4, Mode = 3 (client)
    packet[0] = 0b00_100_011;
    // Randomize 8-byte client transmit timestamp as anti-spoofing nonce (RFC 4330 §3/§5).
    getrandom::fill(&mut packet[40..48])
        .map_err(|e| ProtocolError::ProtocolViolation(format!("NTP RNG failed: {e}")))?;
    if packet[40..48] == [0u8; 8] {
        packet[47] = 1;
    }

    let t1_ms = current_unix_millis()?;
    socket
        .send(&packet)
        .await
        .map_err(|e| ProtocolError::TransientDisconnect(format!("NTP send failed: {e}")))?;

    let mut resp = [0u8; 48];
    let n = timeout(request_timeout, socket.recv(&mut resp))
        .await
        .map_err(|_| ProtocolError::TransientDisconnect("NTP request timed out".to_string()))?
        .map_err(|e| ProtocolError::TransientDisconnect(format!("NTP recv failed: {e}")))?;
    let t4_ms = current_unix_millis()?;

    if n < 48 {
        return Err(ProtocolError::ProtocolViolation(format!(
            "short NTP response: {n} bytes"
        )));
    }

    let li = resp[0] >> 6;
    let mode = resp[0] & 0x07;
    let stratum = resp[1];
    if mode != 4 {
        return Err(ProtocolError::ProtocolViolation(format!(
            "invalid NTP response mode {mode} (expected 4)"
        )));
    }
    if li == 3 {
        return Err(ProtocolError::ProtocolViolation(
            "unsynchronized NTP server clock (LI=3)".to_string(),
        ));
    }
    if stratum == 0 || stratum > 15 {
        return Err(ProtocolError::ProtocolViolation(format!(
            "invalid or Kiss-o'-Death NTP stratum {stratum}"
        )));
    }
    if resp[24..32] != packet[40..48] {
        return Err(ProtocolError::ProtocolViolation(
            "NTP originate timestamp mismatch".to_string(),
        ));
    }

    let tx_secs = u32::from_be_bytes([resp[40], resp[41], resp[42], resp[43]]) as u64;
    let tx_frac = u32::from_be_bytes([resp[44], resp[45], resp[46], resp[47]]) as u64;
    if tx_secs < NTP_TO_UNIX_SECONDS {
        return Err(ProtocolError::ProtocolViolation(format!(
            "invalid NTP transmit timestamp {tx_secs}"
        )));
    }

    let server_unix_secs = tx_secs - NTP_TO_UNIX_SECONDS;
    let server_frac_ms = (tx_frac * 1000) >> 32;
    let server_ms = (server_unix_secs * 1000 + server_frac_ms) as i128;
    let local_mid_ms = ((t1_ms + t4_ms) / 2) as i128;
    let offset = (server_ms - local_mid_ms) as i64;
    Ok(offset)
}

async fn resolve_ntp_target(
    server: &str,
    request_timeout: Duration,
) -> Result<SocketAddr, ProtocolError> {
    let trimmed = server.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidLink("empty NTP server".to_string()));
    }
    if let Ok(sock_addr) = trimmed.parse::<SocketAddr>() {
        return Ok(sock_addr);
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, 123));
    }
    let host_port = if trimmed.contains(':') {
        trimmed.to_string()
    } else {
        format!("{trimmed}:123")
    };
    let mut addrs = timeout(request_timeout, lookup_host(&host_port))
        .await
        .map_err(|_| ProtocolError::TransientDisconnect("NTP DNS lookup timed out".to_string()))?
        .map_err(|e| ProtocolError::TransientDisconnect(format!("NTP DNS lookup failed: {e}")))?;
    addrs.next().ok_or_else(|| {
        ProtocolError::TransientDisconnect(format!("NTP DNS returned no addresses for '{trimmed}'"))
    })
}

fn current_unix_millis() -> Result<u64, ProtocolError> {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| ProtocolError::ProtocolViolation(format!("system clock before epoch: {e}")))?;
    Ok(dur.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queries_local_mock_ntp_server_and_validates_rfc4330_fields() {
        let srv = UdpSocket::bind("127.0.0.1:0").await.expect("bind ntp");
        let addr = srv.local_addr().expect("ntp addr");

        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 48];
            let (_, peer) = srv.recv_from(&mut buf).await.expect("recv");
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_secs()
                + 5;
            let ntp_secs = (now_unix + NTP_TO_UNIX_SECONDS) as u32;
            let mut reply = [0u8; 48];
            reply[0] = 0b00_100_100; // LI=0, VN=4, Mode=4
            reply[1] = 1; // Stratum 1
            reply[24..32].copy_from_slice(&buf[40..48]);
            reply[40..44].copy_from_slice(&ntp_secs.to_be_bytes());
            srv.send_to(&reply, peer).await.expect("send reply");
        });

        let offset_ms = query_ntp_offset_ms(&addr.to_string(), Duration::from_secs(2))
            .await
            .expect("query ntp");
        srv_task.await.expect("ntp task");
        assert!(
            (3500..=6500).contains(&offset_ms),
            "unexpected offset: {offset_ms}ms"
        );
    }

    #[tokio::test]
    async fn rejects_kod_stratum_zero_and_spoofed_originate_nonce() {
        let srv = UdpSocket::bind("127.0.0.1:0").await.expect("bind ntp");
        let addr = srv.local_addr().expect("ntp addr");

        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 48];
            // 1. Kiss-o'-Death (stratum 0)
            let (_, peer1) = srv.recv_from(&mut buf).await.expect("recv 1");
            let now_secs = (SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_secs()
                + NTP_TO_UNIX_SECONDS) as u32;
            let mut kod = [0u8; 48];
            kod[0] = 0b00_100_100;
            kod[1] = 0; // KoD!
            kod[24..32].copy_from_slice(&buf[40..48]);
            kod[40..44].copy_from_slice(&now_secs.to_be_bytes());
            srv.send_to(&kod, peer1).await.expect("send kod");

            // 2. Spoofed originate timestamp
            let (_, peer2) = srv.recv_from(&mut buf).await.expect("recv 2");
            let mut spoof = [0u8; 48];
            spoof[0] = 0b00_100_100;
            spoof[1] = 2;
            spoof[24..32].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef, 1, 2, 3, 4]);
            spoof[40..44].copy_from_slice(&now_secs.to_be_bytes());
            srv.send_to(&spoof, peer2).await.expect("send spoof");
        });

        assert!(
            query_ntp_offset_ms(&addr.to_string(), Duration::from_secs(2))
                .await
                .is_err()
        );
        assert!(
            query_ntp_offset_ms(&addr.to_string(), Duration::from_secs(2))
                .await
                .is_err()
        );
        srv_task.await.expect("ntp task");
    }

    #[tokio::test]
    async fn parses_bare_ipv6_and_queries_ipv6_loopback_if_available() {
        let parsed = resolve_ntp_target("2001:4860:4860::8888", Duration::from_secs(1))
            .await
            .expect("bare ipv6");
        assert_eq!(parsed.to_string(), "[2001:4860:4860::8888]:123");

        let Ok(srv) = UdpSocket::bind("[::1]:0").await else {
            return;
        };
        let addr = srv.local_addr().expect("v6 addr");
        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 48];
            let (_, peer) = srv.recv_from(&mut buf).await.expect("recv v6");
            let ntp_secs = (SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_secs()
                + NTP_TO_UNIX_SECONDS) as u32;
            let mut reply = [0u8; 48];
            reply[0] = 0b00_100_100;
            reply[1] = 1;
            reply[24..32].copy_from_slice(&buf[40..48]);
            reply[40..44].copy_from_slice(&ntp_secs.to_be_bytes());
            srv.send_to(&reply, peer).await.expect("send v6");
        });
        let _ = query_ntp_offset_ms(&addr.to_string(), Duration::from_secs(2))
            .await
            .expect("v6 ntp");
        srv_task.await.expect("v6 task");
    }
}
