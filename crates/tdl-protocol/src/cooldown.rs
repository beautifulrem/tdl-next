//! A single media operation may call several data centers. Check the destination
//! immediately before each RPC, outside the network timeout.

use std::cell::Cell;
use std::time::{Duration, Instant};

struct DcWait {
    remaining: Box<dyn Fn(i32) -> Option<Duration> + Send>,
    elapsed: Cell<Duration>,
}

tokio::task_local! {
    static DC_WAIT: DcWait;
}

/// Applies the caller's cooldowns to nested RPCs on the current future only.
/// Returns the result and the elapsed time excluding waits. Dropping the future
/// cancels a pending wait without affecting other operations on the same backend.
pub async fn with_dc_cooldowns<F: Future>(
    remaining: impl Fn(i32) -> Option<Duration> + Send + 'static,
    operation: F,
) -> (F::Output, Duration) {
    let wait = DcWait {
        remaining: Box::new(remaining),
        elapsed: Cell::new(Duration::ZERO),
    };
    DC_WAIT
        .scope(wait, async move {
            let started = Instant::now();
            let result = operation.await;
            let waited = DC_WAIT.with(|w| w.elapsed.get());
            (result, started.elapsed().saturating_sub(waited))
        })
        .await
}

pub(crate) async fn wait_for_dc(dc_id: i32) {
    // A concurrent flood response may extend the deadline while we sleep.
    while let Ok(Some(delay)) = DC_WAIT.try_with(|w| (w.remaining)(dc_id)) {
        if delay.is_zero() {
            break;
        }
        let started = Instant::now();
        tokio::time::sleep(delay).await;
        DC_WAIT.with(|w| w.elapsed.set(w.elapsed.get() + started.elapsed()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn dc_wait_rechecks_extensions_and_excludes_them_from_rpc_time() {
        let checks = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&checks);
        let start = Instant::now();
        let delay = Duration::from_millis(15);
        let (_, rtt) = with_dc_cooldowns(
            move |dc| {
                assert_eq!(dc, 2);
                (count.fetch_add(1, Ordering::Relaxed) < 2).then_some(delay)
            },
            wait_for_dc(2),
        )
        .await;
        assert_eq!(checks.load(Ordering::Relaxed), 3);
        assert!(start.elapsed().saturating_sub(rtt) >= delay * 2);
    }

    #[tokio::test]
    async fn interleaved_calls_keep_their_own_dc_waits() {
        let scoped = |dc| {
            with_dc_cooldowns(
                move |actual| {
                    assert_eq!(actual, dc);
                    None
                },
                async move {
                    tokio::task::yield_now().await;
                    wait_for_dc(dc).await;
                },
            )
        };
        tokio::join!(scoped(1), scoped(2), wait_for_dc(3));
    }
}
