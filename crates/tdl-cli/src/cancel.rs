//! Signal registration, command cancellation and bounded shutdown.
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use crate::config::SIGNAL_SHUTDOWN_TIMEOUT;
use crate::exit_code::{CliError, CliExit};
use tdl_engine::{CancelToken, EngineError};

/// Spawns OS signal listeners (`SIGHUP`, `SIGINT`, `SIGTERM`) that cooperatively cancel `cancel`
/// and record the received signal number (`1`, `2`, or `15`) into `sig_num`.
///
/// Signal handlers are registered synchronously before returning so signals arriving
/// immediately after (e.g. right after an interactive prompt prints) are never lost.
pub(crate) fn spawn_cancel_watcher(
    cancel: CancelToken,
    sig_num: Arc<AtomicI32>,
) -> (Arc<AtomicI32>, impl Drop) {
    let guard = cancel.clone().drop_guard();
    let sig_out = Arc::clone(&sig_num);

    #[cfg(unix)]
    {
        use tokio::signal::unix::{Signal, SignalKind, signal};
        async fn recv_signal(sig: Option<&mut Signal>) {
            match sig {
                Some(sig) => {
                    sig.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        let mut sigint = signal(SignalKind::interrupt()).ok();
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();
        if sigint.is_some() || sigterm.is_some() || sighup.is_some() {
            tokio::spawn(async move {
                let sig = tokio::select! {
                    () = recv_signal(sigint.as_mut()) => Some(2),
                    () = recv_signal(sigterm.as_mut()) => Some(15),
                    () = recv_signal(sighup.as_mut()) => Some(1),
                    () = cancel.cancelled() => None,
                };
                if let Some(code) = sig {
                    let _ = sig_out.compare_exchange(0, code, Ordering::AcqRel, Ordering::Acquire);
                    cancel.cancel();
                }
            });
        }
    }

    #[cfg(not(unix))]
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                let _ = sig_out.compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire);
                cancel.cancel();
            }
            _ = cancel.cancelled() => {}
        }
    });

    (sig_num, guard)
}

pub(crate) fn interrupted_signal(sig_num: &AtomicI32) -> Option<i32> {
    let v = sig_num.load(Ordering::Acquire);
    (v != 0).then_some(v)
}

/// The error for work stopped by its cancel token: the signal that fired it, if any.
pub(crate) fn cancel_error(sig_num: &AtomicI32) -> CliError {
    match interrupted_signal(sig_num) {
        Some(sig) => CliError::Signal(sig),
        None => CliError::Engine(EngineError::Canceled),
    }
}

/// How long to keep polling an operation after the caller cancels it.
pub(crate) enum OnCancel {
    /// Drop the future immediately, including stalled network requests.
    Drop,
    /// Allow bounded time to persist progress and release resources.
    Drain,
}

impl OnCancel {
    pub(crate) async fn run<T>(
        self,
        cancel: &CancelToken,
        sig_num: &AtomicI32,
        fut: impl Future<Output = Result<T, EngineError>>,
    ) -> Result<T, CliError> {
        let mut fut = std::pin::pin!(fut);
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                // An interrupted transfer can discover a failed rollback or
                // a changed plan while settling, even without a receipt.
                if matches!(self, Self::Drain)
                    && let Ok(Err(err @ (EngineError::Storage(_) | EngineError::PlanChanged { .. }))) =
                        tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, fut).await
                {
                    return Err(CliError::Engine(err));
                }
                Err(cancel_error(sig_num))
            }
            res = fut.as_mut() => res.map_err(|err| match err {
                EngineError::Canceled => cancel_error(sig_num),
                err => CliError::Engine(err),
            }),
        }
    }
}

pub(crate) async fn finish_command<T>(
    shutdown: impl Future<Output = Result<(), CliError>>,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
    res: Result<T, CliError>,
) -> Result<T, CliError> {
    // Keep polling the same shutdown future if the signal arrives during
    // teardown. A completed future must never be polled a second time.
    let mut shutdown = std::pin::pin!(shutdown);
    let shutdown_res = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            if interrupted_signal(local_sig).is_some() {
                tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, shutdown).await.unwrap_or(Ok(()))
            } else {
                shutdown.await
            }
        }
        result = shutdown.as_mut() => result,
    };
    if let Some(sig) = interrupted_signal(local_sig) {
        return match res {
            Err(CliError::Signal(_) | CliError::Engine(EngineError::Canceled)) | Ok(_) => {
                shutdown_res?;
                Err(CliError::Signal(sig))
            }
            Err(other) => Err(other),
        };
    }
    let val = res?;
    shutdown_res?;
    Ok(val)
}

// A full pipe must not keep the runtime alive after cancellation. Tokio
// waits for its blocking pool on shutdown, so isolate synchronous writers.
pub(crate) fn spawn_writer<T: Send + 'static>(
    write: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<tokio::sync::oneshot::Receiver<T>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let _ = tx.send(write());
    })?;
    Ok(rx)
}

/// Poll terminal renderers off the runtime workers. A blocked write must
/// leave the signal listener and the shutdown timer free to run.
pub(crate) fn spawn_renderer(
    render: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<tokio::sync::oneshot::Receiver<()>> {
    let runtime = tokio::runtime::Handle::current();
    spawn_writer(move || runtime.block_on(render))
}

pub(crate) async fn wait_for_writer<T>(
    mut rx: tokio::sync::oneshot::Receiver<T>,
    cancel: &CancelToken,
) -> Option<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, rx).await.ok()?.ok(),
        output = &mut rx => output.ok(),
    }
}

pub(crate) async fn report_transfer<T: Send + 'static>(
    status: Result<(), CliError>,
    (summary, failure): (T, Option<EngineError>),
    cancel: &CancelToken,
    sig: &AtomicI32,
    report: impl FnOnce(T, bool) -> Result<CliExit, CliError> + Send + 'static,
) -> Result<CliExit, CliError> {
    // Keep the original error on the caller. A late signal alone does not
    // make a completed receipt partial, but a failed storage flush does.
    let (shutdown, signal) = match status {
        Err(signal @ CliError::Signal(_)) => (None, Some(signal)),
        other => (other.err(), None),
    };
    let partial = failure.is_some() || shutdown.is_some();
    let rendered = match spawn_writer(move || report(summary, partial)) {
        Ok(rx) => wait_for_writer(rx, cancel).await,
        Err(error) => Some(Err(error.into())),
    };
    if let Some(error) = failure
        .filter(|e| !e.is_canceled() || !cancel.is_cancelled())
        .map(CliError::Engine)
        .or(shutdown)
    {
        return Err(error);
    }
    // The watcher may have recorded a signal during the write without
    // having canceled the token yet.
    let signal = signal.or_else(|| interrupted_signal(sig).map(CliError::Signal));
    match (rendered, signal) {
        (Some(Err(error)), _) if !error.is_silent() => Err(error),
        (_, Some(signal)) => Err(signal),
        _ if cancel.is_cancelled() => Err(cancel_error(sig)),
        (Some(output), _) => output,
        (None, _) => Err(CliError::General(
            "receipt writer terminated unexpectedly".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::*;

    #[tokio::test]
    async fn failed_shutdown_reports_the_completed_transfer_and_the_flush_error() {
        let cancel = CancelToken::new();
        let sig = AtomicI32::new(0);
        let close = async {
            Err(CliError::Engine(EngineError::Storage(
                "flush failed".into(),
            )))
        };
        let status = finish_command(close, &cancel, &sig, Ok(())).await;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let result = report_transfer(status, (17, None), &cancel, &sig, move |value, partial| {
            let _ = tx.send((value, partial));
            Ok(CliExit::Ok)
        })
        .await;
        assert_eq!(rx.await.expect("receipt"), (17, true));
        assert!(matches!(
            result,
            Err(CliError::Engine(EngineError::Storage(_)))
        ));
    }

    #[tokio::test]
    async fn stalled_receipt_keeps_the_transfer_failure_on_interrupt() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let failure = EngineError::Storage("write failed".into());
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let result = report_transfer(
            Err(CliError::Signal(2)),
            ((), Some(failure)),
            &cancel,
            &AtomicI32::new(2),
            move |(), partial| {
                assert!(partial);
                let _ = wait.recv_timeout(Duration::from_secs(4));
                Ok(CliExit::Ok)
            },
        )
        .await;
        drop(release);
        assert!(matches!(
            result,
            Err(CliError::Engine(EngineError::Storage(_)))
        ));
    }

    #[tokio::test]
    async fn late_signal_preserves_completed_transfer_but_bounds_a_stalled_writer() {
        for status in [Err(CliError::Signal(2)), Ok(())] {
            let cancel = CancelToken::new();
            if status.is_err() {
                cancel.cancel();
            }
            let during_write = cancel.clone();
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let (seen, observed) = tokio::sync::oneshot::channel();
            let start = Instant::now();
            let result = report_transfer(
                status,
                (17, None),
                &cancel,
                &AtomicI32::new(2),
                move |value, partial| {
                    let _ = seen.send((value, partial));
                    during_write.cancel();
                    let _ = wait.recv_timeout(Duration::from_secs(4));
                    Ok(CliExit::Ok)
                },
            )
            .await;
            drop(release);
            assert!(matches!(result, Err(CliError::Signal(2))));
            assert_eq!(observed.await.expect("reported transfer"), (17, false));
            assert!(start.elapsed() < SIGNAL_SHUTDOWN_TIMEOUT + Duration::from_secs(1));
        }
    }

    #[tokio::test]
    async fn signal_recorded_during_reporting_overrides_writer_success() {
        let sig = Arc::new(AtomicI32::new(0));
        let recording = Arc::clone(&sig);
        let cancel = CancelToken::new();
        let result = report_transfer(Ok(()), ((), None), &cancel, &sig, move |(), partial| {
            assert!(!partial);
            recording.store(2, Ordering::Release);
            Ok(CliExit::Ok)
        })
        .await;
        assert!(!cancel.is_cancelled());
        assert!(matches!(result, Err(CliError::Signal(2))));
    }

    #[tokio::test]
    async fn finish_command_observes_signals_during_the_final_poll() {
        for signal in [1, 2, 15] {
            let sig = AtomicI32::new(0);
            let close = async {
                sig.store(signal, Ordering::Release);
                Ok(())
            };
            // The watcher stores the signal before it cancels the token.
            let cancel = CancelToken::new();
            let result = finish_command(close, &cancel, &sig, Ok(())).await;
            assert!(matches!(result, Err(CliError::Signal(s)) if s == signal));
            let result = report_transfer(result, ((), None), &cancel, &sig, |(), partial| {
                assert!(!partial);
                Ok(CliExit::Ok)
            })
            .await;
            assert!(matches!(result, Err(CliError::Signal(s)) if s == signal));
        }
    }

    #[tokio::test]
    async fn finish_command_bounds_shutdown_when_a_signal_arrives_late() {
        let sig = AtomicI32::new(0);
        let cancel = CancelToken::new();
        let close = async {
            sig.store(15, Ordering::Release);
            cancel.cancel();
            std::future::pending().await
        };
        let result = tokio::time::timeout(
            SIGNAL_SHUTDOWN_TIMEOUT + Duration::from_secs(1),
            finish_command(close, &cancel, &sig, Ok(())),
        )
        .await
        .expect("shutdown did not stop");
        assert!(matches!(result, Err(CliError::Signal(15))));
    }

    #[tokio::test]
    async fn finish_command_continues_shutdown_without_hiding_a_command_error() {
        let sig = AtomicI32::new(0);
        let cancel = CancelToken::new();
        let mut drained = false;
        let close = async {
            sig.store(2, Ordering::Release);
            cancel.cancel();
            tokio::task::yield_now().await;
            drained = true;
            Ok(())
        };
        let result = finish_command::<()>(
            close,
            &cancel,
            &sig,
            Err(CliError::Usage("invalid input".into())),
        )
        .await;
        assert!(matches!(result, Err(CliError::Usage(_))));
        assert!(drained);
    }

    #[tokio::test]
    async fn interrupted_rollback_reports_the_storage_failure() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let result = OnCancel::Drain
            .run::<()>(&cancel, &AtomicI32::new(2), async {
                Err(EngineError::Storage("rollback sync failed".into()))
            })
            .await;
        assert!(matches!(
            result,
            Err(CliError::Engine(EngineError::Storage(_)))
        ));
    }

    #[tokio::test]
    async fn immediate_cancel_never_polls_the_operation_after_a_signal() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let op = async { panic!("operation ran despite cancellation") };
        let result = OnCancel::Drop
            .run::<()>(&cancel, &AtomicI32::new(2), op)
            .await;
        assert!(matches!(result, Err(CliError::Signal(2))));
    }

    #[tokio::test]
    async fn draining_cancel_waits_for_cooperative_teardown_on_signal() {
        let cancel = CancelToken::new();
        let sig_num = AtomicI32::new(0);
        let teardown_completed = Arc::new(AtomicBool::new(false));
        let done_flag = Arc::clone(&teardown_completed);
        let cancel_inner = cancel.clone();
        let cancel_trigger = cancel.clone();

        let fut = async move {
            cancel_inner.cancelled().await;
            tokio::time::sleep(Duration::from_millis(40)).await;
            done_flag.store(true, Ordering::Release);
            Err::<(), EngineError>(EngineError::Canceled)
        };

        let trigger = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            sig_num.store(2, Ordering::Release);
            cancel_trigger.cancel();
        };

        let (res, ()) = tokio::join!(OnCancel::Drain.run(&cancel, &sig_num, fut), trigger);
        assert!(matches!(res, Err(CliError::Signal(2))));
        assert!(
            teardown_completed.load(Ordering::Acquire),
            "cooperative teardown inside fut must finish before dropping it"
        );
    }

    #[tokio::test]
    async fn draining_cancel_bounds_hung_future_by_signal_timeout() {
        let cancel = CancelToken::new();
        let sig_num = AtomicI32::new(15);
        cancel.cancel();

        let started = Instant::now();
        let res = OnCancel::Drain
            .run(
                &cancel,
                &sig_num,
                std::future::pending::<Result<(), EngineError>>(),
            )
            .await;
        assert!(matches!(res, Err(CliError::Signal(15))));
        assert!(
            started.elapsed() < SIGNAL_SHUTDOWN_TIMEOUT + Duration::from_secs(1),
            "hung future must be dropped once SIGNAL_SHUTDOWN_TIMEOUT elapses"
        );
    }
}
