use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tdl_core::{ChunkAlign, Namespace, TransferId, TransferKind, TransferState, TransferTask};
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

/// What produced a transfer update. A committed claim or a full read can
/// reveal a new attempt using the same deterministic transfer ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferUpdateKind {
    Progress,
    StateChange,
    Snapshot,
    Claim,
}

impl TransferUpdateKind {
    /// Only a committed claim can move an inactive task straight to Running.
    /// A stopped claim with no prior announcement is a restored snapshot.
    pub fn transition(from: Option<TransferState>, to: TransferState) -> Self {
        use TransferState::{Canceled, Failed, Paused, Queued, Running};
        match (from, to) {
            (Some(Queued | Paused | Failed), Running) => Self::Claim,
            (None, Paused | Canceled) => Self::Snapshot,
            _ => Self::StateChange,
        }
    }
}

/// A terminal state cannot be undone by late events from the same attempt.
/// A strictly newer SQLite or engine snapshot can recover a missed restart.
pub fn is_stale_transfer_update(
    existing_ms: i64,
    existing_state: TransferState,
    incoming_ms: i64,
    incoming_state: TransferState,
    kind: TransferUpdateKind,
) -> bool {
    if existing_ms > incoming_ms {
        return true;
    }
    if kind == TransferUpdateKind::StateChange
        && is_finished_task_state(existing_state)
        && incoming_state == existing_state
    {
        return true;
    }
    if existing_state.is_terminal() && incoming_state != existing_state {
        return match kind {
            TransferUpdateKind::Claim => {
                incoming_state != TransferState::Running || existing_ms == incoming_ms
            }
            TransferUpdateKind::Snapshot => existing_ms == incoming_ms,
            TransferUpdateKind::StateChange | TransferUpdateKind::Progress => true,
        };
    }
    kind == TransferUpdateKind::Progress
        && is_idle_task_state(existing_state)
        && incoming_state.is_active()
}

/// Identity of the bytes in a stream. Compute it once per payload, without
/// retaining access hashes or file references in the event cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StreamPayload(Arc<str>);

impl StreamPayload {
    pub(crate) fn new(location: &tdl_protocol::FileLocation) -> Self {
        Self(crate::services::plan::fingerprint(location.payload_id()).into())
    }
}

/// The latest snapshot of a task and when its progress was last broadcast.
#[derive(Debug)]
struct CachedTask {
    snapshot: TaskProgressSnapshot,
    stream: Option<StreamPayload>,
    /// `None` once the task finishes, so its next progress (after a restart) is sent at once.
    last_sent: Option<Instant>,
    /// Whether a progress update was coalesced since the last broadcast for this task.
    pending: bool,
}

impl CachedTask {
    /// Recover a committed payload change whose event was lost. Streams have
    /// no durable bitmap until EOF, even after a refresh reveals the size.
    fn reconcile_download(
        &mut self,
        task: &TransferTask,
        next: &mut TaskProgressSnapshot,
        part_size: i32,
        remaining: Option<u64>,
    ) -> bool {
        let mut total = task.bitmap.total_size();
        if total == 0
            && let Some(media) = &task.media
        {
            total = media.size.unwrap_or_default();
            if self
                .stream
                .as_ref()
                .is_some_and(|key| key == &StreamPayload::new(&media.location))
            {
                // The same bytes still back the live offset. A refreshed
                // size can commit just before the worker is dropped.
                if next.total_bytes == total {
                    return false;
                }
                next.total_bytes = total;
                next.eta_seconds = None;
                return true;
            }
        }
        // Equal lengths alone cannot establish that the payload is unchanged.
        self.stream = None;
        let done = task.bitmap.completed_bytes();
        // An interrupted replacement can leave the old attempt's partial
        // chunk count behind. An empty bitmap has just one contiguous gap.
        // AppConfig validates that part_size divides 1 MiB, so even at a
        // boundary the count is exact without materializing a second plan.
        // A stream with a learned length still has a zero-size bitmap.
        let full_plan = if part_size > 0 {
            let count = task.bitmap.total_size().div_ceil(part_size as u64);
            if count <= tdl_protocol::MAX_PLANNED_CHUNKS as u64 {
                count
            } else {
                0
            }
        } else {
            0
        };
        if next.total_bytes == total
            && next.bytes_done == done
            && (done > 0
                || (next.chunks_done == 0
                    && next.total_chunks == full_plan
                    && next.bytes_per_sec == 0
                    && next.eta_seconds.is_none()))
        {
            return false;
        }
        (next.chunks_done, next.total_chunks) = if done == 0 {
            (0, full_plan)
        } else if let Some(left) = remaining {
            // The plan counts requests in this attempt, excluding any
            // resumed bytes. A short read can add more requests, so a new
            // commit advances the counter even if the gap count is unchanged.
            let (plan, minimum) =
                if next.total_bytes == total && next.bytes_done < done && next.total_chunks > 0 {
                    (next.total_chunks, next.chunks_done.saturating_add(1))
                } else {
                    (full_plan, 1)
                };
            let completed = plan.saturating_sub(left).max(minimum);
            (completed, completed.saturating_add(left))
        } else {
            (0, 0)
        };
        next.total_bytes = total;
        next.bytes_done = done;
        next.bytes_per_sec = 0;
        next.eta_seconds = None;
        true
    }
}

#[derive(Debug, Default)]
struct TaskSnapshotCache {
    entries: HashMap<TransferId, CachedTask>,
    idle_order: VecDeque<TransferId>,
}

impl TaskSnapshotCache {
    fn record_idle(&mut self, task_id: TransferId) {
        self.clear_idle(task_id);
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
    /// Apply an accepted transition. Until the first sample of a restart
    /// arrives, do not show the previous attempt's completed counters.
    pub fn apply_state_change(&mut self, to: TransferState, at_ms: i64) {
        if self.state.is_terminal() && to != self.state {
            self.bytes_done = 0;
            self.chunks_done = 0;
        }
        self.state = to;
        self.updated_at_ms = at_ms;
        self.normalize_for_state();
    }

    /// Clears inactive telemetry and reconciles known or observed sizes on completion.
    pub fn normalize_for_state(&mut self) {
        if self.state == TransferState::Completed {
            if self.total_bytes > 0 {
                self.bytes_done = self.total_bytes;
            } else if self.bytes_done > 0 {
                self.total_bytes = self.bytes_done;
            }
        }
        if self.state != TransferState::Running {
            self.bytes_per_sec = 0;
            self.eta_seconds = None;
            self.active_workers = 0;
        }
        if !self.state.is_active() {
            self.target_workers = 0;
        }
    }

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
        /// `None` for a recovered attempt whose claim was never announced.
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
    pub(crate) fn publish_attempt(
        &self,
        task: &TransferTask,
        previous_state: Option<TransferState>,
        total_bytes: u64,
        destination: Option<PathBuf>,
        reason: Option<String>,
    ) {
        let mut snapshot = TaskProgressSnapshot::queued(
            task.id,
            task.namespace.clone(),
            task.kind,
            total_bytes,
            task.updated_at_ms,
        );
        snapshot.state = task.state;
        snapshot.bytes_done = task.bitmap.completed_bytes();
        snapshot.normalize_for_state();
        let mut cache = self.lock_tasks();
        if let Some(prior) = cache.entries.get(&task.id) {
            // A full resync must be able to distinguish the successor even
            // when wall time regressed or both attempts share a millisecond.
            let floor = prior
                .snapshot
                .updated_at_ms
                .saturating_add(i64::from(prior.snapshot.state.is_terminal()));
            snapshot.updated_at_ms = snapshot.updated_at_ms.max(floor);
        }
        let previous = cache.entries.insert(
            task.id,
            CachedTask {
                snapshot: snapshot.clone(),
                stream: None,
                last_sent: None,
                pending: false,
            },
        );
        if is_idle_task_state(task.state) {
            cache.record_idle(task.id);
        } else if previous.is_some() {
            cache.clear_idle(task.id);
        }
        let _ = self.tx.send(EngineEvent::TaskAdded {
            task_id: task.id,
            namespace: task.namespace.clone(),
            kind: task.kind,
            total_bytes,
            destination,
        });
        let _ = self.tx.send(EngineEvent::TaskStateChanged {
            task_id: task.id,
            from: previous_state,
            to: task.state,
            reason,
            at_ms: snapshot.updated_at_ms,
        });
        // A fresh subscriber has only seen TaskAdded's zero counters. Publish
        // verified bytes before opening the writer, even if the previous
        // attempt had the same counts. A new attempt also clears stale rates.
        if snapshot.bytes_done > 0 || previous.is_some() || previous_state.is_none() {
            let _ = self.tx.send(EngineEvent::TransferProgress(snapshot));
        }
        drop(cache);
    }

    pub(crate) fn warn(&self, message: String) {
        self.emit(EngineEvent::LogNotice {
            level: NoticeLevel::Warn,
            task_id: None,
            message,
        });
    }

    /// Only the owner may call this, after stopping the workers and before
    /// releasing the task guard. A worker can lose its publication (or its
    /// entire future) after SQLite commits a new payload or rate-limit state.
    pub(crate) fn reconcile_interrupted(
        &self,
        task: &TransferTask,
        latest: Option<TaskProgressSnapshot>,
        part_size: i32,
        align: ChunkAlign,
    ) {
        // Only a missing or stale worker sample needs the remaining plan.
        // Count outside the cache lock so unrelated transfers can publish.
        let remaining = if task.kind == TransferKind::Download
            && !task.bitmap.ranges().is_empty()
            && latest.as_ref().is_none_or(|s| {
                s.bytes_done != task.bitmap.completed_bytes()
                    || s.total_bytes != task.bitmap.total_size()
            }) {
            task.bitmap
                .missing_aligned_chunk_count(part_size, align)
                .ok()
                .map(|n| n as u64)
        } else {
            None
        };
        let mut cache = self.lock_tasks();
        let Some(entry) = cache.entries.get_mut(&task.id) else {
            return;
        };
        let previous = &entry.snapshot;
        if !previous.state.is_active() || !task.state.is_active() {
            return;
        }
        let from = previous.state;
        let previous_at_ms = previous.updated_at_ms;
        let has_sample = latest.is_some();
        let mut next = latest.unwrap_or_else(|| previous.clone());
        let changed = task.kind == TransferKind::Download
            && entry.reconcile_download(task, &mut next, part_size, remaining);
        if !has_sample && !changed && from == task.state {
            return;
        }
        let at_ms = next
            .updated_at_ms
            .max(task.updated_at_ms)
            .max(previous_at_ms);
        next.apply_state_change(task.state, at_ms);
        entry.pending = false;
        entry.snapshot = next.clone();
        if from != task.state {
            let _ = self.tx.send(EngineEvent::TaskStateChanged {
                task_id: task.id,
                from: Some(from),
                to: task.state,
                reason: None,
                at_ms,
            });
        }
        let _ = self.tx.send(EngineEvent::TransferProgress(next));
    }

    /// Store the same timeline subscribers have already observed. A later
    /// restart may happen after this task has fallen out of the bounded cache.
    pub(crate) fn transition_time(&self, task_id: TransferId, now_ms: i64) -> i64 {
        self.lock_tasks()
            .entries
            .get(&task_id)
            .map_or(now_ms, |cached| now_ms.max(cached.snapshot.updated_at_ms))
    }

    /// Publish a transition after the SQLite write has succeeded.
    pub(crate) fn emit_committed_transition(
        &self,
        task_id: TransferId,
        from: TransferState,
        to: TransferState,
        reason: Option<String>,
        at_ms: i64,
        worker: Option<&crate::CancelToken>,
    ) {
        self.publish(
            EngineEvent::TaskStateChanged {
                task_id,
                from: Some(from),
                to,
                reason,
                at_ms,
            },
            true,
            worker,
        );
    }

    /// Emits a non-progress event immediately (updating cached task state if applicable).
    pub fn emit(&self, event: EngineEvent) {
        self.publish(event, false, None);
    }

    fn publish(
        &self,
        mut event: EngineEvent,
        committed: bool,
        worker: Option<&crate::CancelToken>,
    ) {
        match &mut event {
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
                            tdl_core::now_unix_ms(),
                        ),
                        stream: None,
                        last_sent: None,
                        pending: false,
                    });
                }
                let _ = self.tx.send(event);
                drop(cache);
            }
            EngineEvent::TaskStateChanged {
                task_id, to, at_ms, ..
            } => {
                let mut cache = self.lock_tasks();
                // A shared worker can outlive the attempt that committed its
                // rate-limit change. Check under the same lock as publish_attempt
                // before advancing the timestamp to the current attempt's clock.
                if worker.is_some_and(crate::CancelToken::is_cancelled) {
                    return;
                }
                let mut pending = None;
                if let Some(cached) = cache.entries.get_mut(task_id) {
                    // Wall time can move backwards between sampling and commit.
                    // Keep the event timestamp monotonic so a subscriber that
                    // already saw the sample will still apply the durable state.
                    if committed {
                        *at_ms = (*at_ms).max(cached.snapshot.updated_at_ms);
                    }
                    if is_stale_transfer_update(
                        cached.snapshot.updated_at_ms,
                        cached.snapshot.state,
                        *at_ms,
                        *to,
                        TransferUpdateKind::StateChange,
                    ) {
                        return;
                    }
                    let was_idle = is_idle_task_state(cached.snapshot.state);
                    // Flush the latest coalesced progress before the state change so a
                    // failure or pause never hides committed byte/chunk counts.
                    if std::mem::take(&mut cached.pending) {
                        pending = Some(cached.snapshot.clone());
                    }
                    cached.snapshot.apply_state_change(*to, *at_ms);
                    if is_finished_task_state(*to) {
                        cached.last_sent = None;
                    }
                    if is_idle_task_state(*to) {
                        cache.record_idle(*task_id);
                    } else if was_idle {
                        cache.clear_idle(*task_id);
                    }
                }
                if let Some(snapshot) = pending {
                    let _ = self.tx.send(EngineEvent::TransferProgress(snapshot));
                }
                let _ = self.tx.send(event);
                drop(cache);
            }
            _ => {
                let _ = self.tx.send(event);
            }
        }
    }

    /// Records a progress snapshot in the state cache and broadcasts it if the coalescing
    /// interval has elapsed (or `force` is true, e.g., on completion).
    pub(crate) fn emit_progress(&self, snapshot: TaskProgressSnapshot, force: bool) {
        self.publish_progress(snapshot, force, false, None, None);
    }

    /// Only a committed payload replacement may lower byte counts on a regressed clock.
    pub(crate) fn emit_payload_reset(
        &self,
        snapshot: TaskProgressSnapshot,
        worker: Option<&crate::CancelToken>,
    ) {
        self.publish_progress(snapshot, true, true, worker, None);
    }

    /// A dropped parent cancels its workers before a successor can claim the ID.
    pub(crate) fn emit_worker_progress(
        &self,
        snapshot: TaskProgressSnapshot,
        cancel: &crate::CancelToken,
    ) {
        self.publish_progress(snapshot, false, false, Some(cancel), None);
    }

    pub(crate) fn emit_stream_progress(
        &self,
        snapshot: TaskProgressSnapshot,
        payload: &StreamPayload,
        force: bool,
        reset: bool,
    ) {
        self.publish_progress(snapshot, force, reset, None, Some(payload.clone()));
    }

    fn publish_progress(
        &self,
        mut snapshot: TaskProgressSnapshot,
        force: bool,
        reset: bool,
        worker: Option<&crate::CancelToken>,
        stream: Option<StreamPayload>,
    ) {
        let task_id = snapshot.task_id;
        let finished = is_finished_task_state(snapshot.state);
        let idle = is_idle_task_state(snapshot.state);
        let now = Instant::now();
        let mut cache = self.lock_tasks();
        // Check under the same lock as publish_attempt. An old worker may
        // have sampled before cancellation and reached this lock afterwards.
        if worker.is_some_and(crate::CancelToken::is_cancelled) {
            return;
        }
        let previous = cache.entries.get(&task_id);
        let prev_sent = previous.and_then(|c| c.last_sent);
        if let Some(prior) = previous.map(|c| &c.snapshot)
            && prior.state.is_active()
            && snapshot.updated_at_ms < prior.updated_at_ms
        {
            if snapshot.state != prior.state || (!reset && snapshot.bytes_done < prior.bytes_done) {
                return;
            }
            snapshot.updated_at_ms = prior.updated_at_ms;
        }
        let previous_idle = previous
            .map(|c| &c.snapshot)
            .filter(|s| is_idle_task_state(s.state));
        if let Some(prior) = previous_idle {
            // The final sample can be taken on either side of the commit.
            // Its counters belong to the transition, even after a clock change.
            if prior.state == snapshot.state {
                snapshot.updated_at_ms = prior.updated_at_ms;
            } else if is_stale_transfer_update(
                prior.updated_at_ms,
                prior.state,
                snapshot.updated_at_ms,
                snapshot.state,
                TransferUpdateKind::Progress,
            ) {
                return;
            }
        }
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
        snapshot.normalize_for_state();
        let event = should_send.then(|| EngineEvent::TransferProgress(snapshot.clone()));
        let was_idle = previous_idle.is_some();
        cache.entries.insert(
            task_id,
            CachedTask {
                snapshot,
                stream,
                last_sent,
                pending: !should_send,
            },
        );
        if idle {
            cache.record_idle(task_id);
        } else if was_idle {
            cache.clear_idle(task_id);
        }

        if let Some(event) = event {
            let _ = self.tx.send(event);
        }
        drop(cache);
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
mod tests;
