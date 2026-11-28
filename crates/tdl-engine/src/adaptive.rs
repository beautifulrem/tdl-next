use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use crate::config::AdaptiveConfig;

#[derive(Debug, Clone)]
struct DcAimdState {
    cwnd: usize,
    streak: u32,
    ewma_rtt_ms: Option<u64>,
    min_rtt_ms: Option<u64>,
}

/// Per-DC AIMD concurrency controller scaling between `[min_workers, min(max_workers, cap)]`
/// using RTT spikes, healthy chunk streaks, and flood/error feedback.
#[derive(Debug)]
pub struct AdaptiveConcurrencyController {
    cfg: AdaptiveConfig,
    states: Mutex<HashMap<i32, DcAimdState>>,
}

impl AdaptiveConcurrencyController {
    /// Creates a new AIMD controller.
    pub fn new(cfg: AdaptiveConfig) -> Self {
        Self {
            cfg,
            states: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the current target worker count for `dc_id`, clamped to `[1, min(max_workers, cap)]`.
    pub fn target_workers(&self, dc_id: i32, cap: usize) -> usize {
        let effective_cap = cap.min(self.cfg.max_workers).max(1);
        let effective_min = self.cfg.min_workers.max(1).min(effective_cap);
        if !self.cfg.enabled {
            return effective_cap;
        }
        let mut guard = self
            .states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = guard.entry(dc_id).or_insert_with(|| DcAimdState {
            cwnd: effective_cap.min(effective_min.max(2)),
            streak: 0,
            ewma_rtt_ms: None,
            min_rtt_ms: None,
        });
        state.cwnd.clamp(effective_min, effective_cap)
    }

    /// Feeds a successful chunk RTT and byte count into the AIMD loop for `dc_id`.
    pub fn on_chunk_success(&self, dc_id: i32, rtt: Duration, _bytes: usize) {
        if !self.cfg.enabled {
            return;
        }
        let rtt_ms = (rtt.as_millis() as u64).max(1);
        let max_w = self.cfg.max_workers.max(1);
        let min_w = self.cfg.min_workers.max(1).min(max_w);

        let mut guard = self
            .states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = guard.entry(dc_id).or_insert_with(|| DcAimdState {
            cwnd: max_w.min(min_w.max(2)),
            streak: 0,
            ewma_rtt_ms: Some(rtt_ms),
            min_rtt_ms: Some(rtt_ms),
        });

        let ewma = match state.ewma_rtt_ms {
            Some(prev) => (prev * 3 + rtt_ms) / 4,
            None => rtt_ms,
        };
        let min_rtt = match state.min_rtt_ms {
            Some(prev) => prev.min(rtt_ms),
            None => rtt_ms,
        };
        state.ewma_rtt_ms = Some(ewma);
        state.min_rtt_ms = Some(min_rtt);

        // Multiplicative decrease if EWMA RTT exceeds spike threshold (default 2.5x min_rtt)
        // when min_rtt is meaningful (>= 4ms) so sub-ms loopback jitter doesn't cause false drops.
        let den = self.cfg.rtt_spike_factor_den.max(1);
        let num = self.cfg.rtt_spike_factor_num.max(den);
        if min_rtt >= 4 && ewma.saturating_mul(den) > min_rtt.saturating_mul(num) {
            state.cwnd = (state.cwnd / 2).max(min_w);
            state.streak = 0;
            return;
        }

        state.streak = state.streak.saturating_add(1);
        if state.streak >= self.cfg.increase_streak.max(1) {
            state.cwnd = (state.cwnd + 1).min(max_w);
            state.streak = 0;
        }
    }

    /// Applies multiplicative decrease on rate limits (`FLOOD_WAIT`) or transient errors.
    pub fn on_rate_limit_or_error(&self, dc_id: i32, _is_flood: bool) {
        if !self.cfg.enabled {
            return;
        }
        let max_w = self.cfg.max_workers.max(1);
        let min_w = self.cfg.min_workers.max(1).min(max_w);
        let mut guard = self
            .states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = guard.entry(dc_id).or_insert_with(|| DcAimdState {
            cwnd: min_w,
            streak: 0,
            ewma_rtt_ms: None,
            min_rtt_ms: None,
        });
        state.cwnd = (state.cwnd / 2).max(min_w);
        state.streak = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aimd_scales_up_on_streak_and_down_on_flood_or_rtt_spike() {
        let cfg = AdaptiveConfig {
            enabled: true,
            min_workers: 1,
            max_workers: 8,
            rtt_spike_factor_num: 5,
            rtt_spike_factor_den: 2,
            increase_streak: 4,
        };
        let ctrl = AdaptiveConcurrencyController::new(cfg);
        assert_eq!(ctrl.target_workers(1, 8), 2);

        // 8 healthy chunks -> +2 workers (2 -> 4)
        for _ in 0..8 {
            ctrl.on_chunk_success(1, Duration::from_millis(10), 524_288);
        }
        assert_eq!(ctrl.target_workers(1, 8), 4);

        // Flood -> multiplicative decrease (4 -> 2)
        ctrl.on_rate_limit_or_error(1, true);
        assert_eq!(ctrl.target_workers(1, 8), 2);

        // Scale up again to 4, then induce sustained RTT spike -> drops to 2.
        for _ in 0..8 {
            ctrl.on_chunk_success(1, Duration::from_millis(10), 524_288);
        }
        assert_eq!(ctrl.target_workers(1, 8), 4);
        for _ in 0..5 {
            ctrl.on_chunk_success(1, Duration::from_millis(100), 524_288);
        }
        assert!(ctrl.target_workers(1, 8) < 4);
        assert!(ctrl.target_workers(1, 8) >= 1);

        // Clamped to cap
        assert_eq!(ctrl.target_workers(1, 1), 1);
    }
}
