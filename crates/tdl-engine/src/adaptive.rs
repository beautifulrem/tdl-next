use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use crate::config::AdaptiveConfig;

#[derive(Debug, Clone)]
struct DcAimdState {
    cwnd: usize,
    streak: u32,
    ewma_rtt_q8: Option<u64>,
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
            ewma_rtt_q8: None,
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
        let rtt_q8 = rtt_ms.saturating_mul(256);
        let max_w = self.cfg.max_workers.max(1);
        let min_w = self.cfg.min_workers.max(1).min(max_w);

        let mut guard = self
            .states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = guard.entry(dc_id).or_insert_with(|| DcAimdState {
            cwnd: max_w.min(min_w.max(2)),
            streak: 0,
            ewma_rtt_q8: Some(rtt_q8),
            min_rtt_ms: Some(rtt_ms),
        });

        let prev_min = state.min_rtt_ms;
        let min_rtt = match prev_min {
            Some(prev) => prev.min(rtt_ms),
            None => rtt_ms,
        };
        let ewma_q8 = match (state.ewma_rtt_q8, prev_min) {
            (Some(_), Some(prev)) if rtt_ms < prev => rtt_q8,
            (Some(prev_q8), _) => (prev_q8.saturating_mul(3).saturating_add(rtt_q8)) / 4,
            (None, _) => rtt_q8,
        };
        state.ewma_rtt_q8 = Some(ewma_q8);
        state.min_rtt_ms = Some(min_rtt);

        // Multiplicative decrease if both the current sample and Q8 fixed-point EWMA RTT
        // exceed the spike threshold (default 2.5x baseline_rtt, floored at 4ms so sub-4ms
        // loopback jitter does not cause false drops while severe spikes on sub-4ms baselines
        // still trigger congestion backoff).
        let den = self.cfg.rtt_spike_factor_den.max(1);
        let num = self.cfg.rtt_spike_factor_num.max(den);
        let baseline_rtt = min_rtt.max(4);
        let baseline_q8 = baseline_rtt.saturating_mul(256);
        if rtt_ms.saturating_mul(den) > baseline_rtt.saturating_mul(num)
            && ewma_q8.saturating_mul(den) > baseline_q8.saturating_mul(num)
        {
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
            ewma_rtt_q8: None,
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

    #[test]
    fn first_feedback_on_an_unseen_dc_starts_from_two_workers_or_the_minimum() {
        let cfg = AdaptiveConfig {
            enabled: true,
            min_workers: 1,
            max_workers: 8,
            rtt_spike_factor_num: 5,
            rtt_spike_factor_den: 2,
            increase_streak: 1,
        };
        let ctrl = AdaptiveConcurrencyController::new(cfg.clone());
        // A first chunk on an unseen DC grows the two-worker start by one.
        ctrl.on_chunk_success(1, Duration::from_millis(10), 524_288);
        assert_eq!(ctrl.target_workers(1, 8), 3);
        // Its RTT becomes the baseline: a 2x slower chunk is no spike.
        ctrl.on_chunk_success(1, Duration::from_millis(20), 524_288);
        assert_eq!(ctrl.target_workers(1, 8), 4);
        // A first flood on an unseen DC leaves it at the minimum.
        ctrl.on_rate_limit_or_error(2, true);
        assert_eq!(ctrl.target_workers(2, 8), 1);

        let ctrl = AdaptiveConcurrencyController::new(AdaptiveConfig {
            min_workers: 3,
            ..cfg
        });
        ctrl.on_rate_limit_or_error(3, false);
        assert_eq!(ctrl.target_workers(3, 8), 3);
        ctrl.on_chunk_success(4, Duration::from_millis(10), 524_288);
        assert_eq!(ctrl.target_workers(4, 8), 4);
    }

    #[test]
    fn fast_chunk_after_slow_initial_probe_does_not_shrink_cwnd() {
        let cfg = AdaptiveConfig {
            enabled: true,
            min_workers: 1,
            max_workers: 4,
            rtt_spike_factor_num: 5,
            rtt_spike_factor_den: 2,
            increase_streak: 8,
        };
        let ctrl = AdaptiveConcurrencyController::new(cfg);
        assert_eq!(ctrl.target_workers(2, 4), 2);

        // Initial probe hits a 150ms stall, then subsequent chunks complete fast (>= 4ms).
        ctrl.on_chunk_success(2, Duration::from_millis(150), 524_288);
        assert_eq!(ctrl.target_workers(2, 4), 2);

        ctrl.on_chunk_success(2, Duration::from_millis(5), 524_288);
        assert_eq!(
            ctrl.target_workers(2, 4),
            2,
            "latency improvement from 150ms to 5ms must not shrink cwnd"
        );

        ctrl.on_chunk_success(2, Duration::from_millis(10), 524_288);
        assert_eq!(
            ctrl.target_workers(2, 4),
            2,
            "stale 150ms probe EWMA must not cause false spike drop on 10ms chunk"
        );

        // Sustained genuine RTT spikes against steady 5ms min_rtt must still back off.
        for _ in 0..3 {
            ctrl.on_chunk_success(2, Duration::from_millis(100), 524_288);
        }
        assert_eq!(ctrl.target_workers(2, 4), 1);

        // Healthy recovery chunks must accumulate streak and scale back up.
        for _ in 0..8 {
            ctrl.on_chunk_success(2, Duration::from_millis(5), 524_288);
        }
        assert_eq!(ctrl.target_workers(2, 4), 2);
    }

    #[test]
    fn sub_4ms_min_rtt_allows_spike_backoff_and_ignores_loopback_jitter() {
        let cfg = AdaptiveConfig {
            enabled: true,
            min_workers: 1,
            max_workers: 12,
            rtt_spike_factor_num: 5,
            rtt_spike_factor_den: 2,
            increase_streak: 4,
        };
        let ctrl = AdaptiveConcurrencyController::new(cfg);

        // Ramp workers up using sub-4ms loopback jitter (0ms..=3ms) -> must not falsely back off.
        for i in 0..28u64 {
            ctrl.on_chunk_success(3, Duration::from_millis(i % 4), 524_288);
        }
        let ramped = ctrl.target_workers(3, 12);
        assert_eq!(ramped, 9, "expected steady sub-4ms ramp-up to 9 workers");

        // Feed sustained 1000ms RTT spikes against min_rtt == 1ms (or 2ms) -> must back off.
        for _ in 0..5 {
            ctrl.on_chunk_success(3, Duration::from_millis(1000), 524_288);
        }
        let after_spike = ctrl.target_workers(3, 12);
        assert!(
            after_spike < ramped,
            "expected backoff from {ramped} after sustained 1000ms spikes, got {after_spike}"
        );

        // Dedicated min_rtt == 2ms ramp + 1000ms spikes check
        for _ in 0..28 {
            ctrl.on_chunk_success(4, Duration::from_millis(2), 524_288);
        }
        let ramped_2ms = ctrl.target_workers(4, 12);
        assert_eq!(ramped_2ms, 9);
        for _ in 0..5 {
            ctrl.on_chunk_success(4, Duration::from_millis(1000), 524_288);
        }
        assert!(ctrl.target_workers(4, 12) < ramped_2ms);
    }

    #[test]
    fn q8_ewma_catches_gradual_2_75x_congestion_without_false_drop_at_exact_2_5x() {
        let cfg = AdaptiveConfig {
            enabled: true,
            min_workers: 1,
            max_workers: 8,
            rtt_spike_factor_num: 5,
            rtt_spike_factor_den: 2,
            increase_streak: 4,
        };
        let ctrl = AdaptiveConcurrencyController::new(cfg);
        for _ in 0..16 {
            ctrl.on_chunk_success(5, Duration::from_millis(4), 524_288);
        }
        let before = ctrl.target_workers(5, 8);
        assert_eq!(before, 6);

        // Exact 2.5x boundary (10ms vs 4ms min_rtt) is not strictly > 2.5x, so no drop.
        for _ in 0..16 {
            ctrl.on_chunk_success(5, Duration::from_millis(10), 524_288);
        }
        assert_eq!(ctrl.target_workers(5, 8), 8);

        // Sustained 2.75x congestion (11ms vs 4ms min_rtt) must converge above 10.0ms and back off.
        for _ in 0..20 {
            ctrl.on_chunk_success(5, Duration::from_millis(11), 524_288);
        }
        assert!(
            ctrl.target_workers(5, 8) < 8,
            "expected Q8 EWMA to trigger backoff on sustained 2.75x RTT increase"
        );
    }
}
