use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tdl_core::TransferId;
use tdl_protocol::{PeerIdKind, PeerRefData, ProtocolError};

use crate::CancelToken;
use crate::error::EngineError;
use crate::events::{DcCooldownInfo, EngineEvent, EngineEventBus, RateLimitKind};

/// Extracts `(flood_dc, seconds, premium)` from either `DcFloodWait` or `FloodWait`.
pub(crate) fn extract_flood_wait(err: &ProtocolError, default_dc: i32) -> Option<(i32, u32, bool)> {
    match *err {
        ProtocolError::DcFloodWait {
            dc_id,
            seconds,
            premium,
        } => Some((dc_id, seconds, premium)),
        ProtocolError::FloodWait { seconds, premium } => Some((default_dc, seconds, premium)),
        _ => None,
    }
}

fn remaining_seconds(duration: Duration) -> u64 {
    duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_nanos() != 0))
}

#[derive(Debug, Clone)]
struct CooldownEntry {
    deadline: Instant,
    until_ms: i64,
    kind: RateLimitKind,
}

/// Shared per-DC and per-peer rate-limit cooldown tracker.
#[derive(Debug, Default)]
pub(crate) struct CooldownRegistry {
    dc_cooldowns: Mutex<HashMap<i32, CooldownEntry>>,
    peer_cooldowns: Mutex<HashMap<(PeerIdKind, i64), CooldownEntry>>,
}

impl CooldownRegistry {
    /// Creates an empty cooldown registry.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Records a `FLOOD_WAIT_X` or `FLOOD_PREMIUM_WAIT_X` cooldown for `dc_id`,
    /// preserving monotonic maximum deadlines. Returns the Unix ms deadline.
    pub(crate) fn record_dc_flood(&self, dc_id: i32, seconds: u32, premium: bool) -> i64 {
        let kind = if premium {
            RateLimitKind::FloodPremiumWait
        } else {
            RateLimitKind::FloodWait
        };
        let mut guard = self
            .dc_cooldowns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        insert_monotonic(&mut guard, dc_id, seconds, kind)
    }

    /// Optional probes can defer work without waiting for the DC.
    pub(crate) fn is_dc_cooling_down(&self, dc_id: i32) -> bool {
        self.dc_cooldowns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&dc_id)
            .is_some_and(|entry| entry.deadline > Instant::now())
    }

    /// Records a per-peer `SLOWMODE_WAIT_X` cooldown.
    pub(crate) fn record_slowmode(&self, peer: &PeerRefData, seconds: u32) -> i64 {
        let mut guard = self
            .peer_cooldowns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        insert_monotonic(
            &mut guard,
            (peer.kind, peer.id),
            seconds,
            RateLimitKind::SlowmodeWait,
        )
    }

    fn next_delay<K: Eq + Hash>(
        map: &Mutex<HashMap<K, CooldownEntry>>,
        key: K,
        bus: &EngineEventBus,
        make_event: impl FnOnce(&CooldownEntry, u32) -> EngineEvent,
    ) -> Option<Duration> {
        let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.get(&key)?.clone();
        let remaining = entry.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            guard.remove(&key);
            return None;
        }
        drop(guard);
        let wait_seconds = remaining_seconds(remaining).min(u64::from(u32::MAX)) as u32;
        bus.emit(make_event(&entry, wait_seconds));
        Some(remaining)
    }

    async fn wait_cooldown_ready(
        cancel: &CancelToken,
        next_delay: impl Fn() -> Option<Duration>,
    ) -> Result<bool, EngineError> {
        let mut waited = false;
        loop {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let Some(remaining) = next_delay() else {
                return Ok(waited);
            };
            waited = true;
            tokio::select! {
                () = tokio::time::sleep(remaining) => {}
                () = cancel.cancelled() => return Err(EngineError::Canceled),
            }
        }
    }

    /// Waits cooperatively until `dc_id` has no active flood cooldown, or returns `Canceled`.
    pub(crate) async fn wait_dc_ready(
        &self,
        dc_id: i32,
        task_id: Option<TransferId>,
        cancel: &CancelToken,
        bus: &EngineEventBus,
    ) -> Result<(), EngineError> {
        Self::wait_cooldown_ready(cancel, || self.dc_delay(dc_id, task_id, bus))
            .await
            .map(|_| ())
    }

    pub(crate) fn dc_delay(
        &self,
        dc_id: i32,
        task_id: Option<TransferId>,
        bus: &EngineEventBus,
    ) -> Option<Duration> {
        Self::next_delay(&self.dc_cooldowns, dc_id, bus, |entry, wait_seconds| {
            EngineEvent::RateLimitWait {
                task_id,
                dc_id: Some(dc_id),
                peer_id: None,
                wait_seconds,
                premium: matches!(entry.kind, RateLimitKind::FloodPremiumWait),
                kind: entry.kind,
                until_ms: entry.until_ms,
            }
        })
    }

    /// Waits for this peer's cooldown, independent of its current access hash.
    /// Returns true if the caller slept and must recheck its DC before sending.
    pub(crate) async fn wait_slowmode_ready(
        &self,
        peer: &PeerRefData,
        task_id: Option<TransferId>,
        cancel: &CancelToken,
        bus: &EngineEventBus,
    ) -> Result<bool, EngineError> {
        Self::wait_cooldown_ready(cancel, || {
            Self::next_delay(
                &self.peer_cooldowns,
                (peer.kind, peer.id),
                bus,
                |entry, wait_seconds| EngineEvent::RateLimitWait {
                    task_id,
                    dc_id: None,
                    peer_id: Some(peer.id),
                    wait_seconds,
                    premium: false,
                    kind: RateLimitKind::SlowmodeWait,
                    until_ms: entry.until_ms,
                },
            )
        })
        .await
    }

    /// Returns currently active cooldowns across DCs and peers.
    pub(crate) fn active_cooldowns(&self) -> Vec<DcCooldownInfo> {
        let now = Instant::now();
        let mut out = Vec::new();
        collect_active_cooldowns(&self.dc_cooldowns, now, &mut out, |dc_id| {
            (Some(dc_id), None)
        });
        collect_active_cooldowns(&self.peer_cooldowns, now, &mut out, |(_, peer_id)| {
            (None, Some(peer_id))
        });
        out
    }
}

fn collect_active_cooldowns<K: Copy>(
    map: &Mutex<HashMap<K, CooldownEntry>>,
    now: Instant,
    out: &mut Vec<DcCooldownInfo>,
    split_key: impl Fn(K) -> (Option<i32>, Option<i64>),
) {
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|&key, entry| {
        if entry.deadline > now {
            let (dc_id, peer_id) = split_key(key);
            out.push(DcCooldownInfo {
                dc_id,
                peer_id,
                kind: entry.kind,
                until_ms: entry.until_ms,
                remaining_seconds: remaining_seconds(entry.deadline.saturating_duration_since(now)),
            });
            true
        } else {
            false
        }
    });
}

/// Upper bound (1 year) on a single server-supplied cooldown so `Instant` arithmetic
/// and Tokio's timer wheel cannot overflow or panic on malformed `u32::MAX` waits.
const MAX_COOLDOWN_SECONDS: u32 = 365 * 86_400;

/// Clamps a server-supplied wait duration to `[1s, MAX_COOLDOWN_SECONDS]`.
pub(crate) fn clamp_cooldown_secs(seconds: u32) -> u32 {
    seconds.clamp(1, MAX_COOLDOWN_SECONDS)
}

/// Computes the Unix-ms deadline corresponding to waiting `seconds` from now without overflow.
pub(crate) fn cooldown_until_unix_ms(seconds: u32) -> i64 {
    let wait_secs = i64::from(clamp_cooldown_secs(seconds));
    tdl_core::now_unix_ms().saturating_add(wait_secs.saturating_mul(1_000))
}

fn insert_monotonic<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, CooldownEntry>,
    key: K,
    seconds: u32,
    kind: RateLimitKind,
) -> i64 {
    let clamped_secs = clamp_cooldown_secs(seconds);
    let wait_dur = Duration::from_secs(u64::from(clamped_secs));
    let now_inst = Instant::now();
    if map.len() > 64 {
        map.retain(|_, entry| entry.deadline > now_inst);
    }
    let deadline = now_inst
        .checked_add(wait_dur)
        .unwrap_or_else(|| now_inst + Duration::from_secs(86_400));
    let until_ms = cooldown_until_unix_ms(clamped_secs);

    match map.get_mut(&key) {
        Some(existing) if existing.deadline >= deadline => existing.until_ms,
        Some(existing) => {
            existing.deadline = deadline;
            existing.until_ms = until_ms;
            existing.kind = kind;
            until_ms
        }
        None => {
            map.insert(
                key,
                CooldownEntry {
                    deadline,
                    until_ms,
                    kind,
                },
            );
            until_ms
        }
    }
}

/// Charges one flood wait against a retry budget and reports whether the budget is spent.
///
/// Only `FLOOD_WAIT_X` is charged. `FLOOD_PREMIUM_WAIT_X` is Telegram's transfer-speed
/// throttle for accounts without Premium, and the API docs require clients to repeat the
/// query after X seconds, so callers wait it out (for at least one second, see
/// [`CooldownRegistry::record_dc_flood`]) and retry until the request succeeds or is canceled.
pub(crate) fn flood_retry_budget_exhausted(attempts: &mut u32, max: u32, premium: bool) -> bool {
    if premium {
        return false;
    }
    if *attempts >= max {
        return true;
    }
    *attempts += 1;
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaining_cooldowns_count_partial_seconds() {
        let now = Instant::now();
        for (millis, expected) in [(1, 1), (1000, 1), (1001, 2), (4999, 5), (5000, 5)] {
            let entry = CooldownEntry {
                deadline: now + Duration::from_millis(millis),
                until_ms: millis as i64,
                kind: RateLimitKind::SlowmodeWait,
            };
            let map = Mutex::new(HashMap::from([(7201, entry)]));
            let mut active = Vec::new();
            collect_active_cooldowns(&map, now, &mut active, |id| (None, Some(id)));
            assert_eq!(active[0].remaining_seconds, expected);
        }
    }

    #[test]
    fn premium_flood_waits_never_spend_the_retry_budget() {
        let mut attempts = 0;
        for _ in 0..1_000 {
            assert!(!flood_retry_budget_exhausted(&mut attempts, 3, true));
        }
        assert_eq!(attempts, 0);

        for _ in 0..3 {
            assert!(!flood_retry_budget_exhausted(&mut attempts, 3, false));
        }
        assert!(flood_retry_budget_exhausted(&mut attempts, 3, false));

        let mut exhausted = u32::MAX;
        assert!(flood_retry_budget_exhausted(
            &mut exhausted,
            u32::MAX,
            false
        ));
        assert!(!flood_retry_budget_exhausted(
            &mut exhausted,
            u32::MAX,
            true
        ));

        let mut mixed = 0;
        for premium in [false, true, false, true, true, false] {
            assert!(!flood_retry_budget_exhausted(&mut mixed, 3, premium));
        }
        assert!(flood_retry_budget_exhausted(&mut mixed, 3, false));
    }

    #[test]
    fn premium_flood_wait_cooldown_lasts_at_least_one_second() {
        let reg = CooldownRegistry::new();
        let before = tdl_core::now_unix_ms();
        let until = reg.record_dc_flood(4, 0, true);
        assert!(
            until - before >= 1_000,
            "FLOOD_PREMIUM_WAIT_0 must not busy-loop"
        );
    }

    #[tokio::test]
    async fn cooldown_monotonic_max_deadline_and_cancellation() {
        let reg = CooldownRegistry::new();
        let bus = EngineEventBus::new(16, Duration::from_millis(10));

        let d1 = reg.record_dc_flood(2, 5, false);
        let d2 = reg.record_dc_flood(2, 1, true);
        assert_eq!(d1, d2, "shorter cooldown must not shorten active deadline");

        let d3 = reg.record_dc_flood(2, 10, true);
        assert!(d3 >= d1);

        let mut peer = PeerRefData {
            kind: PeerIdKind::Channel,
            id: 999,
            access_hash: Some(10),
        };
        let sm = reg.record_slowmode(&peer, 4);
        assert!(sm > 0);
        peer.access_hash = Some(20);
        assert_eq!(reg.record_slowmode(&peer, 1), sm);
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

    #[test]
    fn huge_cooldown_seconds_clamps_without_overflow() {
        let reg = CooldownRegistry::new();
        let until = reg.record_dc_flood(3, u32::MAX, false);
        assert!(until > tdl_core::now_unix_ms());
        let active = reg.active_cooldowns();
        assert_eq!(active.len(), 1);
        assert!(active[0].remaining_seconds <= u64::from(MAX_COOLDOWN_SECONDS));
        assert_eq!(clamp_cooldown_secs(0), 1);
        assert_eq!(clamp_cooldown_secs(u32::MAX), MAX_COOLDOWN_SECONDS);
    }
}
