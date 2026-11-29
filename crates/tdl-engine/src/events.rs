use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tdl_core::{Namespace, TransferId, TransferKind, TransferState};
use tdl_protocol::AppConfigHints;
use tokio::sync::broadcast;

const MAX_FINISHED_TASK_SNAPSHOTS: usize = 256;

const fn is_finished_task_state(state: TransferState) -> bool {
    state.is_terminal() || matches!(state, TransferState::Failed)
}

#[derive(Debug, Default)]
struct TaskSnapshotCache {
    entries: HashMap<TransferId, TaskProgressSnapshot>,
    finished_order: VecDeque<TransferId>,
}

impl TaskSnapshotCache {
    fn record_finished(&mut self, task_id: TransferId) {
        if let Some(pos) = self.finished_order.iter().position(|id| *id == task_id) {
            self.finished_order.remove(pos);
        }
        self.finished_order.push_back(task_id);
        while self.finished_order.len() > MAX_FINISHED_TASK_SNAPSHOTS {
            let Some(evicted_id) = self.finished_order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&evicted_id)
                .is_some_and(|s| is_finished_task_state(s.state))
            {
                self.entries.remove(&evicted_id);
            }
        }
    }

    fn clear_finished(&mut self, task_id: TransferId) {
        if let Some(pos) = self.finished_order.iter().position(|id| *id == task_id) {
            self.finished_order.remove(pos);
        }
    }
}

/// Classification of rate-limit wait events emitted by the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RateLimitKind {
    FloodWait,
    FloodPremiumWait,
    SlowmodeWait,
    TakeoutInitDelay,
}

/// Severity level for diagnostic log notices emitted on [`EngineEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NoticeLevel {
    Info,
    Warn,
}

/// Active rate-limit cooldown snapshot for a DC or peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DcCooldownInfo {
    pub dc_id: Option<i32>,
    pub peer_id: Option<i64>,
    pub kind: RateLimitKind,
    pub until_ms: i64,
    pub remaining_seconds: u64,
}

/// Coalesced per-task progress snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskProgressSnapshot {
    pub task_id: TransferId,
    pub namespace: Namespace,
    pub kind: TransferKind,
    pub state: TransferState,
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub chunks_done: u64,
    pub total_chunks: u64,
    pub bytes_per_sec: u64,
    pub eta_seconds: Option<u64>,
    pub active_workers: usize,
    pub target_workers: usize,
    pub updated_at_ms: i64,
}

/// Point-in-time DC lane pool & cooldown telemetry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DcPoolTelemetry {
    pub total_lanes: usize,
    pub total_in_flight: usize,
    pub lanes_per_dc: HashMap<i32, usize>,
    pub media_only_dcs: Vec<i32>,
    pub active_cooldowns: Vec<DcCooldownInfo>,
    pub app_hints: AppConfigHints,
}

/// Typed domain events broadcast by the headless transfer engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EngineEvent {
    TaskAdded {
        task_id: TransferId,
        namespace: Namespace,
        kind: TransferKind,
        total_bytes: u64,
        destination: Option<PathBuf>,
    },
    TaskStateChanged {
        task_id: TransferId,
        from: Option<TransferState>,
        to: TransferState,
        reason: Option<String>,
        at_ms: i64,
    },
    TransferProgress(TaskProgressSnapshot),
    RateLimitWait {
        task_id: Option<TransferId>,
        dc_id: Option<i32>,
        peer_id: Option<i64>,
        wait_seconds: u32,
        premium: bool,
        kind: RateLimitKind,
        until_ms: i64,
    },
    DcPoolMetrics(DcPoolTelemetry),
    LogNotice {
        level: NoticeLevel,
        task_id: Option<TransferId>,
        message: String,
    },
    Error {
        task_id: Option<TransferId>,
        message: String,
        retryable: bool,
    },
}

/// Pull-based snapshot returned by `EngineHandle::snapshot()` for UI lag recovery.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub tasks: Vec<TaskProgressSnapshot>,
    pub pool: DcPoolTelemetry,
}

/// Bounded broadcast bus with per-task coalesced progress throttling and snapshot recovery.
#[derive(Debug, Clone)]
pub struct EngineEventBus {
    tx: broadcast::Sender<EngineEvent>,
    tasks: Arc<RwLock<TaskSnapshotCache>>,
    last_progress_emit: Arc<RwLock<HashMap<TransferId, Instant>>>,
    emit_interval: Duration,
}

impl EngineEventBus {
    /// Creates a new bounded event bus with `capacity` and coalescing `emit_interval`.
    pub fn new(capacity: usize, emit_interval: Duration) -> Self {
        let cap = capacity.max(16);
        let (tx, _rx) = broadcast::channel(cap);
        Self {
            tx,
            tasks: Arc::new(RwLock::new(TaskSnapshotCache::default())),
            last_progress_emit: Arc::new(RwLock::new(HashMap::new())),
            emit_interval,
        }
    }

    /// Subscribes a consumer to the bounded `EngineEvent` broadcast channel.
    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.tx.subscribe()
    }

    /// Emits a non-progress event immediately (updating cached task state if applicable).
    pub fn emit(&self, event: EngineEvent) {
        if let EngineEvent::TaskStateChanged {
            task_id, to, at_ms, ..
        } = &event
        {
            let mut guard = self
                .tasks
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut now_finished = false;
            let mut now_active = false;
            if let Some(snap) = guard.entries.get_mut(task_id) {
                let was_finished = is_finished_task_state(snap.state);
                snap.state = *to;
                snap.updated_at_ms = *at_ms;
                if is_finished_task_state(*to) {
                    now_finished = true;
                } else if was_finished {
                    now_active = true;
                }
            }
            if now_finished {
                guard.record_finished(*task_id);
            } else if now_active {
                guard.clear_finished(*task_id);
            }
            drop(guard);
            if is_finished_task_state(*to) {
                let mut times = self
                    .last_progress_emit
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                times.remove(task_id);
            }
        }
        let _ = self.tx.send(event);
    }

    /// Records a progress snapshot in the state cache and broadcasts it if the coalescing
    /// interval has elapsed (or `force` is true, e.g., on completion).
    pub fn emit_progress(&self, snapshot: TaskProgressSnapshot, force: bool) {
        let task_id = snapshot.task_id;
        let finished = is_finished_task_state(snapshot.state);
        {
            let mut guard = self
                .tasks
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let was_finished = guard
                .entries
                .get(&task_id)
                .is_some_and(|s| is_finished_task_state(s.state));
            guard.entries.insert(task_id, snapshot.clone());
            if finished {
                guard.record_finished(task_id);
            } else if was_finished {
                guard.clear_finished(task_id);
            }
        }

        let now = Instant::now();
        let should_send = if finished {
            let mut times = self
                .last_progress_emit
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            times.remove(&task_id);
            true
        } else if force || self.emit_interval.is_zero() {
            let mut times = self
                .last_progress_emit
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            times.insert(task_id, now);
            true
        } else {
            let mut times = self
                .last_progress_emit
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match times.get(&task_id) {
                Some(prev) if now.duration_since(*prev) < self.emit_interval => false,
                _ => {
                    times.insert(task_id, now);
                    true
                }
            }
        };

        if should_send {
            let _ = self.tx.send(EngineEvent::TransferProgress(snapshot));
        }
    }

    /// Returns all currently tracked [`TaskProgressSnapshot`]s sorted by `(updated_at_ms, task_id)`.
    pub fn task_snapshots(&self) -> Vec<TaskProgressSnapshot> {
        let guard = self
            .tasks
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut out: Vec<TaskProgressSnapshot> = guard.entries.values().cloned().collect();
        out.sort_by_key(|s| (s.updated_at_ms, s.task_id));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_progress(task_id: TransferId, bytes_done: u64) -> TaskProgressSnapshot {
        TaskProgressSnapshot {
            task_id,
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            state: TransferState::Running,
            bytes_done,
            total_bytes: 1000,
            chunks_done: bytes_done / 100,
            total_chunks: 10,
            bytes_per_sec: 1000,
            eta_seconds: Some(1),
            active_workers: 2,
            target_workers: 4,
            updated_at_ms: bytes_done as i64,
        }
    }

    #[test]
    fn coalesces_progress_and_recovers_via_snapshot_on_lag() {
        let bus = EngineEventBus::new(16, Duration::from_secs(10));
        let mut rx = bus.subscribe();
        let tid = TransferId::new();

        // First emit goes through; second within interval is coalesced; forced goes through.
        bus.emit_progress(sample_progress(tid, 100), false);
        bus.emit_progress(sample_progress(tid, 200), false);
        bus.emit_progress(sample_progress(tid, 300), true);

        let ev1 = rx.try_recv().expect("first progress");
        let ev2 = rx.try_recv().expect("forced progress");
        assert!(rx.try_recv().is_err(), "intermediate should be coalesced");
        assert!(matches!(
            ev1,
            EngineEvent::TransferProgress(ref p) if p.bytes_done == 100
        ));
        assert!(matches!(
            ev2,
            EngineEvent::TransferProgress(ref p) if p.bytes_done == 300
        ));

        // Flood channel > capacity (16) to verify lag + snapshot recovery.
        for i in 0..40 {
            bus.emit(EngineEvent::LogNotice {
                level: NoticeLevel::Info,
                task_id: Some(tid),
                message: format!("msg {i}"),
            });
        }
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        let snaps = bus.task_snapshots();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].bytes_done, 300);
    }

    #[test]
    fn caps_finished_snapshots_fifo_while_preserving_active_and_pruning_failed() {
        let bus = EngineEventBus::new(16, Duration::from_secs(60));
        let active_id = TransferId::new();
        bus.emit_progress(sample_progress(active_id, 50), false);

        let failed_id = TransferId::new();
        bus.emit_progress(sample_progress(failed_id, 10), false);
        assert!(
            bus.last_progress_emit
                .read()
                .expect("read")
                .contains_key(&failed_id)
        );
        bus.emit(EngineEvent::TaskStateChanged {
            task_id: failed_id,
            from: Some(TransferState::Running),
            to: TransferState::Failed,
            reason: Some("io err".into()),
            at_ms: 99,
        });
        assert!(
            !bus.last_progress_emit
                .read()
                .expect("read")
                .contains_key(&failed_id),
            "Failed transition must prune last_progress_emit"
        );

        let mut first_completed = None;
        for i in 0..(MAX_FINISHED_TASK_SNAPSHOTS + 20) {
            let tid = TransferId::new();
            if i == 0 {
                first_completed = Some(tid);
            }
            let mut snap = sample_progress(tid, 1000);
            snap.state = TransferState::Completed;
            snap.updated_at_ms = 100 + i as i64;
            bus.emit_progress(snap, true);
        }

        let snaps = bus.task_snapshots();
        assert_eq!(snaps.len(), 1 + MAX_FINISHED_TASK_SNAPSHOTS);
        assert!(snaps.iter().any(|s| s.task_id == active_id));
        assert!(!snaps.iter().any(|s| s.task_id == failed_id));
        assert!(
            !snaps.iter().any(|s| Some(s.task_id) == first_completed),
            "oldest finished snapshot must be FIFO-evicted"
        );
    }
}
