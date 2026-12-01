//! Optional deadlines shared by RPCs, handshakes and proxy dials: `None` or a zero
//! duration means no limit.

use std::future::Future;
use std::time::Duration;

/// Runs `fut` under `limit`, returning `Err(limit)` when it expires so each caller maps
/// the timeout to its own error.
pub(crate) async fn with_timeout<F: Future>(
    limit: Option<Duration>,
    fut: F,
) -> Result<F::Output, Duration> {
    match limit.filter(|d| !d.is_zero()) {
        Some(dur) => tokio::time::timeout(dur, fut).await.map_err(|_| dur),
        None => Ok(fut.await),
    }
}

/// `limit` capped at `cap`, or `cap` itself when there is no limit.
pub(crate) fn capped(limit: Option<Duration>, cap: Duration) -> Duration {
    limit.filter(|d| !d.is_zero()).map_or(cap, |d| d.min(cap))
}
