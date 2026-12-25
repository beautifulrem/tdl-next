//! Signal registration, command cancellation and bounded shutdown.
use std::future::Future;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, OnceLock, mpsc};

use tokio::sync::watch;

use crate::config::SIGNAL_SHUTDOWN_TIMEOUT;
use crate::exit_code::CliError;
use tdl_engine::{CancelToken, EngineError};

/// Set for a command that `tdln mcp` runs. The end of its stdin then stops it like
/// `SIGTERM`, which Windows cannot send to another process. A command also stops this way
/// when the server is gone.
pub(crate) const STOP_WITH_STDIN_ENV: &str = "TDLN_STOP_WITH_STDIN";

/// Waits for the end of stdin if [`STOP_WITH_STDIN_ENV`] is set, and else for ever.
async fn stdin_end() {
    if std::env::var_os(STOP_WITH_STDIN_ENV).is_none() {
        return std::future::pending().await;
    }
    let read = || std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
    let _ = tokio::task::spawn_blocking(read).await;
}

/// Waits for `SIGHUP`, `SIGINT` or `SIGTERM` and returns its number. The signals are
/// registered before this returns.
fn next_signal() -> impl Future<Output = i32> {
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
        async move {
            tokio::select! {
                () = recv_signal(sigint.as_mut()) => 2,
                () = recv_signal(sigterm.as_mut()) => 15,
                () = recv_signal(sighup.as_mut()) => 1,
            }
        }
    }

    #[cfg(windows)]
    {
        let ctrl_c = tokio::signal::windows::ctrl_c().ok();
        async move {
            match ctrl_c {
                Some(mut ctrl_c) => {
                    ctrl_c.recv().await;
                }
                None => std::future::pending().await,
            }
            2
        }
    }
}

/// The number of the signal that the process got, or 0 before one arrives. None is lost
/// after this returns, not even one that arrives right after a prompt prints.
///
/// One thread listens for the whole life of the process. It has a runtime of its own,
/// because a write that nobody reads can hold up the runtime of the command.
fn received_signal() -> watch::Receiver<i32> {
    static RECEIVED: OnceLock<watch::Sender<i32>> = OnceLock::new();
    let listen = || {
        let (received, _) = watch::channel(0);
        let (listening, started) = mpsc::channel();
        let sender = received.clone();
        std::thread::spawn(move || {
            let mut runtime = tokio::runtime::Builder::new_current_thread();
            let Ok(runtime) = runtime.enable_all().build() else {
                return;
            };
            runtime.block_on(async {
                let signal = next_signal();
                let _ = listening.send(());
                let number = tokio::select! {
                    number = signal => number,
                    () = stdin_end() => 15,
                };
                sender.send_replace(number);
                end_with_stuck_output(number).await;
            });
        });
        // An error means that nobody listens, so a signal ends the process by itself.
        let _ = started.recv();
        received
    };
    RECEIVED.get_or_init(listen).subscribe()
}

/// Ends the process after a signal if it waits for somebody to read its output. That can
/// take for ever, and the signal no longer ends the process by itself.
async fn end_with_stuck_output(signal: i32) {
    loop {
        let write = crate::output::running_write();
        // The command has this time to stop by itself.
        tokio::time::sleep(2 * SIGNAL_SHUTDOWN_TIMEOUT).await;
        if write.is_some() && write == crate::output::running_write() {
            std::process::exit(128 + signal);
        }
    }
}

/// Lets a signal cooperatively cancel `cancel` and records its number into `sig_num`.
pub(crate) fn spawn_cancel_watcher(
    cancel: CancelToken,
    sig_num: Arc<AtomicI32>,
) -> (Arc<AtomicI32>, impl Drop) {
    let guard = cancel.clone().drop_guard();
    let sig_out = Arc::clone(&sig_num);
    let mut received = received_signal();
    tokio::spawn(async move {
        tokio::select! {
            Ok(signal) = received.wait_for(|signal| *signal != 0) => {
                let _ = sig_out.compare_exchange(0, *signal, Ordering::AcqRel, Ordering::Acquire);
                cancel.cancel();
            }
            () = cancel.cancelled() => {}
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
                if matches!(self, Self::Drain) {
                    let _ = tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, fut).await;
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
                let _ = tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, shutdown).await;
                Ok(())
            } else {
                shutdown.await
            }
        }
        result = shutdown.as_mut() => result,
    };
    if let Some(sig) = interrupted_signal(local_sig) {
        return match res {
            Err(CliError::Signal(s)) => Err(CliError::Signal(s)),
            Err(CliError::Engine(EngineError::Canceled)) | Ok(_) => Err(CliError::Signal(sig)),
            Err(other) => Err(other),
        };
    }
    let val = res?;
    shutdown_res?;
    Ok(val)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::*;

    #[tokio::test]
    async fn finish_command_observes_signals_during_the_final_poll() {
        for signal in [1, 2, 15] {
            let sig = AtomicI32::new(0);
            let close = async {
                sig.store(signal, Ordering::Release);
                Ok(())
            };
            let result = finish_command(close, &CancelToken::new(), &sig, Ok(())).await;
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
