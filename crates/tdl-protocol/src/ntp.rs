use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::error::ProtocolError;

/// Seconds between NTP epoch (1900-01-01) and Unix epoch (1970-01-01).
const NTP_TO_UNIX_SECONDS: u64 = 2_208_988_800;

/// Queries an NTP server over UDP (SNTP v4) and returns the signed clock offset
/// in milliseconds (`server_time - local_time`).
pub async fn query_ntp_offset_ms(
    server: &str,
    request_timeout: Duration,
) -> Result<i64, ProtocolError> {
    let target = if server.contains(':') {
        server.to_string()
    } else {
        format!("{server}:123")
    };

    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| ProtocolError::TransientDisconnect(format!("NTP bind failed: {e}")))?;
    socket
        .connect(&target)
        .await
        .map_err(|e| ProtocolError::TransientDisconnect(format!("NTP connect failed: {e}")))?;

    let mut packet = [0u8; 48];
    // LI = 0, VN = 4, Mode = 3 (client)
    packet[0] = 0b00_100_011;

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
    async fn queries_local_mock_ntp_server() {
        let srv = UdpSocket::bind("127.0.0.1:0").await.expect("bind ntp");
        let addr = srv.local_addr().expect("ntp addr");

        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 48];
            let (_, peer) = srv.recv_from(&mut buf).await.expect("recv");
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_secs()
                + 5; // simulate +5s server clock
            let ntp_secs = (now_unix + NTP_TO_UNIX_SECONDS) as u32;
            let mut reply = [0u8; 48];
            reply[0] = 0b00_100_100; // Mode 4 = server
            reply[40..44].copy_from_slice(&ntp_secs.to_be_bytes());
            srv.send_to(&reply, peer).await.expect("send reply");
        });

        let offset_ms = query_ntp_offset_ms(&addr.to_string(), Duration::from_secs(2))
            .await
            .expect("query ntp");
        srv_task.await.expect("ntp task");
        // Should be close to +5000ms (allowing fractional second truncation + scheduling)
        assert!(
            (3500..=6500).contains(&offset_ms),
            "unexpected offset: {offset_ms}ms"
        );
    }
}
