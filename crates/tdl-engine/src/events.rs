use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tdl_core::{Namespace, TransferId, TransferKind, TransferState, TransferTask};
use tdl_protocol::AppConfigHints;
use tokio::sync::broadcast;

const MAX_IDLE_TASK_SNAPSHOTS: usize = 256;

const fn is_finished_task_state(state: TransferState) -> bool {
    state.is_terminal() || matches!(state, TransferState::Failed)
}

/// Finished or paused: nothing updates the snapshot until the task runs again, so only the most
/// recent [`MAX_IDLE_TASK_SNAPSHOTS`] such snapshots are kept.
const fn is_idle_task_state(state: TransferState) -> bool {
    is_finished_task_state(state) || matches!(state, TransferState::Paused)
}

/// Rejects out-of-order transfer updates when reconciling progress and snapshots.
/// At equal timestamps, a full snapshot or state change can resume a paused or
/// failed task, but a delayed progress event cannot. Terminal states win either way.
pub fn is_stale_transfer_update(
    existing_ms: i64,
    existing_state: TransferState,
    incoming_ms: i64,
    incoming_state: TransferState,
    progress_only: bool,
) -> bool {
    if existing_ms != incoming_ms {
        return existing_ms > incoming_ms;
    }
    (existing_state.is_terminal() && !incoming_state.is_terminal())
        || (progress_only && is_idle_task_state(existing_state) && incoming_state.is_active())
}

/// The latest snapshot of a task and when its progress was last broadcast.
#[derive(Debug)]
struct CachedTask {
    snapshot: TaskProgressSnapshot,
    /// `None` once the task finishes, so its next progress (after a restart) is sent at once.
    last_sent: Option<Instant>,
    /// Whether a progress update was coalesced since the last broadcast for this task.
    pending: bool,
}

#[derive(Debug, Default)]
struct TaskSnapshotCache {
    entries: HashMap<TransferId, CachedTask>,
    idle_order: VecDeque<TransferId>,
}

impl TaskSnapshotCache {
    fn record_idle(&mut self, task_id: TransferId) {
        if let Some(pos) = self.idle_order.iter().position(|id| *id == task_id) {
            self.idle_order.remove(pos);
        }
        self.idle_order.push_back(task_id);
        while self.idle_order.len() > MAX_IDLE_TASK_SNAPSHOTS {
            let Some(evicted_id) = self.idle_order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&evicted_id)
                .is_some_and(|cached| is_idle_task_state(cached.snapshot.state))
            {
                self.entries.remove(&evicted_id);
            }
        }
    }

    fn clear_idle(&mut self, task_id: TransferId) {
        if let Some(pos) = self.idle_order.iter().position(|id| *id == task_id) {
            self.idle_order.remove(pos);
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

impl TaskProgressSnapshot {
    /// Builds an initial zeroed [`TransferState::Queued`] snapshot for a newly added task.
    pub fn queued(
        task_id: TransferId,
        namespace: Namespace,
        kind: TransferKind,
        total_bytes: u64,
        updated_at_ms: i64,
    ) -> Self {
        Self {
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
            updated_at_ms,
        }
    }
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

fn serialize_opt_path_display<S: serde::Serializer>(
    path: &Option<PathBuf>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match path {
        Some(p) => serializer.serialize_some(&p.display().to_string()),
        None => serializer.serialize_none(),
    }
}

/// Typed domain events broadcast by the headless transfer engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EngineEvent {
    TaskAdded {
        task_id: TransferId,
        namespace: Namespace,
        kind: TransferKind,
        total_bytes: u64,
        #[serde(serialize_with = "serialize_opt_path_display")]
        destination: Option<PathBuf>,
    },
    TaskStateChanged {
        task_id: TransferId,
        from: Option<TransferState>,
        to: TransferState,
        reason: Option<String>,
        at_ms: i64,
    },
    /// The staged file was published under a different name.
    TaskDestinationChanged {
        task_id: TransferId,
        namespace: Namespace,
        #[serde(serialize_with = "serialize_opt_path_display")]
        destination: Option<PathBuf>,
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
    tasks: Arc<Mutex<TaskSnapshotCache>>,
    emit_interval: Duration,
}

impl EngineEventBus {
    /// Creates a new bounded event bus with `capacity` and coalescing `emit_interval`.
    ///
    /// # Panics
    ///
    /// Panics when `capacity` exceeds `usize::MAX / 2`, per [`broadcast::Sender::new`].
    pub fn new(capacity: usize, emit_interval: Duration) -> Self {
        Self {
            tx: broadcast::Sender::new(capacity.max(16)),
            tasks: Arc::new(Mutex::new(TaskSnapshotCache::default())),
            emit_interval,
        }
    }

    /// Subscribes a consumer to the bounded `EngineEvent` broadcast channel.
    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.tx.subscribe()
    }

    /// A committed claim starts a new attempt, even for an ID already cached.
    /// An ordinary duplicate TaskAdded notification carries no such guarantee.
    pub(crate) fn begin_attempt(
        &self,
        task: &TransferTask,
        previous_state: TransferState,
        total_bytes: u64,
        destination: Option<PathBuf>,
    ) {
        let mut snapshot = TaskProgressSnapshot::queued(
            task.id,
            task.namespace.clone(),
            task.kind,
            total_bytes,
            task.updated_at_ms,
        );
        snapshot.state = TransferState::Running;
        snapshot.bytes_done = task.bitmap.completed_bytes();
        let mut cache = self.lock_tasks();
        let previous = cache.entries.insert(
            task.id,
            CachedTask {
                snapshot: snapshot.clone(),
                last_sent: None,
                pending: false,
            },
        );
        if previous.is_some() {
            cache.clear_idle(task.id);
        }
        drop(cache);
        let _ = self.tx.send(EngineEvent::TaskAdded {
            task_id: task.id,
            namespace: task.namespace.clone(),
            kind: task.kind,
            total_bytes,
            destination,
        });
        let _ = self.tx.send(EngineEvent::TaskStateChanged {
            task_id: task.id,
            from: Some(previous_state),
            to: TransferState::Running,
            reason: None,
            at_ms: task.updated_at_ms,
        });
        // A fresh subscriber has only seen TaskAdded's zero counters. Publish
        // verified bytes before opening the writer, even if the previous
        // attempt had the same counts. A new attempt also clears stale rates.
        if snapshot.bytes_done > 0 || previous.is_some() {
            let _ = self.tx.send(EngineEvent::TransferProgress(snapshot));
        }
    }

    /// Emits a non-progress event immediately (updating cached task state if applicable).
    pub fn emit(&self, event: EngineEvent) {
        let mut pending = None;
        match &event {
            EngineEvent::TaskAdded {
                task_id,
                namespace,
                kind,
                total_bytes,
                ..
            } => {
                let mut cache = self.lock_tasks();
                if let std::collections::hash_map::Entry::Vacant(slot) =
                    cache.entries.entry(*task_id)
                {
                    slot.insert(CachedTask {
                        snapshot: TaskProgressSnapshot::queued(
                            *task_id,
                            namespace.clone(),
                            *kind,
                            *total_bytes,
                            crate::scheduler::now_unix_ms(),
                        ),
                        last_sent: None,
                        pending: false,
                    });
                }
            }
            EngineEvent::TaskStateChanged {
                task_id, to, at_ms, ..
            } => {
                let mut cache = self.lock_tasks();
                if let Some(cached) = cache.entries.get_mut(task_id) {
                    let was_idle = is_idle_task_state(cached.snapshot.state);
                    // Flush the latest coalesced progress before the state change so a
                    // failure or pause never hides committed byte/chunk counts.
                    if std::mem::take(&mut cached.pending) {
                        pending = Some(cached.snapshot.clone());
                    }
                    cached.snapshot.state = *to;
                    cached.snapshot.updated_at_ms = *at_ms;
                    if is_idle_task_state(*to) {
                        cached.snapshot.active_workers = 0;
                        cached.snapshot.target_workers = 0;
                        cached.snapshot.bytes_per_sec = 0;
                        cached.snapshot.eta_seconds = None;
                    }
                    if is_finished_task_state(*to) {
                        cached.last_sent = None;
                    }
                    if is_idle_task_state(*to) {
                        cache.record_idle(*task_id);
                    } else if was_idle {
                        cache.clear_idle(*task_id);
                    }
                }
            }
            _ => {}
        }
        if let Some(snapshot) = pending {
            let _ = self.tx.send(EngineEvent::TransferProgress(snapshot));
        }
        let _ = self.tx.send(event);
    }

    /// Records a progress snapshot in the state cache and broadcasts it if the coalescing
    /// interval has elapsed (or `force` is true, e.g., on completion).
    pub(crate) fn emit_progress(&self, snapshot: TaskProgressSnapshot, force: bool) {
        let task_id = snapshot.task_id;
        let finished = is_finished_task_state(snapshot.state);
        let idle = is_idle_task_state(snapshot.state);
        let now = Instant::now();
        let mut cache = self.lock_tasks();
        let (was_idle, prev_sent) = cache.entries.get(&task_id).map_or((false, None), |c| {
            (is_idle_task_state(c.snapshot.state), c.last_sent)
        });
        let should_send = finished
            || force
            || self.emit_interval.is_zero()
            || prev_sent.is_none_or(|prev| now.duration_since(prev) >= self.emit_interval);
        let last_sent = if finished {
            None
        } else if should_send {
            Some(now)
        } else {
            prev_sent
        };
        let event = should_send.then(|| EngineEvent::TransferProgress(snapshot.clone()));
        cache.entries.insert(
            task_id,
            CachedTask {
                snapshot,
                last_sent,
                pending: !should_send,
            },
        );
        if idle {
            cache.record_idle(task_id);
        } else if was_idle {
            cache.clear_idle(task_id);
        }
        drop(cache);

        if let Some(event) = event {
            let _ = self.tx.send(event);
        }
    }

    /// Returns all currently tracked [`TaskProgressSnapshot`]s sorted by `(updated_at_ms, task_id)`.
    pub(crate) fn task_snapshots(&self) -> Vec<TaskProgressSnapshot> {
        let mut out: Vec<TaskProgressSnapshot> = self
            .lock_tasks()
            .entries
            .values()
            .map(|cached| cached.snapshot.clone())
            .collect();
        out.sort_by_key(|s| (s.updated_at_ms, s.task_id));
        out
    }

    fn lock_tasks(&self) -> MutexGuard<'_, TaskSnapshotCache> {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
    fn resumed_claim_announces_verified_bytes_before_the_first_worker_update() {
        let bus = EngineEventBus::new(16, Duration::from_secs(60));
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, 8192, 100);
        task.state = TransferState::Running;
        task.bitmap.mark_range_done(0, 4096);
        for previous in [TransferState::Paused, TransferState::Failed] {
            let mut rx = bus.subscribe();
            bus.begin_attempt(&task, previous, 8192, None);
            bus.emit(EngineEvent::TaskStateChanged {
                task_id: task.id,
                from: Some(TransferState::Running),
                to: TransferState::Failed,
                reason: None,
                at_ms: task.updated_at_ms + 1,
            });
            assert!(matches!(rx.try_recv(), Ok(EngineEvent::TaskAdded { .. })));
            assert!(matches!(
                rx.try_recv(),
                Ok(EngineEvent::TaskStateChanged {
                    to: TransferState::Running,
                    ..
                })
            ));
            assert!(matches!(rx.try_recv(), Ok(EngineEvent::TransferProgress(p))
                if p.bytes_done == 4096 && p.total_bytes == 8192 && p.active_workers == 0));
            assert!(matches!(
                rx.try_recv(),
                Ok(EngineEvent::TaskStateChanged {
                    to: TransferState::Failed,
                    ..
                })
            ));
            task.updated_at_ms += 2;
        }
    }

    #[test]
    fn flushes_coalesced_progress_before_failure() {
        let bus = EngineEventBus::new(16, Duration::from_secs(60));
        let mut rx = bus.subscribe();
        let id = TransferId::new();
        bus.emit_progress(sample_progress(id, 100), true);
        let _ = rx.try_recv().expect("resume");
        bus.emit_progress(sample_progress(id, 200), false);
        assert!(rx.try_recv().is_err());
        bus.emit(EngineEvent::TaskStateChanged {
            task_id: id,
            from: Some(TransferState::Running),
            to: TransferState::Failed,
            at_ms: 201,
            reason: None,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineEvent::TransferProgress(p)) if p.bytes_done == 200 && p.chunks_done == 2
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineEvent::TaskStateChanged {
                to: TransferState::Failed,
                ..
            })
        ));
        assert!(rx.try_recv().is_err());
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
        let last_sent = |id: TransferId| {
            bus.lock_tasks()
                .entries
                .get(&id)
                .and_then(|cached| cached.last_sent)
        };
        assert!(last_sent(failed_id).is_some());
        bus.emit(EngineEvent::TaskStateChanged {
            task_id: failed_id,
            from: Some(TransferState::Running),
            to: TransferState::Failed,
            reason: Some("io err".into()),
            at_ms: 99,
        });
        assert!(
            last_sent(failed_id).is_none(),
            "Failed transition must clear the last progress send time"
        );

        let mut first_completed = None;
        for i in 0..(MAX_IDLE_TASK_SNAPSHOTS + 20) {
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
        assert_eq!(snaps.len(), 1 + MAX_IDLE_TASK_SNAPSHOTS);
        assert!(snaps.iter().any(|s| s.task_id == active_id));
        assert!(!snaps.iter().any(|s| s.task_id == failed_id));
        assert!(
            !snaps.iter().any(|s| Some(s.task_id) == first_completed),
            "oldest finished snapshot must be FIFO-evicted"
        );
    }

    #[test]
    fn caps_paused_snapshots_and_keeps_a_resumed_one() {
        let bus = EngineEventBus::new(16, Duration::from_secs(60));
        let pause = |task_id: TransferId, at_ms: i64| {
            bus.emit(EngineEvent::TaskStateChanged {
                task_id,
                from: Some(TransferState::Running),
                to: TransferState::Paused,
                reason: Some("paused".into()),
                at_ms,
            });
        };

        let resumed_id = TransferId::new();
        bus.emit_progress(sample_progress(resumed_id, 10), false);
        pause(resumed_id, 1);
        bus.emit(EngineEvent::TaskStateChanged {
            task_id: resumed_id,
            from: Some(TransferState::Paused),
            to: TransferState::Queued,
            reason: None,
            at_ms: 2,
        });

        let mut first_paused = None;
        for i in 0..(MAX_IDLE_TASK_SNAPSHOTS + 20) {
            let tid = TransferId::new();
            first_paused.get_or_insert(tid);
            bus.emit_progress(sample_progress(tid, 10), false);
            pause(tid, 100 + i as i64);
        }

        let snaps = bus.task_snapshots();
        assert_eq!(snaps.len(), 1 + MAX_IDLE_TASK_SNAPSHOTS);
        assert!(snaps.iter().any(|s| s.task_id == resumed_id));
        assert!(
            !snaps.iter().any(|s| Some(s.task_id) == first_paused),
            "oldest paused snapshot must be FIFO-evicted"
        );
    }

    #[test]
    fn duplicate_task_added_preserves_idle_eviction_tracking() {
        let bus = EngineEventBus::new(16, Duration::from_secs(60));
        let paused_id = TransferId::new();
        bus.emit_progress(sample_progress(paused_id, 10), false);
        bus.emit(EngineEvent::TaskStateChanged {
            task_id: paused_id,
            from: Some(TransferState::Running),
            to: TransferState::Paused,
            reason: Some("paused".into()),
            at_ms: 1,
        });

        // A duplicate TaskAdded on an already-idle entry must not drop it from `idle_order`.
        bus.emit(EngineEvent::TaskAdded {
            task_id: paused_id,
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            total_bytes: 1000,
            destination: None,
        });

        for i in 0..(MAX_IDLE_TASK_SNAPSHOTS + 5) {
            let tid = TransferId::new();
            let mut snap = sample_progress(tid, 1000);
            snap.state = TransferState::Completed;
            snap.updated_at_ms = 100 + i as i64;
            bus.emit_progress(snap, true);
        }

        let snaps = bus.task_snapshots();
        assert_eq!(snaps.len(), MAX_IDLE_TASK_SNAPSHOTS);
        assert!(
            !snaps.iter().any(|s| s.task_id == paused_id),
            "idle entry must remain eligible for FIFO eviction after duplicate TaskAdded"
        );
    }

    #[cfg(unix)]
    #[test]
    fn task_added_serializes_non_utf8_unix_destination() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let ev = EngineEvent::TaskAdded {
            task_id: TransferId::new(),
            namespace: Namespace::default(),
            kind: TransferKind::Download,
            total_bytes: 128,
            destination: Some(PathBuf::from(OsString::from_vec(
                b"/tmp/tdln_\xff/file.bin".to_vec(),
            ))),
        };
        let json = serde_json::to_string(&ev).expect("non-UTF-8 destination must serialize");
        assert!(json.contains("file.bin"), "json={json}");
    }
}
