use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use tdl_core::text::{format_rate, sanitize_single_line};
use tdl_core::{TransferId, TransferKind, TransferState, format_binary_bytes};
use tdl_engine::{
    DcPoolTelemetry, EngineEvent, NoticeLevel, TaskProgressSnapshot, TransferUpdateKind,
    is_stale_transfer_update,
};

use super::render::Row;
use crate::style::Ink;

/// What a [`LogLine`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    Done,
    /// The file reached the server, but its message is not sent yet.
    Uploaded,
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
    pub(super) fn new(kind: LogKind, text: String, detail: Option<String>) -> Self {
        Self { kind, text, detail }
    }

    /// The line for logs and pipes, e.g. `done: a.mp4 (1.0 MiB)`.
    pub(super) fn plain(&self) -> String {
        let prefix = match self.kind {
            LogKind::Done => "done: ",
            LogKind::Uploaded => "uploaded: ",
            LogKind::Failed => "failed: ",
            LogKind::Canceled => "canceled: ",
            LogKind::Wait => "",
            LogKind::Warn => "warn: ",
            LogKind::Error => "error: ",
            LogKind::Debug => "debug: ",
        };
        match (&self.detail, self.kind) {
            (Some(d), LogKind::Done | LogKind::Uploaded) => format!("{prefix}{} ({d})", self.text),
            (Some(d), _) => format!("{prefix}{}: {d}", self.text),
            (None, _) => format!("{prefix}{}", self.text),
        }
    }

    /// The styled line printed above live progress, fitted to `width` columns.
    pub(super) fn row(&self, width: usize) -> Row {
        let (glyph, ink) = match self.kind {
            LogKind::Done | LogKind::Uploaded => ("✓", Ink::Ok),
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
            LogKind::Done | LogKind::Uploaded | LogKind::Failed => None,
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
    pub last_diag: Option<String>,
    pub total_added: usize,
    /// Animation frame, advanced by the draw loop so spinners turn between events.
    pub frame: u64,
    /// Set by the draw loop once the command is done, so a pause between batches of
    /// transfers never reads as finished.
    pub settled: bool,
    rate_limit_last: HashMap<(Option<i32>, Option<i64>, tdl_engine::RateLimitKind), Instant>,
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
            } => self.on_task_added(
                task_id,
                destination.as_deref(),
                kind,
                total_bytes,
                namespace,
            ),
            EngineEvent::TaskStateChanged {
                task_id,
                from,
                to,
                reason,
                at_ms,
            } => self.on_task_state_changed(task_id, from, to, reason.as_deref(), at_ms),
            EngineEvent::TaskDestinationChanged {
                task_id,
                destination,
                ..
            } => {
                if let Some(label) = destination_label(destination.as_deref()) {
                    self.labels.insert(task_id, label);
                }
                None
            }
            EngineEvent::TransferProgress(snap) => {
                let (snap, _) = self.record_progress(snap, TransferUpdateKind::Progress)?;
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
                None
            }
            EngineEvent::RateLimitWait {
                dc_id,
                peer_id,
                wait_seconds,
                kind,
                ..
            } => self.on_rate_limit_wait(dc_id, peer_id, wait_seconds, kind, debug),
            EngineEvent::LogNotice { level, message, .. } => {
                let clean = sanitize_single_line(&message);
                if matches!(level, NoticeLevel::Warn) {
                    Some(LogLine::new(LogKind::Warn, clean, None))
                } else if debug {
                    self.last_diag = Some(format!("debug: {clean}"));
                    Some(LogLine::new(LogKind::Debug, clean, None))
                } else {
                    None
                }
            }
            EngineEvent::Error { message, .. } => Some(LogLine::new(
                LogKind::Error,
                sanitize_single_line(&message),
                None,
            )),
        }
    }

    /// Reject stale updates. For accepted ones return the normalized snapshot
    /// and whether it changed, so JSONL can skip duplicates without cloning it.
    pub(super) fn record_progress(
        &mut self,
        mut snap: TaskProgressSnapshot,
        kind: TransferUpdateKind,
    ) -> Option<(&TaskProgressSnapshot, bool)> {
        use std::collections::btree_map::Entry;
        snap.normalize_for_state();
        match self.tasks.entry(snap.task_id) {
            Entry::Vacant(entry) => Some((entry.insert(snap), true)),
            Entry::Occupied(mut entry) => {
                let old = entry.get();
                if is_stale_transfer_update(
                    old.updated_at_ms,
                    old.state,
                    snap.updated_at_ms,
                    snap.state,
                    kind,
                ) {
                    return None;
                }
                let changed = old != &snap;
                if changed {
                    entry.insert(snap);
                }
                Some((entry.into_mut(), changed))
            }
        }
    }

    fn on_task_added(
        &mut self,
        task_id: TransferId,
        destination: Option<&std::path::Path>,
        kind: tdl_core::TransferKind,
        total_bytes: u64,
        namespace: tdl_core::Namespace,
    ) -> Option<LogLine> {
        // A task can already be present after recovering a snapshot.
        if !self.tasks.contains_key(&task_id) {
            self.total_added += 1;
        }
        let label = destination_label(destination)
            .unwrap_or_else(|| format!("{kind:?} {}", &task_id.to_string()[..8]));
        self.labels.insert(task_id, label);
        self.tasks.entry(task_id).or_insert_with(|| {
            TaskProgressSnapshot::queued(task_id, namespace, kind, total_bytes, 0)
        });
        None
    }

    fn on_rate_limit_wait(
        &mut self,
        dc_id: Option<i32>,
        peer_id: Option<i64>,
        wait_seconds: u32,
        kind: tdl_engine::RateLimitKind,
        debug: bool,
    ) -> Option<LogLine> {
        let scope = match (dc_id, peer_id) {
            (_, Some(id)) => format!(" on chat {id}"),
            (Some(id), None) => format!(" on DC {id}"),
            (None, None) => String::new(),
        };
        let msg = format!("rate-limit {kind:?}{scope} ({wait_seconds}s)");
        if debug {
            self.last_diag = Some(format!("debug: {msg}"));
        }
        let key = (dc_id, peer_id, kind);
        let now = Instant::now();
        let recent = self
            .rate_limit_last
            .get(&key)
            .is_some_and(|at| now.duration_since(*at) < Duration::from_secs(5));
        if wait_seconds == 0 || recent {
            None
        } else {
            self.rate_limit_last.insert(key, now);
            Some(LogLine::new(LogKind::Wait, msg, None))
        }
    }

    fn on_task_state_changed(
        &mut self,
        task_id: TransferId,
        from: Option<TransferState>,
        to: TransferState,
        reason: Option<&str>,
        at_ms: i64,
    ) -> Option<LogLine> {
        if let Some(snap) = self.tasks.get_mut(&task_id) {
            let kind = TransferUpdateKind::transition(from, to);
            if is_stale_transfer_update(snap.updated_at_ms, snap.state, at_ms, to, kind) {
                return None;
            }
            snap.apply_state_change(to, at_ms);
        }
        let name = self
            .labels
            .get(&task_id)
            .cloned()
            .unwrap_or_else(|| task_id.to_string());
        match to {
            TransferState::Completed => {
                let task = self.tasks.get(&task_id);
                let bytes = task.map_or(0, |t| t.total_bytes.max(t.bytes_done));
                let kind = match task.map(|t| t.kind) {
                    Some(TransferKind::Upload) => LogKind::Uploaded,
                    _ => LogKind::Done,
                };
                Some(LogLine::new(kind, name, Some(format_binary_bytes(bytes))))
            }
            TransferState::Failed => {
                let why = reason.unwrap_or("failed");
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

    pub fn reconcile_snapshot(&mut self, tasks: Vec<TaskProgressSnapshot>, pool: DcPoolTelemetry) {
        self.apply_snapshot(tasks, pool, true);
    }

    pub(super) fn replace_snapshot(
        &mut self,
        tasks: Vec<TaskProgressSnapshot>,
        pool: DcPoolTelemetry,
    ) {
        self.apply_snapshot(tasks, pool, false);
    }

    fn apply_snapshot(
        &mut self,
        tasks: Vec<TaskProgressSnapshot>,
        pool: DcPoolTelemetry,
        keep_idle: bool,
    ) {
        // The engine never evicts in-flight tasks. A missing live row lost its
        // final update. Only the inline summary keeps previously observed outcomes.
        let ids: HashSet<_> = tasks.iter().map(|s| s.task_id).collect();
        self.tasks.retain(|id, t| {
            ids.contains(id)
                || (keep_idle && !t.state.is_active() && t.state != TransferState::Queued)
        });
        for snap in tasks {
            self.record_progress(snap, TransferUpdateKind::Snapshot);
        }
        self.labels.retain(|id, _| self.tasks.contains_key(id));
        self.total_added = self.tasks.len();
        self.pool = pool;
    }
}

fn destination_label(path: Option<&std::path::Path>) -> Option<String> {
    path.and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(sanitize_single_line)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests;
