use tdl_core::brand;
use tdl_core::text::{
    display_width, format_duration_secs, format_rate, percent, truncate_to_width,
};
use tdl_core::{TransferState, format_binary_bytes};
use tdl_engine::TaskProgressSnapshot;

use super::InlineRenderOptions;
use super::state::InlineProgressState;
use super::sys::read_process_stats_line;
use crate::style::{Ink, Paint};

/// Bounded viewport dimensions for inline progress rendering (`width` cols x `height` rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InlineArea {
    pub width: u16,
    pub height: u16,
}

impl InlineArea {
    pub const fn new(width: u16, height: u16) -> Self {
        Self { width, height }
    }
}

/// One rendered line: plain text, which all width math runs on, plus inked byte ranges.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Row {
    text: String,
    inks: Vec<(usize, usize, Ink)>,
}

impl Row {
    pub(super) fn push(&mut self, s: &str, ink: Option<Ink>) {
        let start = self.text.len();
        self.text.push_str(s);
        if let Some(ink) = ink {
            self.inks.push((start, self.text.len(), ink));
        }
    }

    pub(super) fn width(&self) -> usize {
        display_width(&self.text)
    }

    /// Truncates to `width` columns, clipping inks to the text that survives.
    pub(super) fn fit(mut self, width: usize) -> Self {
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
    pub(super) fn render(&self, paint: &Paint) -> String {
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
    rows: Vec<Row>,
}

/// Computes bounded inline viewport height from terminal rows (`1..=8`, leaving headroom).
/// The last column stays free: a line that fills it leaves the cursor there, and the
/// erase that follows each frame would wipe its final character.
pub fn clamp_inline_area(cols: u16, rows: u16) -> InlineArea {
    let width = cols.saturating_sub(1).max(1);
    let height = rows.saturating_sub(2).clamp(1, 8);
    InlineArea::new(width, height)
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

/// Returns true once a task is no longer live in the inline viewport (completed, canceled,
/// or failed — all three are scrolled up into the permanent log by `on_task_state_changed`).
const fn is_done_state(state: TransferState) -> bool {
    state.is_terminal() || matches!(state, TransferState::Failed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettledStatus {
    Active,
    Ok,
    Failed,
    Paused,
    Canceled,
}

/// Aggregated progress over all tracked tasks; the header row and the finished-check
/// both read from this so they never disagree.
struct Totals {
    total_tasks: usize,
    done_tasks: usize,
    total_bytes: u64,
    done_bytes: u64,
    total_rate: u64,
    status: SettledStatus,
    all_logged: bool,
    pct: u64,
}

impl Totals {
    fn of(state: &InlineProgressState) -> Self {
        let tasks = || state.tasks.values();
        let total_tasks = state.tasks.len().max(state.total_added);
        let done_tasks = tasks()
            .filter(|t| t.state == TransferState::Completed)
            .count();
        let total_bytes: u64 = tasks()
            .map(|t| t.total_bytes)
            .fold(0u64, u64::saturating_add);
        let done_bytes: u64 = tasks()
            .map(|t| {
                if t.total_bytes > 0 {
                    t.bytes_done.min(t.total_bytes)
                } else {
                    t.bytes_done
                }
            })
            .fold(0u64, u64::saturating_add);
        let total_rate: u64 = tasks()
            .filter(|t| t.state == TransferState::Running)
            .map(|t| t.bytes_per_sec)
            .fold(0u64, u64::saturating_add);
        let all_logged = total_tasks > 0 && tasks().all(|t| is_done_state(t.state));
        let status = if state.settled && total_tasks > 0 {
            if tasks().any(|t| t.state == TransferState::Failed) {
                SettledStatus::Failed
            } else if tasks().any(|t| t.state == TransferState::Paused) {
                SettledStatus::Paused
            } else if tasks().any(|t| t.state == TransferState::Canceled) {
                SettledStatus::Canceled
            } else if tasks().all(|t| t.state == TransferState::Completed) {
                SettledStatus::Ok
            } else {
                SettledStatus::Canceled
            }
        } else {
            SettledStatus::Active
        };
        Self {
            total_tasks,
            done_tasks,
            total_bytes,
            done_bytes,
            total_rate,
            status,
            all_logged,
            pct: percent(
                done_bytes,
                total_bytes,
                total_tasks > 0 && done_tasks == total_tasks,
            ),
        }
    }
}

/// Footer lines below the task rows: the debug diagnostic and the process-stats line,
/// budgeted against the viewport height.
fn footer_lines(
    state: &InlineProgressState,
    opts: &InlineRenderOptions,
    height: usize,
) -> Vec<String> {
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
    footer
}

/// Header: spinner, file count, overall bar, percent, speed, and time left.
fn header_row(state: &InlineProgressState, totals: &Totals, width: usize) -> Row {
    let finished = totals.status != SettledStatus::Active;
    let pct = totals.pct;
    let mut head = Row::default();
    let (glyph, ink) = match totals.status {
        SettledStatus::Ok => ("✓", Ink::Ok),
        SettledStatus::Failed => ("✗", Ink::Err),
        SettledStatus::Paused => ("‖", Ink::Warn),
        SettledStatus::Canceled => ("⊘", Ink::Dim),
        // The spinner drifts along the brand gradient while work is in flight.
        SettledStatus::Active => (
            brand::spinner(state.frame),
            Ink::grad(((state.frame % 40) as f32 / 20.0 - 1.0).abs()),
        ),
    };
    head.push(glyph, Some(ink));
    head.push(" ", None);
    head.push(
        &format!("{}/{}", totals.done_tasks, totals.total_tasks),
        Some(Ink::Key),
    );
    let rate = if finished {
        format_binary_bytes(totals.total_bytes)
    } else {
        format_rate(totals.total_rate)
    };
    let eta = (!finished && totals.total_rate > 0).then(|| {
        format_duration_secs(
            totals.total_bytes.saturating_sub(totals.done_bytes) / totals.total_rate,
        )
    });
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
    head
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
        return InlineBuffer { rows };
    }
    let width = usize::from(area.width);

    let totals = Totals::of(state);
    let mut footer = footer_lines(state, opts, height);
    rows[0] = header_row(state, &totals, width).fit(width);

    // Once everything settles and every task has been logged above, keep just the summary.
    // Diagnostics sit right under the rows they describe and leave whenever the command settles.
    if state.settled {
        footer.clear();
    }
    let remaining_rows = if state.settled && totals.all_logged {
        0
    } else {
        height.saturating_sub(1 + footer.len())
    };
    let mut used = 1;
    if remaining_rows > 0 && !state.tasks.is_empty() {
        let mut active: Vec<&TaskProgressSnapshot> = state
            .tasks
            .values()
            .filter(|t| !is_done_state(t.state))
            .collect();
        if active.is_empty() {
            active = state.tasks.values().collect();
        }
        active.sort_by_key(|t| (is_done_state(t.state), std::cmp::Reverse(t.updated_at_ms)));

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

    let footer_start = used.min(height.saturating_sub(footer.len()));
    for (idx, text) in footer.into_iter().enumerate() {
        let mut row = Row::default();
        row.push(&text, Some(Ink::Dim));
        rows[footer_start + idx] = row.fit(width);
    }

    InlineBuffer { rows }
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
        let rate = match snap.state {
            TransferState::Running => format_rate(snap.bytes_per_sec),
            TransferState::Paused => "paused".to_string(),
            _ => String::new(),
        };
        suffix.push(&format!("  {rate:>11}"), Some(Ink::Dim));
    }
    if width >= 56 {
        let eta = (snap.state == TransferState::Running)
            .then_some(snap.eta_seconds)
            .flatten()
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

/// Formats an [`InlineBuffer`] into terminal lines, stripping trailing empty rows
/// and emitting SGR color codes only when `color == true`.
pub fn format_buffer_lines(buf: &InlineBuffer, color: bool) -> Vec<String> {
    format_buffer_lines_with(buf, &Paint::new(color))
}

pub(super) fn format_buffer_lines_with(buf: &InlineBuffer, paint: &Paint) -> Vec<String> {
    let mut rows: Vec<String> = buf.rows.iter().map(|r| r.render(paint)).collect();
    while rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}
