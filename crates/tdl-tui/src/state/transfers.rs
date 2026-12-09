use std::collections::HashMap;
use std::time::{Duration, Instant};

use tdl_core::{TransferState, TransferTask};
use tdl_engine::{EngineEvent, EngineSnapshot, TaskProgressSnapshot};

use super::types::{RateLimitRecord, stored_progress};
use super::{MAX_RATE_LIMIT_EVENTS, TuiApp};

fn normalize_engine_snapshot(snap: &mut TaskProgressSnapshot) {
    if snap.state != TransferState::Running {
        snap.bytes_per_sec = 0;
        snap.eta_seconds = None;
        snap.active_workers = 0;
    }
    if !snap.state.is_active() {
        snap.target_workers = 0;
    }
}

/// Returns `true` when an incoming state/timestamp cannot supersede an existing entry:
/// strictly older timestamp, same-ms non-terminal attempting to regress a terminal state, or
/// (for `TransferProgress`) same-ms active state attempting to regress a settled non-queued state.
fn is_stale_update(
    existing_ms: i64,
    existing_state: TransferState,
    incoming_ms: i64,
    incoming_state: TransferState,
    progress_only: bool,
) -> bool {
    if existing_ms > incoming_ms {
        return true;
    }
    if existing_ms == incoming_ms {
        if existing_state.is_terminal() && !incoming_state.is_terminal() {
            return true;
        }
        if progress_only
            && !existing_state.is_active()
            && existing_state != TransferState::Queued
            && incoming_state.is_active()
        {
            return true;
        }
    }
    false
}

impl TuiApp {
    /// Bytes done and total for a task, preferring live progress over the persisted bitmap.
    pub(crate) fn task_progress(&self, task: &TransferTask) -> (u64, u64) {
        self.live_snapshots.get(&task.id).map_or_else(
            || (task.bitmap.completed_bytes(), task.bitmap.total_size()),
            |s| (s.bytes_done, s.total_bytes),
        )
    }

    /// Aggregate speed of the active namespace's running transfers.
    pub(crate) fn total_speed(&self) -> u64 {
        self.live_snapshots
            .values()
            .filter(|s| s.namespace == self.active_namespace && s.state == TransferState::Running)
            .map(|s| s.bytes_per_sec)
            .fold(0u64, u64::saturating_add)
    }

    /// Merges an out-of-band engine snapshot without regressing newer live/persisted state.
    pub(super) fn apply_engine_snapshot(&mut self, snap: EngineSnapshot) {
        let mut needs_clamp = false;
        for mut t in snap.tasks {
            if t.namespace != self.active_namespace {
                continue;
            }
            normalize_engine_snapshot(&mut t);
            if self.live_snapshots.get(&t.task_id).is_some_and(|existing| {
                is_stale_update(
                    existing.updated_at_ms,
                    existing.state,
                    t.updated_at_ms,
                    t.state,
                    false,
                )
            }) {
                continue;
            }
            if self
                .persisted_tasks
                .get(&t.task_id)
                .is_some_and(|persisted| {
                    is_stale_update(
                        persisted.updated_at_ms,
                        persisted.state,
                        t.updated_at_ms,
                        t.state,
                        false,
                    )
                })
            {
                continue;
            }
            if !t.state.is_active()
                && !self.live_snapshots.contains_key(&t.task_id)
                && self
                    .persisted_tasks
                    .get(&t.task_id)
                    .is_none_or(|persisted| !persisted.state.is_active())
            {
                continue;
            }
            let prev_active = self
                .live_snapshots
                .get(&t.task_id)
                .map(|prev| prev.state.is_active());
            if prev_active.is_none_or(|a| a != t.state.is_active()) {
                needs_clamp = true;
            }
            self.live_snapshots.insert(t.task_id, t);
        }
        if self.switching_from.is_none() {
            self.pool_telemetry = snap.pool;
        }
        if needs_clamp {
            self.clamp_active_selection();
        }
    }

    /// Applies an [`EngineEvent`] directly (useful in `TestBackend` tests and worker updates).
    pub fn apply_engine_event(&mut self, event: EngineEvent) {
        // Task events name their account; the rest are un-namespaced telemetry that may still
        // come from the engine being replaced while a switch is pending.
        let namespace = match &event {
            EngineEvent::TaskAdded { namespace, .. } => Some(namespace),
            EngineEvent::TransferProgress(snap) => Some(&snap.namespace),
            _ => None,
        };
        match namespace {
            Some(ns) if *ns != self.active_namespace => return,
            Some(_) => self.switching_from = None,
            None if self.switching_from.is_some() => return,
            None => {}
        }
        let mut needs_clamp = false;
        match event {
            EngineEvent::TaskAdded {
                task_id,
                namespace,
                kind,
                total_bytes,
                destination: _,
            } => {
                self.live_snapshots.entry(task_id).or_insert_with(|| {
                    TaskProgressSnapshot::queued(task_id, namespace, kind, total_bytes, 0)
                });
            }
            EngineEvent::TaskStateChanged {
                task_id, to, at_ms, ..
            } => {
                if self
                    .live_snapshots
                    .get(&task_id)
                    .is_some_and(|s| is_stale_update(s.updated_at_ms, s.state, at_ms, to, false))
                    || self.persisted_tasks.get(&task_id).is_some_and(|t| {
                        is_stale_update(t.updated_at_ms, t.state, at_ms, to, false)
                    })
                {
                    return;
                }
                let was_completed = self
                    .live_snapshots
                    .get(&task_id)
                    .map(|s| s.state)
                    .or_else(|| self.persisted_tasks.get(&task_id).map(|t| t.state))
                    == Some(TransferState::Completed);
                self.fx_completed |= to == TransferState::Completed && !was_completed;
                if let Some(snap) = self.live_snapshots.get_mut(&task_id) {
                    snap.state = to;
                    snap.updated_at_ms = at_ms;
                    normalize_engine_snapshot(snap);
                }
                if let Some(task) = self.persisted_tasks.get_mut(&task_id) {
                    task.state = to;
                    task.updated_at_ms = at_ms;
                }
                needs_clamp = true;
            }
            EngineEvent::TransferProgress(mut snap) => {
                normalize_engine_snapshot(&mut snap);
                if self.live_snapshots.get(&snap.task_id).is_some_and(|s| {
                    is_stale_update(
                        s.updated_at_ms,
                        s.state,
                        snap.updated_at_ms,
                        snap.state,
                        true,
                    )
                }) || self.persisted_tasks.get(&snap.task_id).is_some_and(|t| {
                    is_stale_update(
                        t.updated_at_ms,
                        t.state,
                        snap.updated_at_ms,
                        snap.state,
                        true,
                    )
                }) {
                    return;
                }
                let prev_state = self
                    .live_snapshots
                    .get(&snap.task_id)
                    .map(|prev| prev.state)
                    .or_else(|| self.persisted_tasks.get(&snap.task_id).map(|t| t.state));
                let state_changed =
                    prev_state.is_none_or(|prev| prev.is_active() != snap.state.is_active());
                if let Some(task) = self.persisted_tasks.get_mut(&snap.task_id) {
                    task.state = snap.state;
                    task.updated_at_ms = snap.updated_at_ms;
                }
                self.fx_completed |= snap.state == TransferState::Completed
                    && prev_state != Some(TransferState::Completed);
                let skip_settled_insert = !snap.state.is_active()
                    && !self.live_snapshots.contains_key(&snap.task_id)
                    && prev_state.is_none_or(|s| !s.is_active());
                if !skip_settled_insert {
                    self.live_snapshots.insert(snap.task_id, snap);
                }
                needs_clamp = state_changed;
            }
            EngineEvent::RateLimitWait {
                dc_id,
                peer_id,
                wait_seconds,
                premium,
                kind,
                ..
            } => {
                if wait_seconds == 0 {
                    return;
                }
                if self.rate_limits.len() >= MAX_RATE_LIMIT_EVENTS {
                    self.rate_limits.pop_front();
                }
                self.rate_limits.push_back(RateLimitRecord {
                    dc_id,
                    peer_id,
                    wait_seconds,
                    premium,
                    kind,
                });
            }
            EngineEvent::LogNotice { message, .. } => self.set_status(false, &message),
            EngineEvent::Error { message, .. } => self.set_status(true, &message),
        }
        if needs_clamp {
            self.clamp_active_selection();
        }
    }

    /// Applies a persisted-task refresh using local receipt time for cross-process rate sampling.
    pub(super) fn apply_tasks_loaded_at(&mut self, tasks: Vec<TransferTask>, now: Instant) {
        let prev_persisted = std::mem::take(&mut self.persisted_tasks);
        let mut raw_storage_meta = HashMap::with_capacity(tasks.len());
        for mut task in tasks {
            let raw_ms = task.updated_at_ms;
            let raw_state = task.state;
            raw_storage_meta.insert(task.id, (raw_ms, raw_state));
            // Preserve newer in-memory state when a lagging SQLite poll arrives out of order.
            if let Some(prev) = prev_persisted.get(&task.id)
                && is_stale_update(
                    prev.updated_at_ms,
                    prev.state,
                    task.updated_at_ms,
                    task.state,
                    false,
                )
            {
                task.state = prev.state;
                task.updated_at_ms = prev.updated_at_ms;
            }
            if let Some(live) = self.live_snapshots.get(&task.id)
                && is_stale_update(
                    live.updated_at_ms,
                    live.state,
                    task.updated_at_ms,
                    task.state,
                    false,
                )
            {
                task.state = live.state;
                task.updated_at_ms = live.updated_at_ms;
            }
            self.persisted_tasks.insert(task.id, task);
        }
        // A stored-only transfer can disappear (e.g. another process purged its namespace).
        for id in self.external_transfer_samples.keys() {
            if !self.persisted_tasks.contains_key(id)
                && self.live_snapshots.get(id).is_some_and(|snap| {
                    snap.active_workers == 0 && snap.target_workers == 0 && snap.state.is_active()
                })
            {
                self.live_snapshots.remove(id);
            }
        }
        let mut next_samples = HashMap::new();
        for task in self.persisted_tasks.values() {
            let (raw_ms, raw_state) = raw_storage_meta
                .get(&task.id)
                .copied()
                .unwrap_or((task.updated_at_ms, task.state));
            let bytes = task.bitmap.completed_bytes();
            let mut rate = None;
            let mut reset = false;
            if task.state.is_active() {
                let mut sample = (bytes, now);
                if let Some(&(prev_bytes, prev_at)) = self.external_transfer_samples.get(&task.id) {
                    if bytes < prev_bytes {
                        reset = true;
                    } else if bytes == prev_bytes {
                        if now.saturating_duration_since(prev_at) >= Duration::from_secs(5) {
                            reset = true;
                        } else {
                            sample = (prev_bytes, prev_at);
                        }
                    } else if let Some(elapsed) =
                        now.checked_duration_since(prev_at).filter(|d| !d.is_zero())
                    {
                        rate = Some((bytes - prev_bytes) as f64 / elapsed.as_secs_f64());
                    }
                }
                next_samples.insert(task.id, sample);
            }

            if let Some(snap) = self.live_snapshots.get_mut(&task.id) {
                let fresh =
                    !is_stale_update(snap.updated_at_ms, snap.state, raw_ms, raw_state, false);
                if fresh {
                    snap.state = raw_state;
                    snap.updated_at_ms = raw_ms;
                    normalize_engine_snapshot(snap);
                    if snap.active_workers == 0 && snap.target_workers == 0 {
                        snap.bytes_done = bytes;
                        snap.total_bytes = task.bitmap.total_size();
                        if reset || snap.state != TransferState::Running {
                            snap.bytes_per_sec = 0;
                            snap.eta_seconds = None;
                        } else if let Some(rate) = rate {
                            snap.bytes_per_sec = if snap.bytes_per_sec == 0 {
                                rate as u64
                            } else {
                                (snap.bytes_per_sec as f64 * 0.65 + rate * 0.35) as u64
                            };
                            snap.eta_seconds = (snap.bytes_per_sec > 0).then(|| {
                                snap.total_bytes.saturating_sub(bytes) / snap.bytes_per_sec
                            });
                        }
                    }
                }
            } else if task.state.is_active() {
                self.live_snapshots.insert(task.id, stored_progress(task));
            }
        }
        self.live_snapshots.retain(|id, snap| {
            // Keep inactive snapshots only if raw persisted storage still lags behind as active
            // so `active_transfer_rows` does not resurrect a freshly paused/finished task.
            snap.state.is_active()
                || raw_storage_meta
                    .get(id)
                    .is_some_and(|&(_, state)| state.is_active())
        });
        self.external_transfer_samples = next_samples;
    }
}
