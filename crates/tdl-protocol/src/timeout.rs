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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_clamps_large_limits_and_falls_back_on_none_or_zero() {
        let cap = Duration::from_secs(10);
        assert_eq!(capped(None, cap), cap);
        assert_eq!(capped(Some(Duration::ZERO), cap), cap);
        assert_eq!(capped(Some(Duration::from_secs(300)), cap), cap);
        assert_eq!(
            capped(Some(Duration::from_millis(250)), cap),
            Duration::from_millis(250)
        );
    }
}
