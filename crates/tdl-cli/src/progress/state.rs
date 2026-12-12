use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use tdl_core::text::{format_rate, sanitize_single_line};
use tdl_core::{TransferId, TransferState, format_binary_bytes};
use tdl_engine::{
    DcPoolTelemetry, EngineEvent, NoticeLevel, TaskProgressSnapshot, is_stale_transfer_update,
};

use super::render::Row;
use crate::style::Ink;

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
    pub(super) fn new(kind: LogKind, text: String, detail: Option<String>) -> Self {
        Self { kind, text, detail }
    }

    /// The line for logs and pipes, e.g. `done: a.mp4 (1.0 MiB)`.
    pub(super) fn plain(&self) -> String {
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
    pub(super) fn row(&self, width: usize) -> Row {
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
                to,
                reason,
                at_ms,
                ..
            } => self.on_task_state_changed(task_id, to, reason.as_deref(), at_ms),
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
            EngineEvent::TransferProgress(mut snap) => {
                normalize_snapshot(&mut snap);
                if self.tasks.get(&snap.task_id).is_some_and(|existing| {
                    is_stale_transfer_update(
                        existing.updated_at_ms,
                        existing.state,
                        snap.updated_at_ms,
                        snap.state,
                        true,
                    )
                }) {
                    return None;
                }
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
        to: TransferState,
        reason: Option<&str>,
        at_ms: i64,
    ) -> Option<LogLine> {
        if let Some(snap) = self.tasks.get_mut(&task_id) {
            if is_stale_transfer_update(snap.updated_at_ms, snap.state, at_ms, to, false) {
                return None;
            }
            snap.state = to;
            snap.updated_at_ms = at_ms;
            normalize_snapshot(snap);
        }
        let name = self
            .labels
            .get(&task_id)
            .cloned()
            .unwrap_or_else(|| task_id.to_string());
        match to {
            TransferState::Completed => {
                let bytes = self
                    .tasks
                    .get(&task_id)
                    .map_or(0, |t| t.total_bytes.max(t.bytes_done));
                Some(LogLine::new(
                    LogKind::Done,
                    name,
                    Some(format_binary_bytes(bytes)),
                ))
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
        for mut snap in tasks {
            normalize_snapshot(&mut snap);
            if self.tasks.get(&snap.task_id).is_some_and(|existing| {
                is_stale_transfer_update(
                    existing.updated_at_ms,
                    existing.state,
                    snap.updated_at_ms,
                    snap.state,
                    false,
                )
            }) {
                continue;
            }
            self.tasks.insert(snap.task_id, snap);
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

fn normalize_snapshot(snap: &mut TaskProgressSnapshot) {
    if snap.state == TransferState::Completed {
        if snap.total_bytes > 0 {
            snap.bytes_done = snap.total_bytes;
        } else if snap.bytes_done > 0 {
            snap.total_bytes = snap.bytes_done;
        }
    }
    if snap.state != TransferState::Running {
        snap.bytes_per_sec = 0;
        snap.eta_seconds = None;
        snap.active_workers = 0;
    }
    if !snap.state.is_active() {
        snap.target_workers = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn slowmode_notices_identify_and_deduplicate_each_peer() {
        let mut state = InlineProgressState::default();
        let notice = |id| EngineEvent::RateLimitWait {
            task_id: None,
            dc_id: None,
            peer_id: Some(id),
            wait_seconds: 5,
            premium: false,
            kind: tdl_engine::RateLimitKind::SlowmodeWait,
            until_ms: 5000,
        };
        let first = state.apply_event(notice(7201), false).expect("first chat");
        assert!(first.text.contains("chat 7201"), "{}", first.text);
        assert!(state.apply_event(notice(7201), false).is_none());
        let next = state.apply_event(notice(7202), false).expect("second chat");
        assert!(next.text.contains("chat 7202"));
    }

    #[test]
    fn zero_second_rate_limit_notices_are_suppressed() {
        let mut state = InlineProgressState::default();
        assert!(state.apply_event(rate_limit_event(0, 4), false).is_none());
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
        // a different (dc, kind) pair is independent and still prints.
        let other = state.apply_event(rate_limit_event(2, 5), false);
        assert!(other.is_some(), "other DC must print its own notice");
    }

    #[test]
    fn stale_terminal_state_events_do_not_emit_logs() {
        let mut state = InlineProgressState::default();
        let tid = TransferId::new();
        state.apply_event(
            EngineEvent::TaskAdded {
                task_id: tid,
                namespace: tdl_core::Namespace::default(),
                kind: tdl_core::TransferKind::Download,
                total_bytes: 4096,
                destination: Some(std::path::PathBuf::from("stale.bin")),
            },
            false,
        );
        state.apply_event(
            EngineEvent::TaskStateChanged {
                task_id: tid,
                from: Some(TransferState::Queued),
                to: TransferState::Running,
                reason: None,
                at_ms: 200,
            },
            false,
        );

        for to in [
            TransferState::Completed,
            TransferState::Failed,
            TransferState::Canceled,
        ] {
            assert!(
                state
                    .apply_event(
                        EngineEvent::TaskStateChanged {
                            task_id: tid,
                            from: Some(TransferState::Running),
                            to,
                            reason: Some("stale".to_string()),
                            at_ms: 100,
                        },
                        false,
                    )
                    .is_none(),
                "stale {to:?} event must not emit a terminal log"
            );
            assert_eq!(state.tasks[&tid].state, TransferState::Running);
            assert_eq!(state.tasks[&tid].updated_at_ms, 200);
        }
    }

    #[test]
    fn completed_unknown_size_task_logs_observed_bytes_not_zero() {
        let mut state = InlineProgressState::default();
        let tid = TransferId::new();
        state.apply_event(
            EngineEvent::TaskAdded {
                task_id: tid,
                namespace: tdl_core::Namespace::default(),
                kind: tdl_core::TransferKind::Download,
                total_bytes: 0,
                destination: Some(std::path::PathBuf::from("stream.bin")),
            },
            false,
        );
        state.apply_event(
            EngineEvent::TransferProgress(TaskProgressSnapshot {
                task_id: tid,
                namespace: tdl_core::Namespace::default(),
                kind: tdl_core::TransferKind::Download,
                state: TransferState::Running,
                bytes_done: 4096,
                total_bytes: 0,
                chunks_done: 1,
                total_chunks: 1,
                bytes_per_sec: 4096,
                eta_seconds: None,
                active_workers: 1,
                target_workers: 1,
                updated_at_ms: 100,
            }),
            false,
        );

        let log = state
            .apply_event(
                EngineEvent::TaskStateChanged {
                    task_id: tid,
                    from: Some(TransferState::Running),
                    to: TransferState::Completed,
                    reason: None,
                    at_ms: 200,
                },
                false,
            )
            .expect("completed task must emit done log");
        assert_eq!(log.kind, LogKind::Done);
        assert_eq!(log.detail.as_deref(), Some("4.00 KB"));
        assert_eq!(state.tasks[&tid].total_bytes, 4096);

        // Stale snapshot (updated_at_ms=150 < 200) must not overwrite newer completed state,
        // while a non-Running snapshot clears stale speed/ETA and backfills unknown completed size.
        let tid_wait = TransferId::new();
        state.reconcile_snapshot(
            vec![
                TaskProgressSnapshot {
                    task_id: tid,
                    namespace: tdl_core::Namespace::default(),
                    kind: tdl_core::TransferKind::Download,
                    state: TransferState::Running,
                    bytes_done: 1024,
                    total_bytes: 0,
                    chunks_done: 1,
                    total_chunks: 1,
                    bytes_per_sec: 1024,
                    eta_seconds: Some(3),
                    active_workers: 1,
                    target_workers: 1,
                    updated_at_ms: 150,
                },
                TaskProgressSnapshot {
                    task_id: tid_wait,
                    namespace: tdl_core::Namespace::default(),
                    kind: tdl_core::TransferKind::Download,
                    state: TransferState::WaitingRateLimit,
                    bytes_done: 512,
                    total_bytes: 2048,
                    chunks_done: 1,
                    total_chunks: 4,
                    bytes_per_sec: 5000,
                    eta_seconds: Some(9),
                    active_workers: 2,
                    target_workers: 2,
                    updated_at_ms: 250,
                },
            ],
            DcPoolTelemetry::default(),
        );
        assert_eq!(state.tasks[&tid].state, TransferState::Completed);
        assert_eq!(state.tasks[&tid].total_bytes, 4096);
        assert_eq!(state.tasks[&tid_wait].bytes_per_sec, 0);
        assert_eq!(state.tasks[&tid_wait].eta_seconds, None);

        // Stale TransferProgress(Running) arriving after Completed must not regress state,
        // and final TransferProgress(Completed) with stale speed/eta is normalized.
        state.apply_event(
            EngineEvent::TransferProgress(TaskProgressSnapshot {
                task_id: tid,
                namespace: tdl_core::Namespace::default(),
                kind: tdl_core::TransferKind::Download,
                state: TransferState::Running,
                bytes_done: 2048,
                total_bytes: 0,
                chunks_done: 1,
                total_chunks: 2,
                bytes_per_sec: 4096,
                eta_seconds: Some(2),
                active_workers: 1,
                target_workers: 1,
                updated_at_ms: 199,
            }),
            false,
        );
        assert_eq!(state.tasks[&tid].state, TransferState::Completed);
        assert_eq!(state.tasks[&tid].total_bytes, 4096);

        state.apply_event(
            EngineEvent::TransferProgress(TaskProgressSnapshot {
                task_id: tid,
                namespace: tdl_core::Namespace::default(),
                kind: tdl_core::TransferKind::Download,
                state: TransferState::Completed,
                bytes_done: 4096,
                total_bytes: 0,
                chunks_done: 1,
                total_chunks: 1,
                bytes_per_sec: 8192,
                eta_seconds: Some(1),
                active_workers: 0,
                target_workers: 1,
                updated_at_ms: 210,
            }),
            false,
        );
        assert_eq!(state.tasks[&tid].state, TransferState::Completed);
        assert_eq!(state.tasks[&tid].total_bytes, 4096);
        assert_eq!(state.tasks[&tid].bytes_per_sec, 0);
        assert_eq!(state.tasks[&tid].eta_seconds, None);

        // Same-ms Running TransferProgress must neither regress Completed nor overwrite last_diag.
        state.last_diag = Some("fresh-diag".to_string());
        state.apply_event(
            EngineEvent::TransferProgress(TaskProgressSnapshot {
                task_id: tid,
                namespace: tdl_core::Namespace::default(),
                kind: tdl_core::TransferKind::Download,
                state: TransferState::Running,
                bytes_done: 1024,
                total_bytes: 4096,
                chunks_done: 1,
                total_chunks: 4,
                bytes_per_sec: 9999,
                eta_seconds: Some(4),
                active_workers: 2,
                target_workers: 2,
                updated_at_ms: 210,
            }),
            true,
        );
        assert_eq!(state.tasks[&tid].state, TransferState::Completed);
        assert_eq!(state.last_diag.as_deref(), Some("fresh-diag"));
    }

    #[test]
    fn same_ms_progress_cannot_resume_a_settled_task_but_a_snapshot_can() {
        let mut state = InlineProgressState::default();
        for (prior, after_snapshot) in [
            (TransferState::Paused, TransferState::Running),
            (TransferState::Failed, TransferState::Running),
            (TransferState::Completed, TransferState::Completed),
            (TransferState::Canceled, TransferState::Canceled),
        ] {
            let id = TransferId::new();
            let mut snap = TaskProgressSnapshot::queued(
                id,
                tdl_core::Namespace::default(),
                tdl_core::TransferKind::Download,
                4096,
                100,
            );
            snap.state = prior;
            state.reconcile_snapshot(vec![snap.clone()], DcPoolTelemetry::default());
            snap.state = TransferState::Running;
            state.apply_event(EngineEvent::TransferProgress(snap.clone()), false);
            assert_eq!(state.tasks[&id].state, prior);
            state.reconcile_snapshot(vec![snap], DcPoolTelemetry::default());
            assert_eq!(state.tasks[&id].state, after_snapshot);
        }
    }

    #[test]
    fn inline_resync_drops_evicted_live_rows_but_keeps_logged_totals() {
        let mut state = InlineProgressState::default();
        let mut done = TaskProgressSnapshot::queued(
            TransferId::new(),
            tdl_core::Namespace::default(),
            tdl_core::TransferKind::Download,
            1024,
            1,
        );
        done.state = TransferState::Completed;
        let mut evicted = done.clone();
        evicted.task_id = TransferId::new();
        evicted.state = TransferState::Running;
        evicted.bytes_per_sec = 512;
        let mut queued = evicted.clone();
        queued.state = TransferState::Queued;
        queued.task_id = TransferId::new();
        state.labels.insert(evicted.task_id, "gone".into());
        state.total_added = 3;
        state.reconcile_snapshot(
            vec![done.clone(), evicted, queued],
            DcPoolTelemetry::default(),
        );
        state.reconcile_snapshot(Vec::new(), DcPoolTelemetry::default());
        assert_eq!(state.tasks.len(), 1);
        assert_eq!(state.total_added, 1);
        assert_eq!(state.tasks[&done.task_id].bytes_done, 1024);
        assert!(state.labels.is_empty());
        state.replace_snapshot(Vec::new(), DcPoolTelemetry::default());
        assert!(state.tasks.is_empty());
    }

    #[test]
    fn resync_drops_evicted_tasks_and_preserves_newer_state() {
        let mut state = InlineProgressState::default();
        let mut old = TaskProgressSnapshot::queued(
            TransferId::new(),
            tdl_core::Namespace::default(),
            tdl_core::TransferKind::Download,
            10,
            1,
        );
        old.state = TransferState::Running;
        let mut active = old.clone();
        active.task_id = TransferId::new();
        active.updated_at_ms = 5;
        active.bytes_done = 6;
        state.labels.insert(old.task_id, "old".into());
        state.reconcile_snapshot(
            vec![old.clone(), active.clone()],
            DcPoolTelemetry::default(),
        );
        let mut stale = active.clone();
        stale.updated_at_ms = 4;
        stale.bytes_done = 1;
        state.replace_snapshot(vec![stale], DcPoolTelemetry::default());
        assert_eq!(state.tasks.len(), 1);
        assert!(!state.labels.contains_key(&old.task_id));
        assert_eq!(state.tasks[&active.task_id].bytes_done, 6);
    }
}
