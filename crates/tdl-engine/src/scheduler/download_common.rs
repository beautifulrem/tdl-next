use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tdl_core::{
    Namespace, OriginRef, TakeoutSessionId, TransferId, TransferKind, TransferState, TransferTask,
};
use tdl_protocol::{CdnRedirectInfo, DownloadChunk, FileLocation, MediaSummary, ProtocolError};
use tokio::sync::{Mutex, RwLock};

use super::TransferKernel;
use super::resume::now_unix_ms;
use crate::CancelToken;
use crate::error::EngineError;
use crate::events::{EngineEvent, RateLimitKind, TaskProgressSnapshot};
use crate::pool::DcPoolCoordinator;
use crate::rate_limit::{clamp_cooldown_secs, flood_retry_budget_exhausted};

/// Parameters for a single download chunk fetch (CDN or master DC).
struct ChunkFetchParams<'a> {
    task_id: Option<TransferId>,
    location: &'a FileLocation,
    cdn_redirect: Option<&'a CdnRedirectInfo>,
    offset: u64,
    limit: i32,
    precise: bool,
    force_master: bool,
    takeout_id: Option<TakeoutSessionId>,
}

/// Shared mutable DC location, CDN redirect, and single-flight file-reference refresh state
/// used by parallel downloads, unknown-size streaming downloads, and HTTP serve readers.
#[derive(Debug)]
pub(crate) struct ChunkEndpointState {
    pub(crate) location: RwLock<FileLocation>,
    pub(crate) cdn_redirect: RwLock<Option<CdnRedirectInfo>>,
    refresh_lock: Mutex<()>,
    pub(crate) refresh_epoch: AtomicU64,
}

impl ChunkEndpointState {
    pub(crate) fn new(location: FileLocation) -> Self {
        Self {
            location: RwLock::new(location),
            cdn_redirect: RwLock::new(None),
            refresh_lock: Mutex::new(()),
            refresh_epoch: AtomicU64::new(0),
        }
    }

    pub(crate) async fn effective_dc(&self) -> i32 {
        let master_dc = self.location.read().await.dc_id();
        self.cdn_redirect
            .read()
            .await
            .as_ref()
            .map_or(master_dc, |r| r.dc_id)
    }

    pub(crate) async fn lock_refresh(
        &self,
        cancel: &CancelToken,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, EngineError> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(EngineError::Canceled),
            guard = self.refresh_lock.lock() => Ok(guard),
        }
    }

    /// Replaces `location`, clears any cached CDN redirect, and advances `refresh_epoch`.
    pub(crate) async fn apply_refreshed_location(&self, new_loc: FileLocation) {
        *self.location.write().await = new_loc;
        *self.cdn_redirect.write().await = None;
        self.refresh_epoch.fetch_add(1, Ordering::Release);
    }

    /// Commits a CDN redirect if `refresh_epoch` still matches `attempt_epoch` so stale workers
    /// cannot reinstate an expired CDN redirect after a file-reference refresh.
    async fn set_cdn_redirect(
        &self,
        attempt_epoch: u64,
        redirect: CdnRedirectInfo,
        overwrite: bool,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let _rl = self.lock_refresh(cancel).await?;
        if self.refresh_epoch.load(Ordering::Acquire) != attempt_epoch {
            return Ok(());
        }
        let mut guard = self.cdn_redirect.write().await;
        if overwrite || guard.is_none() {
            *guard = Some(redirect);
        }
        Ok(())
    }

    /// Updates `location`'s DC on `FILE_MIGRATE` and clears any stale CDN redirect if
    /// `refresh_epoch` still matches `attempt_epoch`. Returns `true` when applied.
    async fn apply_file_migrate(
        &self,
        attempt_epoch: u64,
        target_dc: i32,
        cancel: &CancelToken,
    ) -> Result<bool, EngineError> {
        let _rl = self.lock_refresh(cancel).await?;
        if self.refresh_epoch.load(Ordering::Acquire) != attempt_epoch {
            return Ok(false);
        }
        let mut loc = self.location.write().await;
        *loc = loc.with_dc_id(target_dc);
        *self.cdn_redirect.write().await = None;
        Ok(true)
    }
}

/// Coordinates for a single chunk request passed to [`fetch_chunk_resilient`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChunkRequest {
    pub(crate) offset: u64,
    pub(crate) limit: i32,
    pub(crate) precise: bool,
    pub(crate) force_master: bool,
}

/// Retry/migration budgets carried across caller-handled events (such as `FILE_MIGRATE`
/// persistence or `FILE_REFERENCE_EXPIRED` refreshes) for one logical chunk.
#[derive(Debug, Default)]
pub(crate) struct ChunkRetryCounters {
    pub(crate) retries: u32,
    pub(crate) flood_retries: u32,
    pub(crate) slowmode_retries: u32,
    pub(crate) migrates: u32,
    pub(crate) cdn_redirects: u32,
}

/// Retry and protocol-handling policy for [`fetch_chunk_resilient`].
pub(crate) struct ChunkRetryPolicy<'a> {
    pub(crate) takeout_id: Option<TakeoutSessionId>,
    pub(crate) max_retries: u32,
    pub(crate) max_flood_retries: u32,
    pub(crate) overwrite_cdn: bool,
    pub(crate) notify_migrate: bool,
    pub(crate) probe_settled: Option<&'a AtomicBool>,
}

/// Outcome of one resilient chunk fetch attempt; transient/flood/CDN/slowmode errors are
/// handled internally, while file-reference refresh (and optional migrate persistence) is
/// returned to the caller.
pub(crate) enum FetchAttempt {
    Chunk {
        chunk: DownloadChunk,
        used_cdn: bool,
    },
    FileMigrated,
    FileReferenceExpired {
        attempt_epoch: u64,
    },
}

/// Flood-wait handler mode for [`fetch_chunk_resilient`].
pub(crate) enum FloodHandler<'a> {
    Kernel {
        kernel: &'a TransferKernel,
        task_id: TransferId,
        target: FloodStateTarget<'a>,
    },
    Serve,
}

impl FloodHandler<'_> {
    fn task_id(&self) -> Option<TransferId> {
        match self {
            Self::Kernel { task_id, .. } => Some(*task_id),
            Self::Serve => None,
        }
    }

    fn record_adaptive(&self) -> bool {
        matches!(self, Self::Kernel { .. })
    }

    pub(super) async fn handle_flood(
        &mut self,
        pool: &DcPoolCoordinator,
        attempts: &mut u32,
        max_retries: u32,
        (flood_dc, seconds, premium): (i32, u32, bool),
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        // The server's deadline applies to other tasks even if this request
        // has no retries left.
        let until_ms = pool.cooldowns().record_dc_flood(flood_dc, seconds, premium);
        if self.record_adaptive() {
            pool.adaptive().on_rate_limit_or_error(flood_dc);
        }
        if flood_retry_budget_exhausted(attempts, max_retries, premium) {
            return Err(EngineError::RateLimited { seconds, premium });
        }
        match self {
            Self::Kernel {
                kernel,
                task_id,
                target,
            } => {
                kernel
                    .handle_flood_wait(
                        *task_id,
                        target,
                        (flood_dc, seconds, premium),
                        until_ms,
                        cancel,
                    )
                    .await
            }
            Self::Serve => {
                pool.cooldowns()
                    .wait_dc_ready(flood_dc, None, cancel, pool.bus())
                    .await
            }
        }
    }
}

/// Target state handle updated around a DC flood wait.
///
/// The `Shared` state lock is held across each transition, so concurrent workers move the task
/// at most once, and is dropped before awaiting DC cooldown completion.
pub(crate) enum FloodStateTarget<'a> {
    Shared(&'a Mutex<TransferState>),
    Task(&'a mut TransferTask),
}

/// Parameters for emitting a transfer progress snapshot.
pub(super) struct ProgressParams<'a> {
    pub(super) task_id: TransferId,
    pub(super) namespace: &'a Namespace,
    pub(super) kind: TransferKind,
    pub(super) state: TransferState,
    pub(super) bytes_done: u64,
    pub(super) resumed_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) chunks_done: u64,
    pub(super) total_chunks: u64,
    pub(super) started_at: Instant,
    pub(super) active_workers: usize,
    pub(super) target_workers: usize,
    pub(super) force: bool,
}

/// Transfer rate and ETA excluding bytes that were already present when the transfer
/// started: `bps` counts only bytes moved since `started_at`, so resumed transfers report
/// their real rate instead of an inflated average. ETA is `None` once done or when the
/// rate is zero.
pub(super) fn rate_and_eta(
    bytes_done: u64,
    resumed_bytes: u64,
    total_bytes: u64,
    elapsed_secs: f64,
) -> (u64, Option<u64>) {
    let elapsed_secs = elapsed_secs.max(0.001);
    let newly_transferred = bytes_done.saturating_sub(resumed_bytes);
    let bps = (newly_transferred as f64 / elapsed_secs) as u64;
    let eta = (bps > 0 && bytes_done < total_bytes).then(|| (total_bytes - bytes_done) / bps);
    (bps, eta)
}

/// How many `FILE_MIGRATE_X` or `CdnRedirect` answers one chunk request may follow before failing.
const MAX_FILE_MIGRATES: u32 = 3;
const MAX_CDN_REDIRECTS: u32 = 3;

fn count_file_migrate(migrates: &mut u32, offset: u64) -> Result<(), EngineError> {
    *migrates += 1;
    if *migrates > MAX_FILE_MIGRATES {
        return Err(EngineError::Protocol(format!(
            "request at offset {offset} was redirected by FILE_MIGRATE more than \
             {MAX_FILE_MIGRATES} times"
        )));
    }
    Ok(())
}

/// Capped exponential backoff for transient disconnects: 50ms doubling up to 2s.
fn disconnect_backoff(retries: u32) -> Duration {
    Duration::from_millis((50u64 << retries.saturating_sub(1).min(5)).min(2000))
}

pub(super) async fn backoff_transient_disconnect(
    pool: &DcPoolCoordinator,
    effective_dc: i32,
    record_adaptive: bool,
    retries: &mut u32,
    max_retries: u32,
    exhausted_message: impl FnOnce() -> String,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    if record_adaptive {
        pool.adaptive().on_rate_limit_or_error(effective_dc);
    }
    *retries += 1;
    if *retries > max_retries {
        return Err(EngineError::Protocol(exhausted_message()));
    }
    tokio::select! {
        () = tokio::time::sleep(disconnect_backoff(*retries)) => Ok(()),
        () = cancel.cancelled() => Err(EngineError::Canceled),
    }
}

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

async fn try_refresh_file_reference(
    pool: &DcPoolCoordinator,
    origin: &OriginRef,
    task_id: Option<TransferId>,
    cancel: &CancelToken,
) -> Result<Result<Vec<MediaSummary>, (i32, u32, bool)>, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let home_dc = pool.backend().home_dc();
    pool.cooldowns()
        .wait_dc_ready(home_dc, task_id, cancel, pool.bus())
        .await?;
    let res = tokio::select! {
        r = pool.backend().refresh_file_reference(origin) => r,
        () = cancel.cancelled() => return Err(EngineError::Canceled),
    };
    match res {
        Ok(items) => Ok(Ok(items)),
        Err(err) => extract_flood_wait(&err, home_dc)
            .ok_or_else(|| EngineError::from(err))
            .map(Err),
    }
}

/// Refreshes `origin`'s file references on the home DC, retrying DC/generic flood waits via
/// `flood_handler` for downloads and serve streams alike.
pub(crate) async fn refresh_file_reference_with_flood_retry(
    pool: &DcPoolCoordinator,
    origin: &OriginRef,
    max_flood_retries: u32,
    flood_handler: &mut FloodHandler<'_>,
    cancel: &CancelToken,
) -> Result<Vec<MediaSummary>, EngineError> {
    let task_id = match flood_handler {
        FloodHandler::Kernel { task_id, .. } => Some(*task_id),
        FloodHandler::Serve => None,
    };
    let mut flood_attempts = 0u32;
    loop {
        let flood = match try_refresh_file_reference(pool, origin, task_id, cancel).await? {
            Ok(items) => return Ok(items),
            Err(flood) => flood,
        };
        flood_handler
            .handle_flood(pool, &mut flood_attempts, max_flood_retries, flood, cancel)
            .await?;
    }
}

/// Fetches a single download chunk from either a CDN redirect or a master DC media lane,
/// honouring DC cooldowns and cancellation, and returns the RPC RTT excluding cooldown wait.
async fn fetch_pool_chunk(
    pool: &DcPoolCoordinator,
    params: ChunkFetchParams<'_>,
    cancel: &CancelToken,
) -> Result<(Result<DownloadChunk, ProtocolError>, Duration), EngineError> {
    let dc_id = params.location.dc_id();
    if !params.force_master
        && let Some(redirect) = params.cdn_redirect
    {
        pool.cooldowns()
            .wait_dc_ready(redirect.dc_id, params.task_id, cancel, pool.bus())
            .await?;
        pool.run_dc_rpc(
            params.task_id,
            cancel,
            pool.media_pool().get_cdn_file_chunk(
                redirect,
                dc_id,
                params.offset,
                params.limit,
                params.precise,
            ),
        )
        .await
    } else {
        match pool
            .acquire_media_lane_proto(dc_id, params.task_id, cancel)
            .await?
        {
            Ok(lease) => {
                let started = Instant::now();
                tokio::select! {
                    r = pool.media_pool().get_file_chunk(
                        &lease,
                        params.location,
                        params.offset,
                        params.limit,
                        params.precise,
                        !params.force_master,
                        params.takeout_id,
                    ) => Ok((r, started.elapsed())),
                    () = cancel.cancelled() => Err(EngineError::Canceled),
                }
            }
            Err(proto_err) => Ok((Err(proto_err), Duration::ZERO)),
        }
    }
}

impl ChunkEndpointState {
    async fn redirect_for(&self, req: ChunkRequest) -> Option<CdnRedirectInfo> {
        if req.force_master {
            None
        } else {
            self.cdn_redirect.read().await.clone()
        }
    }
}

impl ChunkRequest {
    fn fetch_params<'a>(
        self,
        location: &'a FileLocation,
        cdn_redirect: Option<&'a CdnRedirectInfo>,
        task_id: Option<TransferId>,
        takeout_id: Option<TakeoutSessionId>,
    ) -> ChunkFetchParams<'a> {
        ChunkFetchParams {
            task_id,
            location,
            cdn_redirect,
            offset: self.offset,
            limit: self.limit,
            precise: self.precise,
            force_master: self.force_master,
            takeout_id,
        }
    }
}

impl ChunkRetryCounters {
    fn record_redirect(
        &mut self,
        req: ChunkRequest,
        used_cdn: bool,
        target_dc: i32,
    ) -> Result<(), EngineError> {
        if req.force_master || used_cdn {
            return Err(EngineError::Protocol(format!(
                "unexpected CDN redirect to DC {} while fetching from {} DC",
                target_dc,
                if req.force_master { "master" } else { "CDN" }
            )));
        }
        self.cdn_redirects += 1;
        if self.cdn_redirects > MAX_CDN_REDIRECTS {
            return Err(EngineError::Protocol(format!(
                "request at offset {} received more than {MAX_CDN_REDIRECTS} CDN redirects",
                req.offset
            )));
        }

        Ok(())
    }
}

impl FloodHandler<'_> {
    async fn retry_slowmode(
        &mut self,
        counters: &mut ChunkRetryCounters,
        policy: &ChunkRetryPolicy<'_>,
        seconds: u32,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let Self::Kernel {
            kernel,
            task_id,
            target,
        } = self
        else {
            return Err(ProtocolError::SlowmodeWait { seconds }.into());
        };
        counters.slowmode_retries += 1;
        if counters.slowmode_retries > policy.max_retries {
            return Err(ProtocolError::SlowmodeWait { seconds }.into());
        }
        kernel
            .handle_slowmode_wait(*task_id, target, seconds, cancel)
            .await
    }
}

/// Fetches one chunk described by `req` with unified CDN redirect, `FILE_MIGRATE`,
/// slowmode, transient disconnect backoff, and flood-wait recovery.
pub(crate) async fn fetch_chunk_resilient(
    pool: &DcPoolCoordinator,
    endpoint: &ChunkEndpointState,
    req: ChunkRequest,
    policy: &ChunkRetryPolicy<'_>,
    counters: &mut ChunkRetryCounters,
    flood_handler: &mut FloodHandler<'_>,
    cancel: &CancelToken,
) -> Result<FetchAttempt, EngineError> {
    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        let attempt_epoch = endpoint.refresh_epoch.load(Ordering::Acquire);
        let loc = endpoint.location.read().await.clone();
        let redirect = endpoint.redirect_for(req).await;
        let effective_dc = redirect.as_ref().map_or(loc.dc_id(), |r| r.dc_id);
        let used_cdn = redirect.is_some();
        let params = req.fetch_params(
            &loc,
            redirect.as_ref(),
            flood_handler.task_id(),
            policy.takeout_id,
        );
        let (fetch_res, rtt) = fetch_pool_chunk(pool, params, cancel).await?;
        match fetch_res {
            Ok(chunk) => {
                if let Some(settled) = policy.probe_settled {
                    settled.store(true, Ordering::Release);
                }
                if flood_handler.record_adaptive() {
                    pool.adaptive().on_chunk_success(effective_dc, rtt);
                }
                return Ok(FetchAttempt::Chunk { chunk, used_cdn });
            }
            Err(ProtocolError::CdnRedirect(redirect)) => {
                counters.record_redirect(req, used_cdn, redirect.dc_id)?;
                endpoint
                    .set_cdn_redirect(attempt_epoch, *redirect, policy.overwrite_cdn, cancel)
                    .await?;
                if let Some(settled) = policy.probe_settled {
                    settled.store(true, Ordering::Release);
                }
            }
            Err(ProtocolError::FileMigrate { dc_id: target_dc }) => {
                count_file_migrate(&mut counters.migrates, req.offset)?;
                let applied = endpoint
                    .apply_file_migrate(attempt_epoch, target_dc, cancel)
                    .await?;
                if applied && policy.notify_migrate {
                    return Ok(FetchAttempt::FileMigrated);
                }
            }
            Err(ProtocolError::FileReferenceExpired) => {
                return Ok(FetchAttempt::FileReferenceExpired { attempt_epoch });
            }
            Err(ProtocolError::SlowmodeWait { seconds }) => {
                flood_handler
                    .retry_slowmode(counters, policy, seconds, cancel)
                    .await?;
            }
            Err(ProtocolError::TransientDisconnect(msg)) => {
                backoff_transient_disconnect(
                    pool,
                    effective_dc,
                    flood_handler.record_adaptive(),
                    &mut counters.retries,
                    policy.max_retries,
                    || {
                        format!(
                            "chunk at offset {} failed after {} retries: {msg}",
                            req.offset, policy.max_retries
                        )
                    },
                    cancel,
                )
                .await?;
            }
            Err(err) => {
                let Some(flood) = extract_flood_wait(&err, effective_dc) else {
                    return Err(EngineError::from(err));
                };
                flood_handler
                    .handle_flood(
                        pool,
                        &mut counters.flood_retries,
                        policy.max_flood_retries,
                        flood,
                        cancel,
                    )
                    .await?;
            }
        }
    }
}

/// Builds a [`TaskProgressSnapshot`] with consistent rate and ETA calculations.
pub(super) fn build_progress_snapshot(params: ProgressParams<'_>) -> TaskProgressSnapshot {
    let elapsed_secs = params.started_at.elapsed().as_secs_f64();
    let (bps, eta_seconds) = rate_and_eta(
        params.bytes_done,
        params.resumed_bytes,
        params.total_bytes,
        elapsed_secs,
    );
    TaskProgressSnapshot {
        task_id: params.task_id,
        namespace: params.namespace.clone(),
        kind: params.kind,
        state: params.state,
        bytes_done: params.bytes_done,
        total_bytes: params.total_bytes,
        chunks_done: params.chunks_done,
        total_chunks: params.total_chunks,
        bytes_per_sec: bps,
        eta_seconds,
        active_workers: params.active_workers,
        target_workers: params.target_workers,
        updated_at_ms: now_unix_ms(),
    }
}

impl TransferKernel {
    /// Transitions `task_id` into `WaitingRateLimit` (`enter = Some(...)`) or back to `Running`
    /// (`enter = None`), aborting without mutating state if `cancel` has already fired and
    /// updating only rate-limit/transition fields on `FloodStateTarget::Task`.
    async fn apply_rate_limit_transition(
        &self,
        task_id: TransferId,
        target: &mut FloodStateTarget<'_>,
        enter: Option<(i64, String)>,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let (from, to, retry_after_ms, reason) = match enter {
            Some((until_ms, reason)) => (
                TransferState::Running,
                TransferState::WaitingRateLimit,
                Some(until_ms),
                Some(reason),
            ),
            None => (
                TransferState::WaitingRateLimit,
                TransferState::Running,
                None,
                None,
            ),
        };
        match target {
            FloodStateTarget::Shared(task_state) => {
                let mut state_guard = task_state.lock().await;
                if cancel.is_cancelled() {
                    return Err(EngineError::Canceled);
                }
                if *state_guard == from {
                    self.persist_transition(task_id, from, &[], to, reason, retry_after_ms)
                        .await?;
                    *state_guard = to;
                }
            }
            FloodStateTarget::Task(task) => {
                if cancel.is_cancelled() {
                    return Err(EngineError::Canceled);
                }
                if task.state == from {
                    let updated = self
                        .persist_transition(task_id, from, &[], to, reason, retry_after_ms)
                        .await?;
                    super::sync_task_state_fields(task, &updated);
                }
            }
        }
        Ok(())
    }

    /// Transitions the task into `WaitingRateLimit`, awaits the recorded DC cooldown
    /// completion (or cancellation), and transitions the task back to `Running`.
    async fn handle_flood_wait(
        &self,
        task_id: TransferId,
        target: &mut FloodStateTarget<'_>,
        (dc_id, seconds, premium): (i32, u32, bool),
        until_ms: i64,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        self.apply_rate_limit_transition(
            task_id,
            target,
            Some((
                until_ms,
                format!("flood wait {seconds}s (premium={premium})"),
            )),
            cancel,
        )
        .await?;

        self.pool
            .cooldowns()
            .wait_dc_ready(dc_id, Some(task_id), cancel, self.pool.bus())
            .await?;

        self.apply_rate_limit_transition(task_id, target, None, cancel)
            .await
    }

    /// Records a slowmode wait, transitions the task through `WaitingRateLimit`, and awaits
    /// cooldown completion (emitting one `RateLimitWait`).
    async fn handle_slowmode_wait(
        &self,
        task_id: TransferId,
        target: &mut FloodStateTarget<'_>,
        seconds: u32,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let seconds = clamp_cooldown_secs(seconds);
        let wait = Duration::from_secs(u64::from(seconds));
        let until_ms = now_unix_ms().saturating_add(i64::from(seconds).saturating_mul(1000));
        self.apply_rate_limit_transition(
            task_id,
            target,
            Some((until_ms, format!("slowmode wait {seconds}s"))),
            cancel,
        )
        .await?;

        // Download errors do not carry a peer ID. Keep this wait task-local rather than
        // sharing a synthetic peer-0 cooldown across unrelated downloads.
        self.pool.bus().emit(EngineEvent::RateLimitWait {
            task_id: Some(task_id),
            dc_id: None,
            peer_id: None,
            wait_seconds: seconds.max(1),
            premium: false,
            kind: RateLimitKind::SlowmodeWait,
            until_ms,
        });
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = cancel.cancelled() => return Err(EngineError::Canceled),
        }

        self.apply_rate_limit_transition(task_id, target, None, cancel)
            .await
    }

    /// Emits a download [`TaskProgressSnapshot`] with consistent rate and ETA calculations.
    pub(super) fn emit_progress(&self, params: ProgressParams<'_>) {
        let force = params.force;
        self.pool
            .bus()
            .emit_progress(build_progress_snapshot(params), force);
    }
}

#[cfg(test)]
mod tests {
    use super::rate_and_eta;

    #[tokio::test]
    async fn cdn_subrequests_respect_the_master_dc_cooldown() {
        use super::{ChunkFetchParams, DcPoolCoordinator, fetch_pool_chunk};
        use crate::events::{EngineEvent, EngineEventBus};
        use crate::{CancelToken, EngineConfig};
        use std::sync::Arc;
        use std::time::Duration;
        use tdl_protocol::{BackendConfig, GrammersBackend, MediaPool, ProtocolError};
        use tdl_testkit::MockTelegramCluster;

        for scenario in ["hashes", "reupload", "fallback"] {
            let cluster = MockTelegramCluster::start().await;
            let loc = cluster
                .seed_file_on_dc(2260, vec![0x45; 131_072], 2, None)
                .await;
            cluster
                .faults
                .update(|f| {
                    f.cdn_redirect_files.insert(2260);
                    f.omit_cdn_hashes = scenario == "hashes";
                    f.require_reupload_once = scenario == "reupload";
                    if scenario == "fallback" {
                        f.tamper_cdn_offsets.insert(0);
                    }
                })
                .await;
            let backend = Arc::new(
                GrammersBackend::connect(
                    cluster.build_client_session(),
                    cluster.backend_config(BackendConfig::default()),
                )
                .await
                .expect("mock backend"),
            );
            let lane = backend.acquire_lane(2).await.expect("master lane");
            let err = backend
                .get_file_chunk(&lane, &loc, 0, 131_072, false, true, None)
                .await
                .expect_err("CDN redirect");
            let ProtocolError::CdnRedirect(redirect) = err else {
                panic!("expected redirect, got {err:?}");
            };
            let bus = EngineEventBus::new(16, Duration::ZERO);
            let mut events = bus.subscribe();
            let pool = DcPoolCoordinator::new(
                &EngineConfig::default(),
                backend.clone(),
                backend.clone(),
                bus,
            );
            cluster.clear_audit_log().await;
            pool.cooldowns().record_dc_flood(2, 60, false);
            let cancel = CancelToken::new();
            let fetch = fetch_pool_chunk(
                &pool,
                ChunkFetchParams {
                    task_id: None,
                    location: &loc,
                    cdn_redirect: Some(&redirect),
                    offset: 0,
                    limit: 131_072,
                    precise: false,
                    force_master: false,
                    takeout_id: None,
                },
                &cancel,
            );
            tokio::pin!(fetch);
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::select! {
                    ev = events.recv() => assert!(matches!(ev.expect("wait"), EngineEvent::RateLimitWait { dc_id: Some(2), .. })),
                    _ = &mut fetch => panic!("{scenario} did not wait for the master"),
                }
                cancel.cancel();
                assert!(fetch.await.expect_err("interrupted").is_canceled());
            }).await.expect("cancellable wait");
            let log = cluster.audit_log().await;
            assert!(!log.iter().any(|e| e.dc_id == 2), "{scenario}: {log:?}");
            if scenario != "hashes" {
                assert!(log.iter().any(|e| e.dc_id == 203), "{scenario}: {log:?}");
            }
            backend.shutdown().await;
        }
    }

    #[test]
    fn resumed_bytes_are_excluded_from_the_rate() {
        let (bps, eta) = rate_and_eta(1000, 600, 2000, 2.0);
        assert_eq!(bps, 200);
        assert_eq!(eta, Some(5));
    }

    #[test]
    fn zero_elapsed_is_guarded() {
        let (bps, _) = rate_and_eta(100, 0, 200, 0.0);
        assert_eq!(bps, 100_000);
    }

    #[test]
    fn eta_is_none_when_done_or_rate_is_zero() {
        let (_, eta_done) = rate_and_eta(2000, 0, 2000, 2.0);
        assert_eq!(eta_done, None);
        let (bps, eta_zero) = rate_and_eta(0, 0, 2000, 2.0);
        assert_eq!(bps, 0);
        assert_eq!(eta_zero, None);
    }

    #[test]
    fn fully_resumed_transfer_does_not_inflate_rate() {
        let (bps, eta) = rate_and_eta(900, 900, 1000, 3.0);
        assert_eq!(bps, 0);
        assert_eq!(eta, None);
    }
}
