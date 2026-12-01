//! Process-wide view of whether Telegram is answering, for front ends that want to tell
//! the user "connecting…" or "retrying…" while an RPC is stuck on the network.
//!
//! Every MTProto RPC is recorded from send to reply. A reply of any kind (including an RPC
//! error such as `FLOOD_WAIT`) proves the server is reachable; an I/O, transport or
//! timeout failure counts as a failed attempt.

use std::sync::OnceLock;
use std::time::Instant;

use grammers_mtsender::InvocationError;
use tokio::sync::watch;

/// Snapshot of the connection to Telegram.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetStatus {
    /// RPCs waiting for a reply right now.
    pub in_flight: u32,
    /// Start of the current wait: when an RPC was sent with none in flight, moved to the
    /// latest completion while others are still waiting. `None` when nothing is waiting.
    pub waiting_since: Option<Instant>,
    /// DC of the most recent RPC.
    pub dc_id: i32,
    /// Whether any reply has arrived since the last failure.
    pub connected: bool,
    /// Failed attempts since the last reply.
    pub failures: u32,
    /// The last network failure, for display.
    pub last_error: Option<String>,
}

fn channel() -> &'static watch::Sender<NetStatus> {
    static TX: OnceLock<watch::Sender<NetStatus>> = OnceLock::new();
    TX.get_or_init(|| watch::Sender::new(NetStatus::default()))
}

/// Subscribes to connection status changes.
pub fn subscribe() -> watch::Receiver<NetStatus> {
    channel().subscribe()
}

/// Records one RPC from send to reply.
pub(crate) async fn track<T, F>(dc_id: i32, fut: F) -> Result<T, InvocationError>
where
    F: std::future::Future<Output = Result<T, InvocationError>>,
{
    channel().send_modify(|s| {
        s.in_flight += 1;
        s.dc_id = dc_id;
        s.waiting_since.get_or_insert_with(Instant::now);
    });
    // Restores `in_flight` even when the caller drops the future mid-flight.
    struct Done(bool);
    impl Drop for Done {
        fn drop(&mut self) {
            if !self.0 {
                channel().send_modify(|s| {
                    s.in_flight = s.in_flight.saturating_sub(1);
                    if s.in_flight == 0 {
                        s.waiting_since = None;
                    }
                });
            }
        }
    }
    let mut guard = Done(false);
    let res = fut.await;
    guard.0 = true;
    channel().send_modify(|s| {
        s.in_flight = s.in_flight.saturating_sub(1);
        s.waiting_since = if s.in_flight == 0 {
            None
        } else {
            Some(Instant::now())
        };
        match &res {
            Ok(_) | Err(InvocationError::Rpc(_)) => {
                s.connected = true;
                s.failures = 0;
                s.last_error = None;
            }
            Err(err) => {
                s.connected = false;
                s.failures = s.failures.saturating_add(1);
                s.last_error = Some(err.to_string());
            }
        }
    });
    res
}
