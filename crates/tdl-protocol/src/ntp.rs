use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::{UdpSocket, lookup_host};
use tokio::time::{Instant, timeout};

use crate::error::ProtocolError;

/// Seconds between NTP epoch (1900-01-01) and Unix epoch (1970-01-01).
const NTP_TO_UNIX_SECONDS: u64 = 2_208_988_800;

/// Queries an NTP server over UDP (SNTP v4, RFC 4330) and returns the signed clock offset
/// in milliseconds (`server_time - local_time`).
pub(crate) async fn query_ntp_offset_ms(
    server: &str,
    request_timeout: Duration,
) -> Result<i64, ProtocolError> {
    let bounded_timeout = request_timeout.min(Duration::from_secs(60));
    let now = Instant::now();
    let deadline = now
        .checked_add(bounded_timeout)
        .unwrap_or_else(|| now + Duration::from_secs(60));
    let targets = resolve_ntp_targets(server, bounded_timeout).await?;
    query_ntp_targets(&targets, deadline).await
}

async fn query_ntp_targets(
    targets: &[SocketAddr],
    deadline: Instant,
) -> Result<i64, ProtocolError> {
    let mut last_err = None;
    for (idx, &target_addr) in targets.iter().enumerate() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(last_err.unwrap_or_else(|| {
                ProtocolError::TransientDisconnect("NTP request timed out".to_string())
            }));
        }
        let remaining_candidates = (targets.len() - idx) as u32;
        let attempt_timeout = (remaining / remaining_candidates).max(Duration::from_millis(1));
        match query_ntp_addr(target_addr, attempt_timeout).await {
            Ok(offset) => return Ok(offset),
            Err(err) => {
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        ProtocolError::TransientDisconnect("NTP request failed for all addresses".to_string())
    }))
}

async fn query_ntp_addr(
    target_addr: SocketAddr,
    attempt_timeout: Duration,
) -> Result<i64, ProtocolError> {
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
    let n = timeout(attempt_timeout, socket.recv(&mut resp))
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

    let rx_secs = u32::from_be_bytes([resp[32], resp[33], resp[34], resp[35]]);
    let rx_frac = u32::from_be_bytes([resp[36], resp[37], resp[38], resp[39]]);
    let tx_secs = u32::from_be_bytes([resp[40], resp[41], resp[42], resp[43]]);
    let tx_frac = u32::from_be_bytes([resp[44], resp[45], resp[46], resp[47]]);
    let t2_ms = ntp_timestamp_to_unix_ms(rx_secs, rx_frac)?;
    let t3_ms = ntp_timestamp_to_unix_ms(tx_secs, tx_frac)?;
    clock_offset_ms(t1_ms, t2_ms, t3_ms, t4_ms)
}

/// RFC 5905 §8. Widen before subtracting so negative offsets and the sum of
/// the two differences fit even when the clocks are far apart.
fn clock_offset_ms(t1: u64, t2: u64, t3: u64, t4: u64) -> Result<i64, ProtocolError> {
    let forward = i128::from(t2) - i128::from(t1);
    let reverse = i128::from(t3) - i128::from(t4);
    i64::try_from((forward + reverse) / 2).map_err(|_| {
        ProtocolError::ProtocolViolation("NTP clock offset out of i64 range".to_string())
    })
}

/// Converts a 64-bit NTP receive or transmit timestamp to Unix milliseconds,
/// supporting both Era 0 (1970–2036, MSB set) and Era 1 (2036–2104, MSB clear) per RFC 4330 §3.
fn ntp_timestamp_to_unix_ms(tx_secs: u32, tx_frac: u32) -> Result<u64, ProtocolError> {
    if tx_secs == 0 && tx_frac == 0 {
        return Err(ProtocolError::ProtocolViolation(
            "invalid zero NTP timestamp".to_string(),
        ));
    }
    let tx_secs_u64 = u64::from(tx_secs);
    let server_unix_secs = if (tx_secs & 0x8000_0000) != 0 {
        tx_secs_u64
            .checked_sub(NTP_TO_UNIX_SECONDS)
            .ok_or_else(|| {
                ProtocolError::ProtocolViolation(format!("pre-epoch NTP timestamp {tx_secs}"))
            })?
    } else {
        (1u64 << 32) + tx_secs_u64 - NTP_TO_UNIX_SECONDS
    };
    let server_frac_ms = (u64::from(tx_frac) * 1000) >> 32;
    Ok(server_unix_secs * 1000 + server_frac_ms)
}

fn select_candidate_addrs(addrs: impl IntoIterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    const MAX_CANDIDATES: usize = 4;
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    let mut first_is_v6 = None;
    for addr in addrs {
        if first_is_v6.is_none() {
            first_is_v6 = Some(addr.is_ipv6());
        }
        let bucket = if addr.is_ipv6() { &mut v6 } else { &mut v4 };
        if bucket.len() < MAX_CANDIDATES && !bucket.contains(&addr) {
            bucket.push(addr);
        }
    }
    let (primary, secondary) = if first_is_v6.unwrap_or(false) {
        (v6, v4)
    } else {
        (v4, v6)
    };
    let mut out = Vec::with_capacity(MAX_CANDIDATES);
    let mut p = primary.into_iter();
    let mut s = secondary.into_iter();
    while out.len() < MAX_CANDIDATES {
        match (p.next(), s.next()) {
            (Some(a), Some(b)) => {
                out.push(a);
                if out.len() < MAX_CANDIDATES {
                    out.push(b);
                }
            }
            (Some(a), None) | (None, Some(a)) => out.push(a),
            (None, None) => break,
        }
    }
    out
}

async fn resolve_ntp_targets(
    server: &str,
    request_timeout: Duration,
) -> Result<Vec<SocketAddr>, ProtocolError> {
    let trimmed = server.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidLink("empty NTP server".to_string()));
    }
    if let Ok(sock_addr) = trimmed.parse::<SocketAddr>() {
        return Ok(vec![sock_addr]);
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, 123)]);
    }
    let host_port = if trimmed.contains(':') {
        trimmed.to_string()
    } else {
        format!("{trimmed}:123")
    };
    let addrs = timeout(request_timeout, lookup_host(&host_port))
        .await
        .map_err(|_| ProtocolError::TransientDisconnect("NTP DNS lookup timed out".to_string()))?
        .map_err(|e| ProtocolError::TransientDisconnect(format!("NTP DNS lookup failed: {e}")))?;
    let selected = select_candidate_addrs(addrs);
    if selected.is_empty() {
        return Err(ProtocolError::TransientDisconnect(format!(
            "NTP DNS returned no addresses for '{trimmed}'"
        )));
    }
    Ok(selected)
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

    #[test]
    fn offset_excludes_server_processing_time() {
        // Five milliseconds each way and 400 ms inside the server.
        assert_eq!(
            clock_offset_ms(1000, 1005, 1405, 1410).expect("same clock"),
            0
        );
        assert_eq!(clock_offset_ms(1000, 1085, 1485, 1410).expect("ahead"), 80);
        assert_eq!(clock_offset_ms(1000, 925, 1325, 1410).expect("behind"), -80);
        assert!(clock_offset_ms(0, u64::MAX, u64::MAX, 0).is_err());
    }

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
            reply[32..36].copy_from_slice(&ntp_secs.to_be_bytes());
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
        let parsed = resolve_ntp_targets("2001:4860:4860::8888", Duration::from_secs(1))
            .await
            .expect("bare ipv6");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].to_string(), "[2001:4860:4860::8888]:123");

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
            reply[32..36].copy_from_slice(&ntp_secs.to_be_bytes());
            reply[40..44].copy_from_slice(&ntp_secs.to_be_bytes());
            srv.send_to(&reply, peer).await.expect("send v6");
        });
        let _ = query_ntp_offset_ms(&addr.to_string(), Duration::from_secs(2))
            .await
            .expect("v6 ntp");
        srv_task.await.expect("v6 task");
    }

    #[test]
    fn ntp_timestamp_handles_era0_era1_rollover_and_rejects_invalid() {
        // Zero timestamp is unsynchronized per RFC 4330 §5.
        assert!(ntp_timestamp_to_unix_ms(0, 0).is_err());
        // Pre-1970 Era 0 timestamp (MSB set, below 1970 offset) is rejected.
        assert!(ntp_timestamp_to_unix_ms(0x8000_0001, 0).is_err());

        // Era 0 boundary: exact Unix epoch (1970-01-01T00:00:00Z).
        assert_eq!(
            ntp_timestamp_to_unix_ms(NTP_TO_UNIX_SECONDS as u32, 0).expect("unix epoch"),
            0
        );
        // Era 0 final second (2036-02-07T06:28:15.500Z).
        let era0_last = ntp_timestamp_to_unix_ms(u32::MAX, 0x8000_0000).expect("era0 last");
        assert_eq!(
            era0_last,
            (u64::from(u32::MAX) - NTP_TO_UNIX_SECONDS) * 1000 + 500
        );
        // Era 1 first non-zero second (2036-02-07T06:28:17.000Z).
        let era1_one = ntp_timestamp_to_unix_ms(1, 0).expect("era1 +1s");
        assert_eq!(era1_one, ((1u64 << 32) + 1 - NTP_TO_UNIX_SECONDS) * 1000);
        assert_eq!(era1_one - (era0_last - 500), 2000);
    }

    #[tokio::test]
    async fn falls_back_across_multiple_resolved_targets() {
        // Interleaves address families so an unreachable primary family falls back immediately.
        let v6_a: SocketAddr = "[2001:db8::1]:123".parse().expect("v6_a");
        let v6_b: SocketAddr = "[2001:db8::2]:123".parse().expect("v6_b");
        let v4_a: SocketAddr = "198.51.100.1:123".parse().expect("v4_a");
        let interleaved = select_candidate_addrs([v6_a, v6_b, v4_a]);
        assert_eq!(interleaved, vec![v6_a, v4_a, v6_b]);

        // Bind a blackhole socket (never replies) and a working mock NTP server.
        let blackhole = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind blackhole");
        let blackhole_addr = blackhole.local_addr().expect("blackhole addr");
        let srv = UdpSocket::bind("127.0.0.1:0").await.expect("bind ntp");
        let srv_addr = srv.local_addr().expect("ntp addr");

        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 48];
            let (_, peer) = srv.recv_from(&mut buf).await.expect("recv");
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_secs();
            let ntp_secs = (now_unix + NTP_TO_UNIX_SECONDS) as u32;
            let mut reply = [0u8; 48];
            reply[0] = 0b00_100_100;
            reply[1] = 1;
            reply[24..32].copy_from_slice(&buf[40..48]);
            reply[32..36].copy_from_slice(&ntp_secs.to_be_bytes());
            reply[40..44].copy_from_slice(&ntp_secs.to_be_bytes());
            srv.send_to(&reply, peer).await.expect("send reply");
        });

        let offset_ms = query_ntp_targets(
            &[blackhole_addr, srv_addr],
            Instant::now() + Duration::from_millis(600),
        )
        .await
        .expect("should fall back to second target");
        srv_task.await.expect("srv task");
        assert!(
            offset_ms.abs() < 2000,
            "unexpected fallback offset: {offset_ms}ms"
        );
    }

    #[tokio::test]
    async fn falls_back_after_invalid_response() {
        let invalid = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind invalid ntp");
        let invalid_addr = invalid.local_addr().expect("invalid addr");
        let valid = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind valid ntp");
        let valid_addr = valid.local_addr().expect("valid addr");

        let invalid_task = tokio::spawn(async move {
            let mut buf = [0u8; 48];
            let (_, peer) = invalid.recv_from(&mut buf).await.expect("recv invalid");
            invalid
                .send_to(&[0u8; 1], peer)
                .await
                .expect("send invalid reply");
        });
        let valid_task = tokio::spawn(async move {
            let mut buf = [0u8; 48];
            let (_, peer) = valid.recv_from(&mut buf).await.expect("recv valid");
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_secs();
            let ntp_secs = (now_secs + NTP_TO_UNIX_SECONDS) as u32;
            let mut reply = [0u8; 48];
            reply[0] = 0b00_100_100;
            reply[1] = 1;
            reply[24..32].copy_from_slice(&buf[40..48]);
            reply[32..36].copy_from_slice(&ntp_secs.to_be_bytes());
            reply[40..44].copy_from_slice(&ntp_secs.to_be_bytes());
            valid.send_to(&reply, peer).await.expect("send valid reply");
        });

        let offset_ms = query_ntp_targets(
            &[invalid_addr, valid_addr],
            Instant::now() + Duration::from_millis(600),
        )
        .await
        .expect("should fall back after invalid response");
        invalid_task.await.expect("invalid task");
        valid_task.await.expect("valid task");
        assert!(
            offset_ms.abs() < 2000,
            "unexpected fallback offset: {offset_ms}ms"
        );
    }
}
