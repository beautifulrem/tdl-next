use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tdl_core::{BIG_FILE_THRESHOLD, TransferId};
use tdl_protocol::{AppConfigHints, LaneLease, MediaPool, MtprotoBackend, ProtocolError};
use tokio::sync::{Notify, OnceCell, OwnedSemaphorePermit, RwLock, Semaphore};

use crate::CancelToken;
use crate::adaptive::AdaptiveConcurrencyController;
use crate::config::EngineConfig;
use crate::error::EngineError;
use crate::events::{DcPoolTelemetry, EngineEventBus};
use crate::rate_limit::CooldownRegistry;
use crate::scheduler::download_common::extract_flood_wait;

/// Dynamic bounded concurrency gate supporting runtime resizing from `appConfig` hints.
#[derive(Debug)]
struct DynamicGate {
    in_flight: std::sync::Mutex<usize>,
    limit: AtomicUsize,
    notify: Notify,
}

impl DynamicGate {
    fn new(limit: usize) -> Self {
        Self {
            in_flight: std::sync::Mutex::new(0),
            limit: AtomicUsize::new(limit.max(1)),
            notify: Notify::new(),
        }
    }

    fn set_limit(&self, limit: usize) {
        let _guard = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.limit.store(limit.max(1), Ordering::Release);
        self.notify.notify_waiters();
    }

    fn current_limit(&self) -> usize {
        self.limit.load(Ordering::Acquire)
    }

    fn wake_if_slot_available(&self) {
        let guard = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *guard < self.limit.load(Ordering::Acquire) {
            self.notify.notify_one();
        }
    }

    async fn acquire(
        self: &Arc<Self>,
        cancel: &CancelToken,
    ) -> Result<DynamicGatePermit, EngineError> {
        let mut has_waited = false;
        loop {
            if cancel.is_cancelled() {
                if has_waited {
                    self.wake_if_slot_available();
                }
                return Err(EngineError::Canceled);
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            let immediately_notified = {
                let mut guard = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let cap = self.limit.load(Ordering::Acquire);
                if *guard < cap {
                    *guard += 1;
                    return Ok(DynamicGatePermit {
                        gate: Arc::clone(self),
                    });
                }
                has_waited = true;
                notified.as_mut().enable()
            };
            if immediately_notified {
                continue;
            }
            tokio::select! {
                () = notified => {}
                () = cancel.cancelled() => {
                    self.wake_if_slot_available();
                    return Err(EngineError::Canceled);
                }
            }
        }
    }
}

#[derive(Debug)]
struct DynamicGatePermit {
    gate: Arc<DynamicGate>,
}

impl Drop for DynamicGatePermit {
    fn drop(&mut self) {
        {
            let mut guard = self
                .gate
                .in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = guard.saturating_sub(1);
        }
        self.gate.notify.notify_one();
    }
}

/// RAII permit holding both the global task slot (`limit`) and the size-classified
/// `appConfig` queue slot (`small_queue` vs `large_queue`).
#[derive(Debug)]
pub struct TaskSlotPermit {
    _global: OwnedSemaphorePermit,
    _queue: DynamicGatePermit,
}

/// Coordinates hierarchical task limits, `appConfig` queue gates, per-DC rate limits,
/// AIMD adaptive worker sizing, and dedicated `MediaPool` lane leases.
pub struct DcPoolCoordinator {
    backend: Arc<dyn MtprotoBackend>,
    media_pool: Arc<dyn MediaPool>,
    global_task_sem: Arc<Semaphore>,
    small_queue_gate: Arc<DynamicGate>,
    large_queue_gate: Arc<DynamicGate>,
    cooldowns: Arc<CooldownRegistry>,
    adaptive: Arc<AdaptiveConcurrencyController>,
    app_hints: RwLock<AppConfigHints>,
    hints_once: OnceCell<()>,
    bus: EngineEventBus,
}

impl std::fmt::Debug for DcPoolCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DcPoolCoordinator")
            .field("small_queue_limit", &self.small_queue_gate.current_limit())
            .field("large_queue_limit", &self.large_queue_gate.current_limit())
            .finish()
    }
}

impl DcPoolCoordinator {
    /// Creates a new coordinator from `config`, `backend`, `media_pool`, and `bus`.
    pub(crate) fn new(
        config: &EngineConfig,
        backend: Arc<dyn MtprotoBackend>,
        media_pool: Arc<dyn MediaPool>,
        bus: EngineEventBus,
    ) -> Self {
        let default_hints = AppConfigHints::default();
        Self {
            backend,
            media_pool,
            global_task_sem: Arc::new(Semaphore::new(config.app.limit.max(1))),
            small_queue_gate: Arc::new(DynamicGate::new(
                default_hints.small_queue_max_active_operations_count,
            )),
            large_queue_gate: Arc::new(DynamicGate::new(
                default_hints.large_queue_max_active_operations_count,
            )),
            cooldowns: Arc::new(CooldownRegistry::new()),
            adaptive: Arc::new(AdaptiveConcurrencyController::new(config.adaptive.clone())),
            app_hints: RwLock::new(default_hints),
            hints_once: OnceCell::new(),
            bus,
        }
    }

    async fn refresh_hints_inner(&self) -> Option<AppConfigHints> {
        let home = self.backend.home_dc();
        if self.cooldowns.is_dc_cooling_down(home) {
            return None;
        }
        let hints = match self.backend.app_config_hints().await {
            Ok(hints) => hints,
            Err(err) => {
                if let Some((dc, seconds, premium)) = extract_flood_wait(&err, home) {
                    self.cooldowns.record_dc_flood(dc, seconds, premium);
                }
                tracing::debug!(error = %err, "failed to refresh appConfig hints; keeping current limits");
                return None;
            }
        };
        self.small_queue_gate
            .set_limit(hints.small_queue_max_active_operations_count);
        self.large_queue_gate
            .set_limit(hints.large_queue_max_active_operations_count);
        *self.app_hints.write().await = hints;
        Some(hints)
    }

    /// Queries Telegram `appConfig` concurrency hints and updates queue gate capacities.
    pub async fn refresh_hints(&self) -> AppConfigHints {
        match self.refresh_hints_inner().await {
            Some(hints) => hints,
            None => *self.app_hints.read().await,
        }
    }

    /// Returns the shared [`CooldownRegistry`].
    pub(crate) fn cooldowns(&self) -> &Arc<CooldownRegistry> {
        &self.cooldowns
    }

    /// Returns the shared [`AdaptiveConcurrencyController`].
    pub fn adaptive(&self) -> &Arc<AdaptiveConcurrencyController> {
        &self.adaptive
    }

    /// Returns the underlying [`MediaPool`].
    pub(crate) fn media_pool(&self) -> &Arc<dyn MediaPool> {
        &self.media_pool
    }

    /// Returns the underlying [`MtprotoBackend`].
    pub(crate) fn backend(&self) -> &Arc<dyn MtprotoBackend> {
        &self.backend
    }

    /// Returns the shared [`EngineEventBus`].
    pub(crate) fn bus(&self) -> &EngineEventBus {
        &self.bus
    }

    pub(crate) async fn ensure_queue_hints(&self, cancel: &CancelToken) -> Result<(), EngineError> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(EngineError::Canceled),
            // Only a successful probe fills the cell. A later task retries
            // after a cooldown without blocking work on other DCs.
            _ = self.hints_once.get_or_try_init(|| async {
                self.refresh_hints_inner().await.map(|_| ()).ok_or(())
            }) => {}
        }

        Ok(())
    }

    /// Acquires a size-classified `appConfig` queue slot and then a global task slot (`limit`),
    /// so saturation of one queue class never holds global slots and starves the other.
    pub async fn acquire_task_slot(
        &self,
        total_bytes: Option<u64>,
        cancel: &CancelToken,
    ) -> Result<TaskSlotPermit, EngineError> {
        self.ensure_queue_hints(cancel).await?;
        let is_large = total_bytes.is_some_and(|sz| sz > BIG_FILE_THRESHOLD);
        let gate = if is_large {
            &self.large_queue_gate
        } else {
            &self.small_queue_gate
        };
        let queue_permit = gate.acquire(cancel).await?;

        let global_fut = Arc::clone(&self.global_task_sem).acquire_owned();
        let global_permit = tokio::select! {
            res = global_fut => res.map_err(|_| EngineError::Canceled)?,
            () = cancel.cancelled() => return Err(EngineError::Canceled),
        };
        Ok(TaskSlotPermit {
            _global: global_permit,
            _queue: queue_permit,
        })
    }

    #[cfg(test)]
    pub(crate) fn small_queue_in_flight(&self) -> usize {
        *self
            .small_queue_gate
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Also guard RPCs to other DCs made during discovery, authorization and CDN fallback.
    pub(crate) async fn run_dc_rpc<F: Future>(
        &self,
        task_id: Option<TransferId>,
        cancel: &CancelToken,
        rpc: F,
    ) -> Result<(F::Output, std::time::Duration), EngineError> {
        let cooldowns = Arc::clone(&self.cooldowns);
        let bus = self.bus.clone();
        let delay = move |dc| cooldowns.dc_delay(dc, task_id, &bus);
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(EngineError::Canceled),
            result = tdl_protocol::with_dc_cooldowns(delay, rpc) => Ok(result),
        }
    }

    /// Waits for any active DC flood cooldown and acquires an isolated [`LaneLease`],
    /// preserving raw [`ProtocolError`]s from `MediaPool::acquire_lane` (such as
    /// `DcFloodWait` from `auth.exportAuthorization` / `auth.importAuthorization`).
    pub(crate) async fn acquire_media_lane_proto(
        &self,
        dc_id: i32,
        task_id: Option<TransferId>,
        cancel: &CancelToken,
    ) -> Result<Result<LaneLease, ProtocolError>, EngineError> {
        self.cooldowns
            .wait_dc_ready(dc_id, task_id, cancel, &self.bus)
            .await?;
        let (res, _) = self
            .run_dc_rpc(task_id, cancel, self.media_pool.acquire_lane(dc_id))
            .await?;
        if res.is_ok() {
            // The target may have cooled down while a foreign authorization was pending.
            self.cooldowns
                .wait_dc_ready(dc_id, task_id, cancel, &self.bus)
                .await?;
        }
        Ok(res)
    }

    /// Returns current queue limits (`(small_limit, large_limit)`).
    pub fn queue_limits(&self) -> (usize, usize) {
        (
            self.small_queue_gate.current_limit(),
            self.large_queue_gate.current_limit(),
        )
    }

    /// Returns live DC pool metrics combined with active rate-limit cooldowns.
    pub(crate) async fn telemetry(&self) -> DcPoolTelemetry {
        let metrics = self.media_pool.pool_metrics().await;
        let hints = *self.app_hints.read().await;
        DcPoolTelemetry {
            total_lanes: metrics.total_lanes,
            total_in_flight: metrics.total_in_flight,
            lanes_per_dc: metrics.lanes_per_dc,
            media_only_dcs: metrics.media_only_dcs,
            active_cooldowns: self.cooldowns.active_cooldowns(),
            app_hints: hints,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dynamic_gate_no_lost_wakeups_under_contention() {
        let gate = Arc::new(DynamicGate::new(2));
        for round in 0..80 {
            let cancel = CancelToken::new();
            let mut set = tokio::task::JoinSet::new();
            for _ in 0..16 {
                let g = Arc::clone(&gate);
                let c = cancel.clone();
                set.spawn(async move {
                    let permit = g.acquire(&c).await.expect("acquire gate");
                    tokio::task::yield_now().await;
                    drop(permit);
                });
            }
            let res = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(joined) = set.join_next().await {
                    joined.expect("worker join");
                }
            })
            .await;
            assert!(res.is_ok(), "round {round} timed out (lost wakeup)");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn dynamic_gate_select_cancel_vs_notify_one_no_lost_wakeup() {
        use std::sync::atomic::AtomicBool;

        let gate = Arc::new(DynamicGate::new(2));
        let never_cancel = CancelToken::new();
        let mut canceled_rounds = 0usize;

        for round in 0..350 {
            let permit_a = gate.acquire(&never_cancel).await.expect("acquire permit_a");
            let permit_b = gate.acquire(&never_cancel).await.expect("acquire permit_b");

            let cancel_c = CancelToken::new();
            let c_entered = Arc::new(AtomicBool::new(false));
            let d_entered = Arc::new(AtomicBool::new(false));

            let task_c = tokio::spawn({
                let g = Arc::clone(&gate);
                let c = cancel_c.clone();
                let entered = Arc::clone(&c_entered);
                async move {
                    entered.store(true, Ordering::Release);
                    let res = g.acquire(&c).await;
                    let was_canceled = res.is_err();
                    drop(res);
                    was_canceled
                }
            });

            while !c_entered.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }

            let task_d = tokio::spawn({
                let g = Arc::clone(&gate);
                let c = never_cancel.clone();
                let entered = Arc::clone(&d_entered);
                async move {
                    entered.store(true, Ordering::Release);
                    g.acquire(&c).await
                }
            });

            while !d_entered.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
            tokio::time::sleep(Duration::from_micros(50)).await;

            // Simultaneously drop permit_a and cancel C while keeping permit_b held.
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let drop_handle = tokio::task::spawn_blocking({
                let b = Arc::clone(&barrier);
                move || {
                    b.wait();
                    drop(permit_a);
                }
            });
            let cancel_handle = tokio::task::spawn_blocking({
                let b = Arc::clone(&barrier);
                let c = cancel_c.clone();
                move || {
                    b.wait();
                    c.cancel();
                }
            });

            drop_handle.await.expect("drop_handle join");
            cancel_handle.await.expect("cancel_handle join");

            let permit_d = tokio::time::timeout(Duration::from_secs(2), task_d)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "round {round}: task D lost wakeup when C canceled simultaneously with notify_one"
                    )
                })
                .expect("task_d join")
                .expect("task_d acquire");

            let was_canceled = task_c.await.expect("task_c join");
            if was_canceled {
                canceled_rounds += 1;
            }
            drop(permit_d);
            drop(permit_b);
        }
        assert!(
            canceled_rounds > 0,
            "test must exercise cancellation vs notify_one race"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dynamic_gate_set_limit_increase_wakes_waiter_without_permit_drop() {
        let gate = Arc::new(DynamicGate::new(1));
        let cancel = CancelToken::new();

        for round in 0..100 {
            gate.set_limit(1);
            let permit_a = gate.acquire(&cancel).await.expect("acquire permit_a");

            let waiter = tokio::spawn({
                let g = Arc::clone(&gate);
                let c = cancel.clone();
                async move { g.acquire(&c).await }
            });

            tokio::time::sleep(Duration::from_micros(50)).await;
            gate.set_limit(2);

            let permit_b = tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .unwrap_or_else(|_| panic!("round {round}: waiter missed set_limit(2) wakeup"))
                .expect("waiter join")
                .expect("waiter acquire");

            drop(permit_b);
            drop(permit_a);
        }
    }

    fn poll_once<F: std::future::Future>(
        mut fut: std::pin::Pin<&mut F>,
    ) -> std::task::Poll<F::Output> {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        fut.as_mut().poll(&mut cx)
    }

    #[tokio::test]
    async fn lane_acquisition_rechecks_a_flood_received_before_the_part_is_sent() {
        struct PendingLane(Notify);

        #[tdl_protocol::async_trait]
        impl tdl_testkit::InMemHooks for PendingLane {
            async fn on_acquire_lane(&self, _: i32) -> Option<Result<LaneLease, ProtocolError>> {
                self.0.notified().await;
                None
            }
        }

        let pending = Arc::new(PendingLane(Notify::new()));
        let backend = Arc::new(tdl_testkit::InMemBackend::with_hooks(1, pending.clone()));
        let pool = DcPoolCoordinator::new(
            &EngineConfig::default(),
            backend.clone(),
            backend,
            EngineEventBus::new(16, Duration::ZERO),
        );
        let mut events = pool.bus().subscribe();
        let cancel = CancelToken::new();
        let mut acquire = Box::pin(pool.acquire_media_lane_proto(2, None, &cancel));
        assert!(poll_once(acquire.as_mut()).is_pending());
        pool.cooldowns().record_dc_flood(2, 60, false);
        pending.0.notify_one();
        assert!(poll_once(acquire.as_mut()).is_pending());
        assert!(matches!(
            events.try_recv(),
            Ok(crate::EngineEvent::RateLimitWait { dc_id: Some(2), .. })
        ));
        cancel.cancel();
        assert!(matches!(
            poll_once(acquire.as_mut()),
            std::task::Poll::Ready(Err(EngineError::Canceled))
        ));
    }

    #[tokio::test]
    async fn canceled_task_releases_slot_while_app_config_is_initializing() {
        let backend = Arc::new(tdl_testkit::InMemBackend::new(0));
        let mut config = EngineConfig::default();
        config.app.limit = 1;
        let pool = DcPoolCoordinator::new(
            &config,
            backend.clone(),
            backend,
            EngineEventBus::new(16, Duration::ZERO),
        );
        let initializer = pool.hints_once.get_or_init(std::future::pending);
        tokio::pin!(initializer);
        assert!(poll_once(initializer.as_mut()).is_pending());

        let cancel = CancelToken::new();
        let waiter = pool.acquire_task_slot(Some(1024), &cancel);
        tokio::pin!(waiter);
        assert!(poll_once(waiter.as_mut()).is_pending());
        assert_eq!(pool.global_task_sem.available_permits(), 1);

        cancel.cancel();
        assert!(matches!(
            poll_once(waiter.as_mut()),
            std::task::Poll::Ready(Err(EngineError::Canceled))
        ));
        assert_eq!(pool.global_task_sem.available_permits(), 1);
    }

    #[tokio::test]
    async fn large_queue_saturation_does_not_starve_small_tasks() {
        let backend = Arc::new(tdl_testkit::InMemBackend::new(0));
        let mut config = EngineConfig::default();
        config.app.limit = 2;
        let pool = DcPoolCoordinator::new(
            &config,
            backend.clone(),
            backend,
            EngineEventBus::new(16, Duration::ZERO),
        );
        pool.large_queue_gate.set_limit(1);
        pool.small_queue_gate.set_limit(2);
        let _ = pool.hints_once.set(());

        let cancel = CancelToken::new();
        // First large task takes the sole large-queue slot and 1 of 2 global slots.
        let large1 = pool
            .acquire_task_slot(Some(BIG_FILE_THRESHOLD + 1), &cancel)
            .await
            .expect("large1");

        // Second large task blocks on large_queue_gate without consuming the remaining global slot.
        let large2 = pool.acquire_task_slot(Some(BIG_FILE_THRESHOLD + 1), &cancel);
        tokio::pin!(large2);
        assert!(poll_once(large2.as_mut()).is_pending());

        // Small task must acquire immediately without being starved by blocked large2.
        let small = tokio::time::timeout(
            Duration::from_secs(1),
            pool.acquire_task_slot(Some(1024), &cancel),
        )
        .await
        .expect("small task must not starve")
        .expect("small acquire");

        drop((small, large1));
    }
}
