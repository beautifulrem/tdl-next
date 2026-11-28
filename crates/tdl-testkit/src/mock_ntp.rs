use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

const NTP_TO_UNIX_SECONDS: u64 = 2_208_988_800;

/// Local UDP SNTP v4 server (`127.0.0.1:0`) with configurable clock skew for offline testing.
#[derive(Debug)]
pub struct MockNtpServer {
    addr: SocketAddr,
    skew_ms: Arc<AtomicI64>,
    requests: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl MockNtpServer {
    /// Starts a local SNTP server with initial clock skew `skew_ms` (`server_time - local_time`).
    pub async fn start(skew_ms: i64) -> Self {
        let sock = UdpSocket::bind("127.0.0.1:0").await.expect("bind mock ntp");
        let addr = sock.local_addr().expect("mock ntp local_addr");
        let skew = Arc::new(AtomicI64::new(skew_ms));
        let requests = Arc::new(AtomicUsize::new(0));

        let skew_clone = Arc::clone(&skew);
        let req_clone = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            while let Ok((n, peer)) = sock.recv_from(&mut buf).await {
                if n < 48 {
                    continue;
                }
                req_clone.fetch_add(1, Ordering::AcqRel);

                let client_vn = (buf[0] >> 3) & 0x07;
                let vn = if client_vn == 0 { 4 } else { client_vn };

                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i128;
                let adjusted_ms = (now_ms + i128::from(skew_clone.load(Ordering::Acquire))).max(0);
                let unix_secs = (adjusted_ms / 1000) as u64;
                let rem_ms = (adjusted_ms % 1000) as u64;

                let ntp_secs = (unix_secs + NTP_TO_UNIX_SECONDS) as u32;
                let ntp_frac = ((rem_ms << 32) / 1000) as u32;

                let mut reply = [0u8; 48];
                // LI = 0, VN = req_vn, Mode = 4 (server)
                reply[0] = (vn << 3) | 4;
                reply[1] = 1; // Stratum 1
                reply[2] = buf[2]; // Poll
                reply[3] = (-20i8) as u8; // Precision
                // Origin timestamp = client transmit timestamp [40..48]
                reply[24..32].copy_from_slice(&buf[40..48]);
                // Receive & Transmit timestamps
                reply[32..36].copy_from_slice(&ntp_secs.to_be_bytes());
                reply[36..40].copy_from_slice(&ntp_frac.to_be_bytes());
                reply[40..44].copy_from_slice(&ntp_secs.to_be_bytes());
                reply[44..48].copy_from_slice(&ntp_frac.to_be_bytes());

                let _ = sock.send_to(&reply, peer).await;
            }
        });

        Self {
            addr,
            skew_ms: skew,
            requests,
            task,
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn set_skew_ms(&self, skew_ms: i64) {
        self.skew_ms.store(skew_ms, Ordering::Release);
    }

    pub fn requests_received(&self) -> usize {
        self.requests.load(Ordering::Acquire)
    }
}

impl Drop for MockNtpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
