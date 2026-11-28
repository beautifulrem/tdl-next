use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tdl_core::TransferId;

use crate::cancel::CancelToken;
use crate::error::EngineError;
use crate::events::{DcCooldownInfo, EngineEvent, EngineEventBus, RateLimitKind};

#[derive(Debug, Clone)]
struct CooldownEntry {
    deadline: Instant,
    until_ms: i64,
    kind: RateLimitKind,
    #[allow(dead_code)]
    premium: bool,
}

/// Shared per-DC and per-peer rate-limit cooldown tracker.
#[derive(Debug, Default)]
pub struct CooldownRegistry {
    dc_cooldowns: Mutex<HashMap<i32, CooldownEntry>>,
    peer_cooldowns: Mutex<HashMap<i64, CooldownEntry>>,
}

impl CooldownRegistry {
    /// Creates an empty cooldown registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a `FLOOD_WAIT_X` or `FLOOD_PREMIUM_WAIT_X` cooldown for `dc_id`,
    /// preserving monotonic maximum deadlines. Returns the Unix ms deadline.
    pub fn record_dc_flood(&self, dc_id: i32, seconds: u32, premium: bool) -> i64 {
        let kind = if premium {
            RateLimitKind::FloodPremiumWait
        } else {
            RateLimitKind::FloodWait
        };
        let mut guard = self
            .dc_cooldowns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        insert_monotonic(&mut guard, dc_id, seconds, kind, premium)
    }

    /// Records a `TAKEOUT_INIT_DELAY_X` cooldown on `dc_id`.
    pub fn record_takeout_delay(&self, dc_id: i32, seconds: u32) -> i64 {
        let mut guard = self
            .dc_cooldowns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        insert_monotonic(
            &mut guard,
            dc_id,
            seconds,
            RateLimitKind::TakeoutInitDelay,
            false,
        )
    }

    /// Records a per-peer `SLOWMODE_WAIT_X` cooldown.
    pub fn record_slowmode(&self, peer_id: i64, seconds: u32) -> i64 {
        let mut guard = self
            .peer_cooldowns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        insert_monotonic(
            &mut guard,
            peer_id,
            seconds,
            RateLimitKind::SlowmodeWait,
            false,
        )
    }

    /// Waits cooperatively until `dc_id` has no active flood cooldown, or returns `Canceled`.
    pub async fn wait_dc_ready(
        &self,
        dc_id: i32,
        task_id: Option<TransferId>,
        cancel: &CancelToken,
        bus: &EngineEventBus,
    ) -> Result<(), EngineError> {
        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let wait_entry = {
                let mut guard = self
                    .dc_cooldowns
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let now = Instant::now();
                match guard.get(&dc_id).cloned() {
                    Some(entry) if entry.deadline > now => Some(entry),
                    Some(_) => {
                        guard.remove(&dc_id);
                        None
                    }
                    None => None,
                }
            };

            let Some(entry) = wait_entry else {
                return Ok(());
            };
            let remaining = entry.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                continue;
            }
            bus.emit(EngineEvent::RateLimitWait {
                task_id,
                dc_id: Some(dc_id),
                peer_id: None,
                wait_seconds: remaining.as_secs().min(u64::from(u32::MAX)) as u32,
                premium: matches!(entry.kind, RateLimitKind::FloodPremiumWait),
                kind: entry.kind,
                until_ms: entry.until_ms,
            });
            tokio::select! {
                () = tokio::time::sleep(remaining) => {}
                () = cancel.cancelled() => return Err(EngineError::Canceled),
            }
        }
    }

    /// Waits cooperatively until `peer_id` has no active slowmode cooldown, or returns `Canceled`.
    pub async fn wait_slowmode_ready(
        &self,
        peer_id: i64,
        task_id: Option<TransferId>,
        cancel: &CancelToken,
        bus: &EngineEventBus,
    ) -> Result<(), EngineError> {
        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let wait_entry = {
                let mut guard = self
                    .peer_cooldowns
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let now = Instant::now();
                match guard.get(&peer_id).cloned() {
                    Some(entry) if entry.deadline > now => Some(entry),
                    Some(_) => {
                        guard.remove(&peer_id);
                        None
                    }
                    None => None,
                }
            };

            let Some(entry) = wait_entry else {
                return Ok(());
            };
            let remaining = entry.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                continue;
            }
            bus.emit(EngineEvent::RateLimitWait {
                task_id,
                dc_id: None,
                peer_id: Some(peer_id),
                wait_seconds: remaining.as_secs().min(u64::from(u32::MAX)) as u32,
                premium: false,
                kind: RateLimitKind::SlowmodeWait,
                until_ms: entry.until_ms,
            });
            tokio::select! {
                () = tokio::time::sleep(remaining) => {}
                () = cancel.cancelled() => return Err(EngineError::Canceled),
            }
        }
    }

    /// Returns the remaining active flood cooldown duration for `dc_id`, if any.
    pub fn dc_cooldown_remaining(&self, dc_id: i32) -> Option<Duration> {
        let mut guard = self
            .dc_cooldowns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        match guard.get(&dc_id) {
            Some(entry) if entry.deadline > now => {
                Some(entry.deadline.saturating_duration_since(now))
            }
            Some(_) => {
                guard.remove(&dc_id);
                None
            }
            None => None,
        }
    }

    /// Returns currently active cooldowns across DCs and peers.
    pub fn active_cooldowns(&self) -> Vec<DcCooldownInfo> {
        let now = Instant::now();
        let mut out = Vec::new();
        {
            let mut guard = self
                .dc_cooldowns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.retain(|&dc_id, entry| {
                if entry.deadline > now {
                    out.push(DcCooldownInfo {
                        dc_id: Some(dc_id),
                        peer_id: None,
                        kind: entry.kind,
                        until_ms: entry.until_ms,
                        remaining_seconds: entry
                            .deadline
                            .saturating_duration_since(now)
                            .as_secs()
                            .max(1),
                    });
                    true
                } else {
                    false
                }
            });
        }
        {
            let mut guard = self
                .peer_cooldowns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.retain(|&peer_id, entry| {
                if entry.deadline > now {
                    out.push(DcCooldownInfo {
                        dc_id: None,
                        peer_id: Some(peer_id),
                        kind: entry.kind,
                        until_ms: entry.until_ms,
                        remaining_seconds: entry
                            .deadline
                            .saturating_duration_since(now)
                            .as_secs()
                            .max(1),
                    });
                    true
                } else {
                    false
                }
            });
        }
        out
    }
}

fn insert_monotonic<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, CooldownEntry>,
    key: K,
    seconds: u32,
    kind: RateLimitKind,
    premium: bool,
) -> i64 {
    let wait_dur = Duration::from_secs(u64::from(seconds.max(1)));
    let now_inst = Instant::now();
    let deadline = now_inst + wait_dur;
    let until_ms = jiff::Timestamp::now().as_millisecond() + i64::from(seconds.max(1)) * 1000;

    match map.get_mut(&key) {
        Some(existing) if existing.deadline >= deadline => existing.until_ms,
        Some(existing) => {
            existing.deadline = deadline;
            existing.until_ms = until_ms;
            existing.kind = kind;
            existing.premium = premium;
            until_ms
        }
        None => {
            map.insert(
                key,
                CooldownEntry {
                    deadline,
                    until_ms,
                    kind,
                    premium,
                },
            );
            until_ms
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cooldown_monotonic_max_deadline_and_cancellation() {
        let reg = CooldownRegistry::new();
        let bus = EngineEventBus::new(16, Duration::from_millis(10));

        let d1 = reg.record_dc_flood(2, 5, false);
        let d2 = reg.record_dc_flood(2, 1, true);
        assert_eq!(d1, d2, "shorter cooldown must not shorten active deadline");

        let d3 = reg.record_dc_flood(2, 10, true);
        assert!(d3 >= d1);

        let sm = reg.record_slowmode(999, 4);
        assert!(sm > 0);
        let active = reg.active_cooldowns();
        assert_eq!(active.len(), 2);

        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            c2.cancel();
        });
        let err = reg
            .wait_dc_ready(2, None, &cancel, &bus)
            .await
            .expect_err("cancel should abort wait");
        assert!(err.is_canceled());
    }
}
