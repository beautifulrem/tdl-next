use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, IsTerminal, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tdl_core::text::{
    display_width, format_duration_secs, format_rate, sanitize_single_line, truncate_with_ellipsis,
};
use tdl_core::{TransferId, TransferState, format_binary_bytes};
use tdl_engine::{DcPoolTelemetry, EngineEvent, EngineHandle, NoticeLevel, TaskProgressSnapshot};
use tokio::sync::broadcast::error::RecvError;

use crate::output::OutputConfig;

static CURSOR_HIDDEN_GLOBAL: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INIT: Once = Once::new();

fn install_cursor_panic_hook() {
    PANIC_HOOK_INIT.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if CURSOR_HIDDEN_GLOBAL.swap(false, Ordering::AcqRel) {
                let mut err = io::stderr().lock();
                let _ = crossterm::execute!(err, crossterm::cursor::Show);
                let _ = err.write_all(b"\n");
                let _ = err.flush();
            }
            prev(info);
        }));
    });
}

/// Options controlling `F27` inline progress rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineRenderOptions {
    pub color: bool,
    pub debug: bool,
    pub disable_progress_ps: bool,
}

/// Coalesced in-memory state tracked by the inline progress renderer.
#[derive(Debug, Clone, Default)]
pub struct InlineProgressState {
    pub tasks: BTreeMap<TransferId, TaskProgressSnapshot>,
    pub labels: HashMap<TransferId, String>,
    pub pool: DcPoolTelemetry,
    pub notices: VecDeque<String>,
    pub last_diag: Option<String>,
    pub total_added: usize,
    rate_limit_last: HashMap<(Option<i32>, tdl_engine::RateLimitKind), Instant>,
}

impl InlineProgressState {
    pub fn apply_event(&mut self, event: EngineEvent, debug: bool) -> Option<String> {
        match event {
            EngineEvent::TaskAdded {
                task_id,
                destination,
                kind,
                total_bytes,
                namespace,
            } => {
                self.total_added += 1;
                let label = destination
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .map(sanitize_single_line)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("{kind:?} {}", &task_id.to_string()[..8]));
                self.labels.insert(task_id, label);
                self.tasks
                    .entry(task_id)
                    .or_insert_with(|| TaskProgressSnapshot {
                        task_id,
                        namespace,
                        kind,
                        state: TransferState::Queued,
                        bytes_done: 0,
                        total_bytes,
                        chunks_done: 0,
                        total_chunks: 0,
                        bytes_per_sec: 0,
                        eta_seconds: None,
                        active_workers: 0,
                        target_workers: 0,
                        updated_at_ms: 0,
                    });
                None
            }
            EngineEvent::TaskStateChanged {
                task_id,
                to,
                reason,
                at_ms,
                ..
            } => {
                if let Some(snap) = self.tasks.get_mut(&task_id) {
                    snap.state = to;
                    snap.updated_at_ms = at_ms;
                    if to == TransferState::Completed && snap.total_bytes > 0 {
                        snap.bytes_done = snap.total_bytes;
                    }
                }
                let name = self
                    .labels
                    .get(&task_id)
                    .cloned()
                    .unwrap_or_else(|| task_id.to_string());
                match to {
                    TransferState::Completed => {
                        let bytes = self.tasks.get(&task_id).map(|t| t.total_bytes).unwrap_or(0);
                        Some(format!("done: {name} ({})", format_binary_bytes(bytes)))
                    }
                    TransferState::Failed => {
                        let why = reason.as_deref().unwrap_or("failed");
                        Some(format!("failed: {name}: {}", sanitize_single_line(why)))
                    }
                    TransferState::Canceled => Some(format!("canceled: {name}")),
                    _ => None,
                }
            }
            EngineEvent::TransferProgress(snap) => {
                if debug {
                    self.last_diag = Some(format!(
                        "debug: chunk={}/{} workers={}/{} rate={}",
                        snap.chunks_done,
                        snap.total_chunks,
                        snap.active_workers,
                        snap.target_workers,
                        format_rate(snap.bytes_per_sec),
                    ));
                }
                self.tasks.insert(snap.task_id, snap);
                None
            }
            EngineEvent::RateLimitWait {
                dc_id,
                wait_seconds,
                kind,
                ..
            } => {
                let msg = format!(
                    "rate-limit {:?} on DC {} ({}s)",
                    kind,
                    dc_id.unwrap_or(0),
                    wait_seconds
                );
                if debug {
                    self.last_diag = Some(format!("debug: {msg}"));
                }
                let key = (dc_id, kind);
                let now = Instant::now();
                let recent = self
                    .rate_limit_last
                    .get(&key)
                    .is_some_and(|at| now.duration_since(*at) < Duration::from_secs(5));
                if wait_seconds == 0 || recent {
                    None
                } else {
                    self.rate_limit_last.insert(key, now);
                    self.push_notice(msg.clone());
                    Some(msg)
                }
            }
            EngineEvent::DcPoolMetrics(pool) => {
                if debug {
                    self.last_diag = Some(format!(
                        "debug: rpc pool lanes={} inflight={} cooldowns={}",
                        pool.total_lanes,
                        pool.total_in_flight,
                        pool.active_cooldowns.len()
                    ));
                }
                self.pool = pool;
                None
            }
            EngineEvent::LogNotice { level, message, .. } => {
                let clean = sanitize_single_line(&message);
                if matches!(level, NoticeLevel::Warn) {
                    self.push_notice(format!("warn: {clean}"));
                    Some(format!("warn: {clean}"))
                } else if debug {
                    self.last_diag = Some(format!("debug: {clean}"));
                    Some(format!("debug: {clean}"))
                } else {
                    None
                }
            }
            EngineEvent::Error { message, .. } => {
                let clean = format!("error: {}", sanitize_single_line(&message));
                self.push_notice(clean.clone());
                Some(clean)
            }
        }
    }

    pub fn reconcile_snapshot(&mut self, tasks: Vec<TaskProgressSnapshot>, pool: DcPoolTelemetry) {
        for snap in tasks {
            self.tasks.insert(snap.task_id, snap);
        }
        self.pool = pool;
    }

    fn push_notice(&mut self, line: String) {
        if self.notices.len() >= 4 {
            self.notices.pop_front();
        }
        self.notices.push_back(line);
    }
}

/// Bounded viewport dimensions for inline progress rendering (`width` cols x `height` rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InlineArea {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl InlineArea {
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Offscreen line buffer for inline progress rendering without any `ratatui` dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineBuffer {
    pub area: InlineArea,
    rows: Vec<(String, Option<&'static str>)>,
}

const SGR_HEADER: &str = "\x1b[1m\x1b[36m";
const SGR_ACTIVE: &str = "\x1b[32m";
const SGR_FAILED: &str = "\x1b[31m";
const SGR_MUTED: &str = "\x1b[90m";

/// Computes bounded inline viewport height from terminal rows (`1..=8`, leaving headroom).
pub fn clamp_inline_area(cols: u16, rows: u16) -> InlineArea {
    let width = cols.max(1);
    let height = rows.saturating_sub(2).clamp(1, 8);
    InlineArea::new(0, 0, width, height)
}

/// Renders `InlineProgressState` into an offscreen [`InlineBuffer`] without
/// touching `stdout` or calling `crossterm::cursor::position()`.
pub fn render_inline_to_buffer(
    state: &InlineProgressState,
    area: InlineArea,
    opts: &InlineRenderOptions,
) -> InlineBuffer {
    let height = usize::from(area.height);
    let mut rows = vec![(String::new(), None); height];
    if area.width == 0 || height == 0 {
        return InlineBuffer { area, rows };
    }
    let width = usize::from(area.width);

    let total_tasks = state.tasks.len().max(state.total_added);
    let done_tasks = state
        .tasks
        .values()
        .filter(|t| t.state == TransferState::Completed)
        .count();
    let total_bytes: u64 = state.tasks.values().map(|t| t.total_bytes).sum();
    let done_bytes: u64 = state
        .tasks
        .values()
        .map(|t| t.bytes_done.min(t.total_bytes.max(t.bytes_done)))
        .sum();
    let total_rate: u64 = state
        .tasks
        .values()
        .filter(|t| t.state == TransferState::Running)
        .map(|t| t.bytes_per_sec)
        .sum();
    let pct = if let Some(p) = done_bytes.saturating_mul(100).checked_div(total_bytes) {
        p.min(100)
    } else if total_tasks > 0 && done_tasks == total_tasks {
        100
    } else {
        0
    };

    let header_style = opts.color.then_some(SGR_HEADER);
    let active_style = opts.color.then_some(SGR_ACTIVE);
    let failed_style = opts.color.then_some(SGR_FAILED);
    let muted_style = opts.color.then_some(SGR_MUTED);

    // Reserve optional footer lines only when height allows.
    let mut footer_lines: Vec<(String, Option<&'static str>)> = Vec::new();
    if opts.debug && height >= 2 {
        let diag = state.last_diag.clone().unwrap_or_else(|| {
            format!(
                "debug: tasks={} lanes={} inflight={}",
                state.tasks.len(),
                state.pool.total_lanes,
                state.pool.total_in_flight,
            )
        });
        footer_lines.push((diag, muted_style));
    }
    if !opts.disable_progress_ps
        && height >= (2 + footer_lines.len())
        && let Some(ps) = read_process_stats_line()
    {
        footer_lines.push((ps, muted_style));
    }

    let summary_text = if width < 26 {
        format!("[{done_tasks}/{total_tasks}] {pct}%")
    } else {
        format!(
            "[{done_tasks}/{total_tasks}] {pct}% {}",
            format_rate(total_rate)
        )
    };
    rows[0] = (truncate_with_ellipsis(&summary_text, width), header_style);

    let remaining_rows = height.saturating_sub(1 + footer_lines.len());
    if remaining_rows > 0 && !state.tasks.is_empty() {
        let mut active: Vec<&TaskProgressSnapshot> = state
            .tasks
            .values()
            .filter(|t| !t.state.is_terminal())
            .collect();
        if active.is_empty() {
            active = state.tasks.values().collect();
        }
        active.sort_by_key(|t| (t.state.is_terminal(), std::cmp::Reverse(t.updated_at_ms)));

        let overflow = active.len().saturating_sub(remaining_rows);
        let display_count = if overflow > 0 && remaining_rows > 1 {
            remaining_rows - 1
        } else {
            remaining_rows.min(active.len())
        };

        for (idx, snap) in active.iter().take(display_count).enumerate() {
            let label = state
                .labels
                .get(&snap.task_id)
                .cloned()
                .unwrap_or_else(|| format!("task-{}", &snap.task_id.to_string()[..6]));
            let line = format_task_row(&label, snap, width);
            let style = if snap.state == TransferState::Failed {
                failed_style
            } else {
                active_style
            };
            rows[1 + idx] = (line, style);
        }

        if overflow > 0 && remaining_rows > display_count {
            let hidden = active.len().saturating_sub(display_count);
            let more_line = truncate_with_ellipsis(&format!("... +{hidden} more"), width);
            rows[1 + display_count] = (more_line, muted_style);
        }
    }

    let footer_start = height.saturating_sub(footer_lines.len());
    for (idx, (text, style)) in footer_lines.into_iter().enumerate() {
        rows[footer_start + idx] = (truncate_with_ellipsis(&text, width), style);
    }

    InlineBuffer { area, rows }
}

fn format_task_row(label: &str, snap: &TaskProgressSnapshot, width: usize) -> String {
    let pct = if let Some(p) = snap
        .bytes_done
        .saturating_mul(100)
        .checked_div(snap.total_bytes)
    {
        p.min(100)
    } else if snap.state == TransferState::Completed {
        100
    } else {
        0
    };
    let icon = match snap.state {
        TransferState::Completed => "✓",
        TransferState::Failed => "✗",
        TransferState::WaitingRateLimit => "⏳",
        TransferState::Paused => "⏸",
        _ => "▶",
    };

    let suffix = if width < 28 {
        format!(" {pct}%")
    } else if width < 50 {
        format!(" {pct}% {}", format_rate(snap.bytes_per_sec))
    } else {
        let eta = snap
            .eta_seconds
            .map(|s| format!(" {}", format_duration_secs(s)))
            .unwrap_or_default();
        format!(" {pct}% {}{}", format_rate(snap.bytes_per_sec), eta)
    };

    let prefix = format!("{icon} ");
    let reserved = display_width(&prefix).saturating_add(display_width(&suffix));
    if width <= reserved {
        return truncate_with_ellipsis(&format!("{prefix}{label}{suffix}"), width);
    }
    let name_budget = width - reserved;
    let short_name = truncate_with_ellipsis(label, name_budget);
    let combined = format!("{prefix}{short_name}{suffix}");
    truncate_with_ellipsis(&combined, width)
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_vm_rss_bytes(status: &str) -> Option<u64> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let mut parts = rest.split_whitespace();
            let val = parts.next()?.parse::<u64>().ok()?;
            let unit = parts.next().unwrap_or("kB");
            let mult = match unit {
                "B" | "b" => 1,
                "kB" | "KB" => 1024,
                "mB" | "MB" => 1024 * 1024,
                "gB" | "GB" => 1024 * 1024 * 1024,
                _ => 1024,
            };
            return Some(val.saturating_mul(mult));
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn read_process_stats_line() -> Option<String> {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status")
        && let Some(bytes) = parse_proc_status_vm_rss_bytes(&status)
    {
        return Some(format!("RSS: {}", format_binary_bytes(bytes)));
    }
    if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
        let mut parts = statm.split_whitespace();
        let _total_pages = parts.next();
        if let Some(rss_pages_str) = parts.next()
            && let Ok(pages) = rss_pages_str.parse::<u64>()
        {
            let bytes = pages.saturating_mul(4096);
            return Some(format!("RSS: {}", format_binary_bytes(bytes)));
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
const fn read_process_stats_line() -> Option<String> {
    None
}

/// Formats an [`InlineBuffer`] into terminal lines, stripping trailing empty rows
/// and emitting SGR color codes only when `color == true`.
pub fn format_buffer_lines(buf: &InlineBuffer, color: bool) -> Vec<String> {
    let mut rows = Vec::with_capacity(buf.rows.len());
    for (text, style) in &buf.rows {
        let trimmed = text.trim_end_matches(' ');
        if color
            && !trimmed.is_empty()
            && let Some(sgr) = style
        {
            rows.push(format!("{sgr}{trimmed}\x1b[0m"));
        } else {
            rows.push(trimmed.to_string());
        }
    }

    while rows.last().is_some_and(|l| l.is_empty()) {
        rows.pop();
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

fn stderr_vt_supported() -> bool {
    #[cfg(windows)]
    {
        crossterm::ansi_support::supports_ansi()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// RAII cursor-hide guard for TTY inline progress on `stderr`.
struct InlineCursorGuard {
    active: bool,
    drawn_lines: usize,
}

impl InlineCursorGuard {
    fn enter(tty_enabled: bool) -> Self {
        if tty_enabled {
            install_cursor_panic_hook();
            CURSOR_HIDDEN_GLOBAL.store(true, Ordering::Release);
            let mut err = io::stderr().lock();
            let _ = crossterm::execute!(err, crossterm::cursor::Hide);
            let _ = err.flush();
        }
        Self {
            active: tty_enabled,
            drawn_lines: 0,
        }
    }

    fn finish(&mut self) {
        if self.active {
            self.active = false;
            CURSOR_HIDDEN_GLOBAL.store(false, Ordering::Release);
            let mut err = io::stderr().lock();
            if self.drawn_lines > 0 {
                let _ = err.write_all(b"\n");
            }
            let _ = crossterm::execute!(err, crossterm::cursor::Show);
            let _ = err.flush();
        }
    }
}

impl Drop for InlineCursorGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Background inline progress consumer subscribed to `EngineHandle::subscribe()`.
#[derive(Debug)]
pub struct InlineProgressTask {
    stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<tokio::task::JoinHandle<()>>,
}

impl InlineProgressTask {
    pub fn spawn(engine: EngineHandle, output: OutputConfig, opts: InlineRenderOptions) -> Self {
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let tty_inline = io::stderr().is_terminal() && !output.term_dumb && stderr_vt_supported();
        let rx = engine.subscribe();

        let join = tokio::spawn(async move {
            let mut rx = rx;
            let mut state = InlineProgressState::default();
            let mut cursor_guard = InlineCursorGuard::enter(tty_inline);
            let mut last_rendered: Vec<String> = Vec::new();
            let mut last_draw = Instant::now() - Duration::from_millis(200);
            let tick_dur = Duration::from_millis(140);
            let mut interval = tokio::time::interval(tick_dur);
            let mut dirty = false;

            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => {
                        while let Ok(ev) = rx.try_recv() {
                            if let Some(msg) = state.apply_event(ev, opts.debug)
                                && !tty_inline
                            {
                                let _ = write_plain_stderr(&msg);
                            }
                        }
                        if tty_inline && !state.tasks.is_empty() {
                            draw_tty_frame(&state, &opts, &mut cursor_guard, &mut last_rendered);
                        }
                        cursor_guard.finish();
                        break;
                    }
                    recv = rx.recv() => {
                        match recv {
                            Ok(ev) => {
                                if let Some(msg) = state.apply_event(ev, opts.debug)
                                    && !tty_inline
                                {
                                    let _ = write_plain_stderr(&msg);
                                }
                                dirty = true;
                                if tty_inline && last_draw.elapsed() >= tick_dur {
                                    draw_tty_frame(&state, &opts, &mut cursor_guard, &mut last_rendered);
                                    dirty = false;
                                    last_draw = Instant::now();
                                }
                            }
                            Err(RecvError::Lagged(_)) => {
                                let snap = engine.snapshot().await;
                                state.reconcile_snapshot(snap.tasks, snap.pool);
                                dirty = true;
                            }
                            Err(RecvError::Closed) => {
                                if tty_inline && !state.tasks.is_empty() {
                                    draw_tty_frame(&state, &opts, &mut cursor_guard, &mut last_rendered);
                                }
                                cursor_guard.finish();
                                break;
                            }
                        }
                    }
                    _ = interval.tick() => {
                        if tty_inline && dirty && !state.tasks.is_empty() {
                            draw_tty_frame(&state, &opts, &mut cursor_guard, &mut last_rendered);
                            dirty = false;
                            last_draw = Instant::now();
                        }
                    }
                }
            }
        });

        Self {
            stop_tx: Some(stop_tx),
            join: Some(join),
        }
    }

    pub async fn finish(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = join.await;
        }
    }
}

/// Queries terminal dimensions from `stderr` first so split-stream invocations
/// (`stdout` piped via `--json`/`--jsonl`, `stderr` on a PTY) respect `stderr`'s PTY width/height.
pub fn stderr_terminal_size() -> (u16, u16) {
    if let Some((terminal_size::Width(cols), terminal_size::Height(rows))) =
        terminal_size::terminal_size_of(io::stderr())
    {
        return (cols.max(1), rows.max(1));
    }

    let env_cols = std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|&v| v > 0);
    let env_rows = std::env::var("LINES")
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|&v| v > 0);
    if env_cols.is_some() || env_rows.is_some() {
        let fallback = crossterm::terminal::size().unwrap_or((80, 24));
        return (
            env_cols.unwrap_or(fallback.0).max(1),
            env_rows.unwrap_or(fallback.1).max(1),
        );
    }

    crossterm::terminal::size()
        .map(|(c, r)| (c.max(1), r.max(1)))
        .unwrap_or((80, 24))
}

fn draw_tty_frame(
    state: &InlineProgressState,
    opts: &InlineRenderOptions,
    guard: &mut InlineCursorGuard,
    last_rendered: &mut Vec<String>,
) {
    let (cols, rows) = stderr_terminal_size();
    let area = clamp_inline_area(cols, rows);
    let buf = render_inline_to_buffer(state, area, opts);
    let lines = format_buffer_lines(&buf, opts.color);
    if &lines == last_rendered {
        return;
    }

    let mut out = String::new();
    let prev = guard.drawn_lines;
    if prev > 1 {
        out.push_str(&format!("\x1b[{}A\r", prev - 1));
    } else if prev == 1 {
        out.push('\r');
    }

    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("\x1b[2K");
        out.push_str(line);
    }
    if prev > lines.len() {
        out.push_str("\x1b[J");
    }

    let mut err = io::stderr().lock();
    let _ = err.write_all(out.as_bytes());
    let _ = err.flush();

    guard.drawn_lines = lines.len();
    *last_rendered = lines;
}

fn write_plain_stderr(msg: &str) -> io::Result<()> {
    let mut err = io::stderr().lock();
    writeln!(err, "{msg}")?;
    err.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proc_status_vm_rss_handles_kb_missing_and_malformed() {
        let sample = "Name:\ttdl\nVmPeak:\t   65536 kB\nVmSize:\t   49152 kB\nVmRSS:\t   18432 kB\nThreads:\t8\n";
        assert_eq!(parse_proc_status_vm_rss_bytes(sample), Some(18432 * 1024));

        let sample_mb = "VmRSS:\t  4 mB\n";
        assert_eq!(
            parse_proc_status_vm_rss_bytes(sample_mb),
            Some(4 * 1024 * 1024)
        );

        assert_eq!(parse_proc_status_vm_rss_bytes("Name:\ttdl\n"), None);
        assert_eq!(
            parse_proc_status_vm_rss_bytes("VmRSS:\tnot_a_num kB\n"),
            None
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_stderr_vt_supported_is_true() {
        assert!(stderr_vt_supported());
    }

    fn rate_limit_event(wait_seconds: u32, dc_id: i32) -> EngineEvent {
        EngineEvent::RateLimitWait {
            task_id: None,
            dc_id: Some(dc_id),
            peer_id: None,
            wait_seconds,
            premium: false,
            kind: tdl_engine::RateLimitKind::FloodWait,
            until_ms: 0,
        }
    }

    #[test]
    fn zero_second_rate_limit_notices_are_suppressed() {
        let mut state = InlineProgressState::default();
        assert!(state.apply_event(rate_limit_event(0, 4), false).is_none());
        assert!(state.notices.is_empty());
        // ... but still visible in the debug diag line.
        let mut state = InlineProgressState::default();
        assert!(state.apply_event(rate_limit_event(0, 4), true).is_none());
        assert!(
            state
                .last_diag
                .as_deref()
                .is_some_and(|d| d.contains("rate-limit")),
            "debug diag must still record zero-second waits"
        );
    }

    #[test]
    fn repeated_rate_limit_notices_coalesce_within_window() {
        let mut state = InlineProgressState::default();
        let first = state.apply_event(rate_limit_event(2, 4), false);
        assert!(first.is_some(), "first notice must print");
        for _ in 0..10 {
            assert!(
                state.apply_event(rate_limit_event(2, 4), false).is_none(),
                "repeats within 5s must be suppressed"
            );
        }
        assert_eq!(state.notices.len(), 1);
        // a different (dc, kind) pair is independent and still prints.
        let other = state.apply_event(rate_limit_event(2, 5), false);
        assert!(other.is_some(), "other DC must print its own notice");
    }
}
