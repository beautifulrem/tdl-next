use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, IsTerminal, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tdl_core::text::{
    display_width, format_duration_secs, format_rate, sanitize_single_line, truncate_to_width,
};
use tdl_core::{TransferId, TransferState, format_binary_bytes};
use tdl_engine::{DcPoolTelemetry, EngineEvent, EngineHandle, NoticeLevel, TaskProgressSnapshot};
use tokio::sync::broadcast::error::RecvError;

use tdl_core::brand;

use crate::output::OutputConfig;
use crate::style::{Ink, Paint};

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

/// What a [`LogLine`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    Done,
    Failed,
    Canceled,
    Wait,
    Warn,
    Error,
    Debug,
}

/// A finished transfer or notice, printed once above the live progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub kind: LogKind,
    pub text: String,
    pub detail: Option<String>,
}

impl LogLine {
    fn new(kind: LogKind, text: String, detail: Option<String>) -> Self {
        Self { kind, text, detail }
    }

    /// The line for logs and pipes, e.g. `done: a.mp4 (1.0 MiB)`.
    fn plain(&self) -> String {
        let prefix = match self.kind {
            LogKind::Done => "done: ",
            LogKind::Failed => "failed: ",
            LogKind::Canceled => "canceled: ",
            LogKind::Wait => "",
            LogKind::Warn => "warn: ",
            LogKind::Error => "error: ",
            LogKind::Debug => "debug: ",
        };
        match (&self.detail, self.kind) {
            (Some(d), LogKind::Done) => format!("{prefix}{} ({d})", self.text),
            (Some(d), _) => format!("{prefix}{}: {d}", self.text),
            (None, _) => format!("{prefix}{}", self.text),
        }
    }

    /// The styled line printed above live progress, fitted to `width` columns.
    fn row(&self, width: usize) -> Row {
        let (glyph, ink) = match self.kind {
            LogKind::Done => ("✓", Ink::Ok),
            LogKind::Failed | LogKind::Error => ("✗", Ink::Err),
            LogKind::Canceled => ("⊘", Ink::Dim),
            LogKind::Wait => ("◷", Ink::Warn),
            LogKind::Warn => ("!", Ink::Warn),
            LogKind::Debug => ("·", Ink::Dim),
        };
        let mut row = Row::default();
        row.push(glyph, Some(ink));
        row.push(" ", None);
        let text_ink = match self.kind {
            LogKind::Error | LogKind::Warn | LogKind::Wait => Some(ink),
            LogKind::Canceled | LogKind::Debug => Some(Ink::Dim),
            LogKind::Done | LogKind::Failed => None,
        };
        row.push(&self.text, text_ink);
        if let Some(d) = &self.detail {
            row.push("  ", None);
            let detail_ink = if self.kind == LogKind::Failed {
                Ink::Err
            } else {
                Ink::Dim
            };
            row.push(d, Some(detail_ink));
        }
        if self.kind == LogKind::Canceled {
            row.push("  canceled", Some(Ink::Dim));
        }
        row.fit(width)
    }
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
    /// Animation frame, advanced by the draw loop so spinners turn between events.
    pub frame: u64,
    /// Set by the draw loop once the command is done, so a pause between batches of
    /// transfers never reads as finished.
    pub settled: bool,
    rate_limit_last: HashMap<(Option<i32>, tdl_engine::RateLimitKind), Instant>,
}

impl InlineProgressState {
    pub fn apply_event(&mut self, event: EngineEvent, debug: bool) -> Option<LogLine> {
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
                        Some(LogLine::new(
                            LogKind::Done,
                            name,
                            Some(format_binary_bytes(bytes)),
                        ))
                    }
                    TransferState::Failed => {
                        let why = reason.as_deref().unwrap_or("failed");
                        Some(LogLine::new(
                            LogKind::Failed,
                            name,
                            Some(sanitize_single_line(why)),
                        ))
                    }
                    TransferState::Canceled => Some(LogLine::new(LogKind::Canceled, name, None)),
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
                    Some(LogLine::new(LogKind::Wait, msg, None))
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
                    Some(LogLine::new(LogKind::Warn, clean, None))
                } else if debug {
                    self.last_diag = Some(format!("debug: {clean}"));
                    Some(LogLine::new(LogKind::Debug, clean, None))
                } else {
                    None
                }
            }
            EngineEvent::Error { message, .. } => {
                let clean = sanitize_single_line(&message);
                self.push_notice(format!("error: {clean}"));
                Some(LogLine::new(LogKind::Error, clean, None))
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

/// One rendered line: plain text, which all width math runs on, plus inked byte ranges.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    text: String,
    inks: Vec<(usize, usize, Ink)>,
}

impl Row {
    fn push(&mut self, s: &str, ink: Option<Ink>) {
        let start = self.text.len();
        self.text.push_str(s);
        if let Some(ink) = ink {
            self.inks.push((start, self.text.len(), ink));
        }
    }

    fn width(&self) -> usize {
        display_width(&self.text)
    }

    /// Truncates to `width` columns, clipping inks to the text that survives.
    fn fit(mut self, width: usize) -> Self {
        let text = truncate_to_width(&self.text, width);
        if text != self.text {
            let keep = text
                .char_indices()
                .zip(self.text.chars())
                .find(|((_, a), b)| a != b)
                .map_or(text.len(), |((i, _), _)| i);
            self.inks.retain_mut(|(start, end, _)| {
                *end = (*end).min(keep);
                *start < *end
            });
            self.text = text;
        }
        self
    }

    /// The line with trailing blanks trimmed and inks applied through `paint`.
    fn render(&self, paint: &Paint) -> String {
        let text = self.text.trim_end_matches(' ');
        if !paint.color {
            return text.to_string();
        }
        let mut out = String::new();
        let mut at = 0;
        for &(start, end, ink) in &self.inks {
            let end = end.min(text.len());
            if start < at || start >= end {
                continue;
            }
            out.push_str(&text[at..start]);
            out.push_str(&paint.ink(&text[start..end], ink));
            at = end;
        }
        out.push_str(&text[at..]);
        out
    }
}

/// Offscreen line buffer for inline progress rendering without any `ratatui` dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineBuffer {
    area: InlineArea,
    rows: Vec<Row>,
}

/// Computes bounded inline viewport height from terminal rows (`1..=8`, leaving headroom).
/// The last column stays free: a line that fills it leaves the cursor there, and the
/// erase that follows each frame would wipe its final character.
pub fn clamp_inline_area(cols: u16, rows: u16) -> InlineArea {
    let width = cols.saturating_sub(1).max(1);
    let height = rows.saturating_sub(2).clamp(1, 8);
    InlineArea::new(0, 0, width, height)
}

fn percent(done: u64, total: u64, complete: bool) -> u64 {
    match done.saturating_mul(100).checked_div(total) {
        Some(p) => p.min(100),
        None if complete => 100,
        None => 0,
    }
}

/// Ink for a transfer state's glyph; tones come from [`brand::state_tone`] so the CLI
/// and the TUI agree on semantics and only differ in palette.
fn state_ink(state: TransferState) -> Ink {
    match brand::state_tone(state) {
        brand::StateTone::Active => Ink::Accent,
        brand::StateTone::Ok => Ink::Ok,
        brand::StateTone::Error => Ink::Err,
        brand::StateTone::Warn => Ink::Warn,
        brand::StateTone::Muted => Ink::Dim,
    }
}

/// Renders `InlineProgressState` into an offscreen [`InlineBuffer`] without
/// touching `stdout` or calling `crossterm::cursor::position()`.
pub fn render_inline_to_buffer(
    state: &InlineProgressState,
    area: InlineArea,
    opts: &InlineRenderOptions,
) -> InlineBuffer {
    let height = usize::from(area.height);
    let mut rows = vec![Row::default(); height];
    if area.width == 0 || height == 0 {
        return InlineBuffer { area, rows };
    }
    let width = usize::from(area.width);

    let tasks = || state.tasks.values();
    let total_tasks = state.tasks.len().max(state.total_added);
    let done_tasks = tasks()
        .filter(|t| t.state == TransferState::Completed)
        .count();
    let failed = tasks().any(|t| t.state == TransferState::Failed);
    let total_bytes: u64 = tasks().map(|t| t.total_bytes).sum();
    let done_bytes: u64 = tasks()
        .map(|t| {
            if t.total_bytes > 0 {
                t.bytes_done.min(t.total_bytes)
            } else {
                t.bytes_done
            }
        })
        .sum();
    let total_rate: u64 = tasks()
        .filter(|t| t.state == TransferState::Running)
        .map(|t| t.bytes_per_sec)
        .sum();
    let finished = state.settled && total_tasks > 0 && tasks().all(|t| t.state.is_terminal());
    let pct = percent(
        done_bytes,
        total_bytes,
        total_tasks > 0 && done_tasks == total_tasks,
    );

    let mut footer: Vec<String> = Vec::new();
    if opts.debug && height >= 2 {
        footer.push(state.last_diag.clone().unwrap_or_else(|| {
            format!(
                "debug: tasks={} lanes={} inflight={}",
                state.tasks.len(),
                state.pool.total_lanes,
                state.pool.total_in_flight,
            )
        }));
    }
    if !opts.disable_progress_ps
        && height >= 2 + footer.len()
        && let Some(ps) = read_process_stats_line()
    {
        footer.push(ps);
    }

    // Header: spinner, file count, overall bar, percent, speed, and time left.
    let mut head = Row::default();
    let (glyph, ink) = match (finished, failed) {
        (true, false) => ("✓", Ink::Ok),
        (true, true) => ("✗", Ink::Err),
        // The spinner drifts along the brand gradient while work is in flight.
        _ => (
            brand::spinner(state.frame),
            Ink::grad(((state.frame % 40) as f32 / 20.0 - 1.0).abs()),
        ),
    };
    head.push(glyph, Some(ink));
    head.push(" ", None);
    head.push(&format!("{done_tasks}/{total_tasks}"), Some(Ink::Key));
    let rate = if finished {
        format_binary_bytes(total_bytes)
    } else {
        format_rate(total_rate)
    };
    let eta = (!finished && total_rate > 0)
        .then(|| format_duration_secs(total_bytes.saturating_sub(done_bytes) / total_rate));
    let tail = |head: &mut Row, full: bool| {
        head.push(&format!("  {pct:>3}%"), Some(Ink::Bold));
        if full || width >= 26 {
            head.push("  ", None);
            head.push(&rate, Some(Ink::Accent));
        }
        if full && let Some(eta) = &eta {
            head.push(&format!("  {eta} left"), Some(Ink::Dim));
        }
    };
    if width >= 50 {
        head.push(" files", Some(Ink::Dim));
        let mut probe = head.clone();
        tail(&mut probe, true);
        let bar = (width.saturating_sub(probe.width() + 2)).min(32);
        if bar >= 8 {
            head.push("  ", None);
            let ratio = pct as f64 / 100.0;
            let (full, half, rest) = brand::bar_cells(ratio, bar);
            let fill = brand::BAR_FULL.repeat(full) + if half { brand::BAR_HALF } else { "" };
            // A short band of light sweeps along the fill while transfers run.
            let glint = (state.frame % (full as u64 + 8)) as i64 - 4;
            for (i, g) in fill.chars().enumerate() {
                let ink = match Ink::fill(i, bar) {
                    Ink::Fill(t) if !finished && (i as i64 - glint).abs() <= 1 => Ink::Glint(t),
                    ink => ink,
                };
                head.push(&g.to_string(), Some(ink));
            }
            head.push(&brand::BAR_EMPTY.repeat(rest), Some(Ink::Dim));
        }
        tail(&mut head, true);
    } else {
        tail(&mut head, false);
    }
    rows[0] = head.fit(width);

    // Once everything settles the files are already logged above; keep just the summary.
    let remaining_rows = if finished {
        0
    } else {
        height.saturating_sub(1 + footer.len())
    };
    let mut used = 1;
    if remaining_rows > 0 && !state.tasks.is_empty() {
        let mut active: Vec<&TaskProgressSnapshot> =
            tasks().filter(|t| !t.state.is_terminal()).collect();
        if active.is_empty() {
            active = tasks().collect();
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
            rows[1 + idx] = task_row(&label, snap, width, state.frame);
        }
        used = 1 + display_count;

        if overflow > 0 && remaining_rows > display_count {
            let hidden = active.len().saturating_sub(display_count);
            let mut more = Row::default();
            more.push(&format!("  … +{hidden} more"), Some(Ink::Dim));
            rows[1 + display_count] = more.fit(width);
            used += 1;
        }
    }

    // Diagnostics sit right under the rows they describe and leave with the transfer.
    if finished {
        footer.clear();
    }
    let footer_start = used.min(height.saturating_sub(footer.len()));
    for (idx, text) in footer.into_iter().enumerate() {
        let mut row = Row::default();
        row.push(&text, Some(Ink::Dim));
        rows[footer_start + idx] = row.fit(width);
    }

    InlineBuffer { area, rows }
}

/// `  ⠙ name   ━━━━╸────   42%  3.1 MB/s  12s`, dropping the bar, then speed and time
/// as the terminal narrows. Fixed-width columns keep bars lined up across rows.
fn task_row(label: &str, snap: &TaskProgressSnapshot, width: usize, frame: u64) -> Row {
    let pct = percent(
        snap.bytes_done,
        snap.total_bytes,
        snap.state == TransferState::Completed,
    );
    let mut suffix = Row::default();
    let bar = if width >= 64 { 12 } else { 0 };
    if bar > 0 {
        suffix.push("  ", None);
        let (full, half, rest) = brand::bar_cells(pct as f64 / 100.0, bar);
        let fill = brand::BAR_FULL.repeat(full) + if half { brand::BAR_HALF } else { "" };
        suffix.push(&fill, Some(state_ink(snap.state)));
        suffix.push(&brand::BAR_EMPTY.repeat(rest), Some(Ink::Dim));
    }
    suffix.push(&format!("  {pct:>3}%"), None);
    if width >= 40 {
        suffix.push(
            &format!("  {:>11}", format_rate(snap.bytes_per_sec)),
            Some(Ink::Dim),
        );
    }
    if width >= 56 {
        let eta = snap
            .eta_seconds
            .map(format_duration_secs)
            .unwrap_or_default();
        suffix.push(&format!("  {eta:>7}"), Some(Ink::Dim));
    }

    let mut row = Row::default();
    row.push("  ", None);
    row.push(
        brand::state_glyph(snap.state, frame),
        Some(state_ink(snap.state)),
    );
    row.push(" ", None);
    let budget = width.saturating_sub(row.width() + suffix.width());
    if budget < 4 {
        row.push(label, None);
        return row.fit(width);
    }
    let name = truncate_to_width(label, budget);
    let pad = budget.saturating_sub(display_width(&name));
    let ink = (snap.state == TransferState::Failed).then_some(Ink::Err);
    row.push(&name, ink);
    row.push(&" ".repeat(pad), None);
    let offset = row.text.len();
    row.text.push_str(&suffix.text);
    row.inks.extend(
        suffix
            .inks
            .into_iter()
            .map(|(s, e, i)| (s + offset, e + offset, i)),
    );
    row.fit(width)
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
    let paint = Paint::new(color);
    let mut rows: Vec<String> = buf.rows.iter().map(|r| r.render(&paint)).collect();
    while rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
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
        let tty_inline =
            io::stderr().is_terminal() && !output.term_dumb && crate::style::vt_supported();
        let rx = engine.subscribe();

        let join = tokio::spawn(async move {
            let mut rx = rx;
            let mut state = InlineProgressState::default();
            let mut cursor_guard = InlineCursorGuard::enter(tty_inline);
            let mut last_rendered: Vec<String> = Vec::new();
            let mut log: Vec<LogLine> = Vec::new();
            let mut last_draw = Instant::now() - Duration::from_millis(200);
            let tick_dur = Duration::from_millis(100);
            let mut interval = tokio::time::interval(tick_dur);
            let mut dirty = false;

            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => {
                        while let Ok(ev) = rx.try_recv() {
                            if let Some(line) = state.apply_event(ev, opts.debug) {
                                emit(line, tty_inline, &mut log);
                            }
                        }
                        state.settled = true;
                        if tty_inline {
                            draw_or_flush(&state, &opts, &mut cursor_guard, &mut last_rendered, &mut log);
                        }
                        cursor_guard.finish();
                        break;
                    }
                    recv = rx.recv() => {
                        match recv {
                            Ok(ev) => {
                                if let Some(line) = state.apply_event(ev, opts.debug) {
                                    emit(line, tty_inline, &mut log);
                                }
                                dirty = true;
                                if tty_inline && last_draw.elapsed() >= tick_dur {
                                    draw_or_flush(&state, &opts, &mut cursor_guard, &mut last_rendered, &mut log);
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
                                state.settled = true;
                                if tty_inline {
                                    draw_or_flush(&state, &opts, &mut cursor_guard, &mut last_rendered, &mut log);
                                }
                                cursor_guard.finish();
                                break;
                            }
                        }
                    }
                    _ = interval.tick() => {
                        state.frame = state.frame.wrapping_add(1);
                        if tty_inline && (dirty || !state.tasks.is_empty() || !log.is_empty()) {
                            draw_or_flush(&state, &opts, &mut cursor_guard, &mut last_rendered, &mut log);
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
pub(crate) fn stderr_terminal_size() -> (u16, u16) {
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
    log: &mut Vec<LogLine>,
) {
    let (cols, rows) = stderr_terminal_size();
    let area = clamp_inline_area(cols, rows);
    let buf = render_inline_to_buffer(state, area, opts);
    let lines = format_buffer_lines(&buf, opts.color);
    if &lines == last_rendered && log.is_empty() {
        return;
    }

    let mut out = String::new();
    let prev = guard.drawn_lines;
    if prev > 1 {
        out.push_str(&format!("\x1b[{}A\r", prev - 1));
    } else if prev == 1 {
        out.push('\r');
    }

    // Finished files scroll up above the live rows, so they stay in the terminal history.
    let paint = Paint::new(opts.color);
    for line in log.drain(..) {
        out.push_str("\x1b[2K");
        out.push_str(&line.row(usize::from(area.width)).render(&paint));
        out.push('\n');
    }
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("\x1b[2K");
        out.push_str(line);
    }
    out.push_str("\x1b[J");

    let mut err = io::stderr().lock();
    let _ = err.write_all(out.as_bytes());
    let _ = err.flush();

    guard.drawn_lines = lines.len();
    *last_rendered = lines;
}

/// Draws the progress rows, or with no transfers yet just prints the queued log lines.
fn draw_or_flush(
    state: &InlineProgressState,
    opts: &InlineRenderOptions,
    guard: &mut InlineCursorGuard,
    last_rendered: &mut Vec<String>,
    log: &mut Vec<LogLine>,
) {
    if !state.tasks.is_empty() {
        draw_tty_frame(state, opts, guard, last_rendered, log);
    } else if !log.is_empty() {
        let width = usize::from(stderr_terminal_size().0);
        let paint = Paint::new(opts.color);
        for line in log.drain(..) {
            let _ = write_plain_stderr(&line.row(width).render(&paint));
        }
    }
}

/// Prints `line` plainly when stderr is not a live terminal, or queues it to scroll up
/// above the progress rows. Debug notices stay in the progress footer on a terminal.
fn emit(line: LogLine, tty_inline: bool, log: &mut Vec<LogLine>) {
    if !tty_inline {
        let _ = write_plain_stderr(&line.plain());
    } else if line.kind != LogKind::Debug {
        log.push(line);
    }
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
        assert!(crate::style::vt_supported());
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
