//! A one-line stderr status shown while the first reply from Telegram is outstanding:
//! "connecting…" with the route and elapsed time, "retrying…" after a failed attempt, and
//! a hint once it has taken long enough that the network or proxy is the likely cause.
//!
//! It stays quiet for fast connections, exits for good once Telegram first answers (so it
//! never competes with inline progress) or the command prints through `crate::output`, and
//! draws nothing when stderr is not a terminal.

use std::io::{self, IsTerminal, StderrLock, Write};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use tdl_core::brand;
use tdl_protocol::net_status::{self, NetStatus};
use tokio::sync::oneshot;

use crate::cancel::spawn_renderer;
use crate::config::SIGNAL_SHUTDOWN_TIMEOUT;
use crate::output::OutputConfig;
use crate::style::{Ink, Paint};
use crate::system_proxy::DetectedProxy;

/// Waits shorter than this never draw, so healthy connections show nothing.
const SHOW_AFTER: Duration = Duration::from_millis(700);
/// After this long without an answer, suggest checking the network or proxy.
const SLOW_AFTER: Duration = Duration::from_secs(12);
const FRAME: Duration = Duration::from_millis(80);

/// Whether the indicator may still draw, and whether its line is on screen.
/// When both locks are needed, always take stderr first.
static LINE: Mutex<Line> = Mutex::new(Line {
    live: false,
    drawn: false,
    suspended: 0,
    generation: 0,
});

#[derive(Debug, Default)]
struct Line {
    live: bool,
    drawn: bool,
    suspended: usize,
    generation: u64,
}

impl Line {
    fn begin(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.live = true;
        self.generation
    }

    fn retire_generation(&mut self, generation: u64) -> bool {
        if self.generation == generation {
            self.live = false;
            std::mem::take(&mut self.drawn)
        } else {
            false
        }
    }
}

fn with_line<R>(f: impl FnOnce(&mut StderrLock<'static>, &mut Line) -> R) -> R {
    let mut err = io::stderr().lock();
    let mut line = LINE.lock().unwrap_or_else(PoisonError::into_inner);
    f(&mut err, &mut line)
}

fn clear_line(err: &mut StderrLock<'static>) {
    let _ = write!(err, "\r\x1b[2K");
    let _ = err.flush();
}

fn erase(err: &mut StderrLock<'static>, line: &mut Line) {
    if std::mem::take(&mut line.drawn) {
        clear_line(err);
    }
}

// A stalled progress writer may hold stderr. Once the indicator retires,
// reporting a receipt and shutting down no longer need that lock.
fn is_live() -> bool {
    LINE.lock().unwrap_or_else(PoisonError::into_inner).live
}

/// Stops the indicator for good and erases its line. Command output calls this first: once
/// a command prints, the status line would only tear its output.
pub(crate) fn retire() {
    if !is_live() {
        return;
    }
    with_line(|err, line| {
        line.live = false;
        erase(err, line);
    });
}

/// Scoped guard that pauses indicator redraws (and erases any drawn line) while an interactive
/// prompt owns `stderr`, keeping the indicator armed for any subsequent Telegram connection.
pub(crate) struct SuspendGuard;

impl Drop for SuspendGuard {
    fn drop(&mut self) {
        with_line(|_, line| {
            line.suspended = line.suspended.saturating_sub(1);
        });
    }
}

pub(crate) fn suspend() -> SuspendGuard {
    with_line(|err, line| {
        line.suspended = line.suspended.saturating_add(1);
        erase(err, line);
    });
    SuspendGuard
}

fn retire_generation(generation: u64) {
    if !is_live() {
        return;
    }
    with_line(|err, line| {
        if line.retire_generation(generation) {
            clear_line(err);
        }
    });
}

/// Running indicator. The output helpers retire it before printing; call
/// [`ConnectIndicator::finish`] once the command returns.
#[derive(Debug)]
pub(crate) struct ConnectIndicator {
    stop: oneshot::Sender<()>,
    task: oneshot::Receiver<()>,
}

impl ConnectIndicator {
    /// Starts the indicator. `route` names how Telegram is reached (`direct`, or the
    /// proxy and where it came from).
    pub(crate) fn spawn(output: &OutputConfig, route: String) -> Option<Self> {
        if !io::stderr().is_terminal() || output.term_dumb || !crate::style::vt_supported() {
            return None;
        }
        let paint = Paint::stderr(output);
        let (stop_tx, mut stop_rx) = oneshot::channel();
        let generation = with_line(|_, line| line.begin());
        let task = spawn_renderer(async move {
            let mut status = net_status::subscribe();
            let mut tick = tokio::time::interval(FRAME);
            let mut frame = 0u64;
            let mut first_wait: Option<Instant> = None;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    _ = tick.tick() => {}
                    changed = status.changed() => if changed.is_err() { break },
                }
                let snapshot = status.borrow().clone();
                if snapshot.connected {
                    break;
                }
                let waiting = snapshot.in_flight > 0 || snapshot.failures > 0;
                if !waiting {
                    with_line(|err, line| {
                        if line.generation == generation {
                            erase(err, line);
                        }
                    });
                    continue;
                }
                let since = *first_wait.get_or_insert_with(Instant::now);
                let elapsed = since.elapsed();
                if elapsed < SHOW_AFTER && snapshot.failures == 0 {
                    continue;
                }
                frame += 1;
                let max_cols = usize::from(
                    crate::progress::stderr_terminal_size()
                        .0
                        .saturating_sub(1)
                        .max(1),
                );
                let text = status_line(&snapshot, &route, elapsed, frame, &paint, max_cols);
                let live = with_line(|err, line| {
                    if !line.live || line.generation != generation {
                        return false;
                    }
                    if line.suspended == 0 {
                        let _ = write!(err, "\r\x1b[2K{text}");
                        let _ = err.flush();
                        line.drawn = true;
                    }
                    true
                });
                if !live {
                    break;
                }
            }
            retire_generation(generation);
        })
        .inspect_err(|_| retire_generation(generation))
        .ok()?;
        Some(Self {
            stop: stop_tx,
            task,
        })
    }

    /// A renderer already writing to a stalled terminal cannot observe stop.
    pub(crate) async fn finish(self) {
        let _ = self.stop.send(());
        let _ = tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT, self.task).await;
    }
}

/// The status text for one frame, clamped to `max_cols` display columns so `\r\x1b[2K`
/// never wraps onto a second physical terminal row.
fn status_line(
    s: &NetStatus,
    route: &str,
    elapsed: Duration,
    frame: u64,
    paint: &Paint,
    max_cols: usize,
) -> String {
    let spinner = brand::spinner(frame);
    let prefix = paint.ink(spinner, Ink::Accent);
    let Some(rem) = max_cols.checked_sub(2).filter(|&r| r > 0) else {
        return prefix;
    };

    let secs = elapsed.as_secs();
    let dc = if s.dc_id > 0 {
        format!(" DC{}", s.dc_id)
    } else {
        String::new()
    };
    let head = if s.failures == 0 {
        format!("Connecting to Telegram{dc} {route}")
    } else {
        let reason = s
            .last_error
            .as_deref()
            .map(short_reason)
            .unwrap_or_default();
        format!(
            "Retrying Telegram{dc} {route} · attempt {} failed{reason}",
            s.failures
        )
    };
    let mut tail = format!(" · {secs}s");
    if elapsed >= SLOW_AFTER {
        tail.push_str(" · slow network? check --proxy · Ctrl+C to stop");
    }

    let head_w = tdl_core::text::display_width(&head);
    if head_w >= rem {
        let head_fit = tdl_core::text::truncate_to_width(&head, rem);
        return format!("{prefix} {head_fit}");
    }
    let tail_budget = rem - head_w;
    let tail_fit = tdl_core::text::truncate_to_width(&tail, tail_budget);
    if tail_fit.is_empty() {
        format!("{prefix} {head}")
    } else {
        format!("{prefix} {head}{}", paint.ink(&tail_fit, Ink::Dim))
    }
}

fn short_reason(err: &str) -> String {
    let first = tdl_core::text::sanitize_single_line(err.lines().next().unwrap_or(err));
    let cut = tdl_core::text::truncate_to_width(&first, 48);
    if cut.is_empty() {
        String::new()
    } else {
        format!(": {cut}")
    }
}

/// How Telegram is reached, for the status line: `via` the proxy endpoint (and where it
/// was found), or `directly`.
pub(crate) fn route_label(proxy_flag: Option<&str>, detected: Option<&DetectedProxy>) -> String {
    match proxy_route(proxy_flag, detected) {
        Some((endpoint, Some(source))) => format!("via {endpoint} ({source})"),
        Some((endpoint, None)) => format!("via {endpoint}"),
        None => "directly".to_string(),
    }
}

/// The suffix for a connection error: the proxy the attempt went through, or a hint
/// that it went direct.
pub(crate) fn connection_hint(
    proxy_flag: Option<&str>,
    detected: Option<&DetectedProxy>,
) -> String {
    match proxy_route(proxy_flag, detected) {
        Some((endpoint, Some(source))) => {
            format!(" (via proxy {endpoint}, detected from {source})")
        }
        Some((endpoint, None)) => format!(" (via proxy {endpoint})"),
        None => {
            " (direct connection; set --proxy or TDLN_PROXY if this network needs one)".to_string()
        }
    }
}

/// The proxy in use as a credential-free endpoint, with the source it was detected from;
/// `None` for a direct connection. An explicit `--proxy` / `TDLN_PROXY` wins.
fn proxy_route(
    proxy_flag: Option<&str>,
    detected: Option<&DetectedProxy>,
) -> Option<(String, Option<&'static str>)> {
    if let Some(endpoint) = proxy_flag.and_then(crate::system_proxy::redact_endpoint) {
        return Some((endpoint, None));
    }
    let found = detected?;
    Some((
        crate::system_proxy::redact_endpoint(&found.url)?,
        Some(found.source),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::OutputConfig;

    fn plain() -> Paint {
        let out = OutputConfig::detect_with(false, false, true, false, false, |_| None);
        Paint::stderr(&out)
    }

    #[test]
    fn wording_moves_from_connecting_to_retrying_to_hint() {
        let mut s = NetStatus {
            in_flight: 1,
            dc_id: 2,
            ..NetStatus::default()
        };
        let line = status_line(&s, "directly", Duration::from_secs(3), 0, &plain(), 200);
        assert!(
            line.contains("Connecting to Telegram DC2 directly · 3s"),
            "{line}"
        );
        assert!(!line.contains("Ctrl+C"));

        s.failures = 2;
        s.last_error = Some("request error: connection refused\nmore".into());
        let line = status_line(
            &s,
            "via http://127.0.0.1:7890 (HTTPS_PROXY)",
            Duration::from_secs(20),
            1,
            &plain(),
            200,
        );
        assert!(
            line.contains("Retrying Telegram DC2 via http://127.0.0.1:7890"),
            "{line}"
        );
        assert!(
            line.contains("attempt 2 failed: request error: connection refused"),
            "{line}"
        );
        assert!(line.contains("check --proxy"), "{line}");
    }

    #[test]
    fn status_line_never_exceeds_terminal_width_budget() {
        let slow = NetStatus {
            in_flight: 1,
            dc_id: 2,
            ..NetStatus::default()
        };
        let retry_cjk = NetStatus {
            in_flight: 1,
            dc_id: 4,
            failures: 3,
            last_error: Some("代理服务器连接超时：无法访问远程主机节点".repeat(3)),
            ..NetStatus::default()
        };
        for max_cols in [1usize, 2, 3, 10, 30, 79, 80, 120] {
            for (st, route) in [
                (&slow, "directly"),
                (&retry_cjk, "via http://127.0.0.1:7890 (HTTPS_PROXY)"),
            ] {
                let line = status_line(st, route, Duration::from_secs(25), 2, &plain(), max_cols);
                let width = tdl_core::text::display_width(&line);
                assert!(
                    width <= max_cols,
                    "width {width} exceeded max_cols {max_cols} for line: {line:?}"
                );
            }
        }
    }

    #[test]
    fn proxy_credentials_never_reach_the_route_label_or_error_hint() {
        let detected = DetectedProxy {
            url: zeroize::Zeroizing::new("http://alice:s3cret@10.0.0.5:3128".to_string()),
            source: "ALL_PROXY",
        };
        let explicit = "socks5://bob:hunter2@127.0.0.1:1080";
        let shown = [
            route_label(None, Some(&detected)),
            connection_hint(None, Some(&detected)),
            route_label(Some(explicit), None),
            connection_hint(Some(explicit), None),
        ];
        for text in &shown {
            for secret in ["alice", "s3cret", "bob", "hunter2"] {
                assert!(!text.contains(secret), "{secret} leaked in {text:?}");
            }
        }
        assert_eq!(shown[0], "via http://10.0.0.5:3128 (ALL_PROXY)");
        assert_eq!(
            shown[1],
            " (via proxy http://10.0.0.5:3128, detected from ALL_PROXY)"
        );
        assert_eq!(shown[2], "via socks5://127.0.0.1:1080");
        assert_eq!(shown[3], " (via proxy socks5://127.0.0.1:1080)");
        assert_eq!(route_label(Some("direct"), None), "directly");
        assert!(connection_hint(Some("direct"), None).contains("direct connection"));
    }

    #[tokio::test]
    async fn stopping_an_unresponsive_indicator_does_not_block_dispatch() {
        let (stop, stopped) = oneshot::channel();
        let (_writer, task) = oneshot::channel();
        let indicator = ConnectIndicator { stop, task };
        tokio::time::timeout(SIGNAL_SHUTDOWN_TIMEOUT * 2, indicator.finish())
            .await
            .expect("bounded shutdown");
        stopped.await.expect("stop sent before waiting");
    }

    #[test]
    fn stale_generation_retire_does_not_clear_newer_indicator() {
        let mut line = Line::default();
        let old_gen = line.begin();
        let new_gen = line.begin();
        line.drawn = true;
        assert!(
            !line.retire_generation(old_gen),
            "stale generation must not erase newer indicator"
        );
        assert!(
            line.live && line.drawn && line.generation == new_gen,
            "stale generation must not retire newer indicator"
        );
        assert!(line.retire_generation(new_gen));
        assert!(!line.live && !line.drawn);
    }

    #[test]
    fn suspend_keeps_indicator_live_across_nested_prompts() {
        let mut line = Line::default();
        let gen_id = line.begin();
        line.suspended += 1;
        line.suspended += 1;
        assert!(line.live && line.generation == gen_id && line.suspended == 2);
        line.suspended = line.suspended.saturating_sub(1);
        assert!(line.suspended == 1);
        line.suspended = line.suspended.saturating_sub(1);
        assert!(line.live && line.suspended == 0);
    }
}
