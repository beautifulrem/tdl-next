use std::sync::Arc;
use std::time::{Duration, Instant};

use tdl_core::{ChunkSpec, OriginRef, TakeoutSessionId, TransferId};
use tdl_protocol::{CdnRedirectInfo, DownloadChunk, FileLocation, MediaSummary, ProtocolError};
use tokio::sync::{Mutex, RwLock};

use super::retry::{FloodHandler, backoff_transient_disconnect};
use crate::CancelToken;
use crate::error::EngineError;
use crate::pool::DcPoolCoordinator;

/// Read the location, redirect and generation together. A reply from an
/// earlier route cannot overwrite a refreshed reference or a DC migration.
#[derive(Debug, Clone)]
struct ChunkRoute {
    location: FileLocation,
    // One redirect carries a list of hashes shared by every worker on this route.
    redirect: Option<Arc<CdnRedirectInfo>>,
    epoch: u64,
}

impl ChunkRoute {
    fn effective_dc(&self) -> i32 {
        self.redirect
            .as_ref()
            .map_or(self.location.dc_id(), |r| r.dc_id)
    }

    fn replace_location(&mut self, location: FileLocation) {
        self.location = location;
        self.redirect = None;
        self.epoch = self.epoch.wrapping_add(1);
    }
}

#[derive(Debug)]
pub(crate) struct ChunkEndpointState {
    route: RwLock<ChunkRoute>,
    // Serialize refresh RPCs without holding the route lock over network I/O.
    refresh_lock: Mutex<()>,
}

impl ChunkEndpointState {
    pub(crate) fn new(location: FileLocation) -> Self {
        Self {
            route: RwLock::new(ChunkRoute {
                location,
                redirect: None,
                epoch: 0,
            }),
            refresh_lock: Mutex::new(()),
        }
    }

    pub(crate) async fn effective_dc(&self) -> i32 {
        self.route.read().await.effective_dc()
    }

    pub(crate) async fn location(&self) -> FileLocation {
        self.route.read().await.location.clone()
    }

    pub(crate) async fn lock_refresh(
        &self,
        epoch: u64,
        cancel: &CancelToken,
    ) -> Result<Option<tokio::sync::MutexGuard<'_, ()>>, EngineError> {
        let guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(EngineError::Canceled),
            guard = self.refresh_lock.lock() => guard,
        };
        Ok((self.route.read().await.epoch == epoch).then_some(guard))
    }

    pub(crate) async fn apply_refreshed_location(&self, new_loc: FileLocation) {
        self.route.write().await.replace_location(new_loc);
    }

    async fn set_cdn_redirect(
        &self,
        attempt_epoch: u64,
        redirect: CdnRedirectInfo,
        overwrite: bool,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let Some(_guard) = self.lock_refresh(attempt_epoch, cancel).await? else {
            return Ok(());
        };
        let mut route = self.route.write().await;
        if overwrite || route.redirect.is_none() {
            route.redirect = Some(Arc::new(redirect));
        }
        Ok(())
    }

    async fn apply_file_migrate(
        &self,
        attempt_epoch: u64,
        target_dc: i32,
        cancel: &CancelToken,
    ) -> Result<bool, EngineError> {
        let Some(_guard) = self.lock_refresh(attempt_epoch, cancel).await? else {
            return Ok(false);
        };
        let mut route = self.route.write().await;
        if route.location.dc_id() != target_dc || route.redirect.is_some() {
            let location = route.location.with_dc_id(target_dc);
            route.replace_location(location);
        }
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

impl From<ChunkSpec> for ChunkRequest {
    fn from(spec: ChunkSpec) -> Self {
        Self {
            offset: spec.offset,
            limit: spec.limit,
            precise: spec.precise,
            force_master: false,
        }
    }
}

/// Retry/migration budgets carried across caller-handled events (such as `FILE_MIGRATE`
/// persistence or `FILE_REFERENCE_EXPIRED` refreshes) for one logical chunk.
#[derive(Debug, Default)]
pub(crate) struct ChunkRetryCounters {
    retries: u32,
    flood_retries: u32,
    slowmode_retries: u32,
    migrates: u32,
    cdn_redirects: u32,
}

/// Retry and protocol-handling policy for [`fetch_chunk_resilient`].
pub(crate) struct ChunkRetryPolicy {
    pub(crate) takeout_id: Option<TakeoutSessionId>,
    pub(crate) max_retries: u32,
    pub(crate) max_flood_retries: u32,
    pub(crate) overwrite_cdn: bool,
}

/// The caller refreshes expired references and persists migrations. The fetch
/// loop handles transient errors, flood waits, CDN redirects and slow mode.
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

/// Refreshes `origin`'s file references on the home DC, retrying DC/generic flood waits via
/// `flood_handler` for downloads and serve streams alike.
pub(crate) async fn refresh_file_reference_with_flood_retry(
    pool: &DcPoolCoordinator,
    origin: &OriginRef,
    max_flood_retries: u32,
    flood_handler: &mut FloodHandler<'_>,
    cancel: &CancelToken,
) -> Result<Vec<MediaSummary>, EngineError> {
    let home_dc = pool.backend().home_dc();
    let mut flood_attempts = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        pool.cooldowns()
            .wait_dc_ready(home_dc, flood_handler.task_id(), cancel, pool.bus())
            .await?;
        let err = tokio::select! {
            result = pool.backend().refresh_file_reference(origin) => match result {
                Ok(items) => return Ok(items),
                Err(err) => err,
            },
            () = cancel.cancelled() => return Err(EngineError::Canceled),
        };
        flood_handler
            .retry_flood(
                pool,
                &mut flood_attempts,
                max_flood_retries,
                home_dc,
                err,
                cancel,
            )
            .await?;
    }
}

/// Fetches a single download chunk from either a CDN redirect or a master DC media lane,
/// honouring DC cooldowns and cancellation, and returns the RPC RTT excluding cooldown wait.
async fn fetch_pool_chunk(
    pool: &DcPoolCoordinator,
    route: &ChunkRoute,
    req: ChunkRequest,
    task_id: Option<TransferId>,
    takeout_id: Option<TakeoutSessionId>,
    cancel: &CancelToken,
) -> Result<(Result<DownloadChunk, ProtocolError>, Duration), EngineError> {
    let dc_id = route.location.dc_id();
    if let Some(redirect) = &route.redirect {
        pool.cooldowns()
            .wait_dc_ready(redirect.dc_id, task_id, cancel, pool.bus())
            .await?;
        pool.run_dc_rpc(
            task_id,
            cancel,
            pool.media_pool().get_cdn_file_chunk(
                redirect,
                dc_id,
                req.offset,
                req.limit,
                req.precise,
            ),
        )
        .await
    } else {
        match pool
            .acquire_media_lane_proto(dc_id, task_id, cancel)
            .await?
        {
            Ok(lease) => {
                let started = Instant::now();
                tokio::select! {
                    r = pool.media_pool().get_file_chunk(
                        &lease,
                        &route.location,
                        req.offset,
                        req.limit,
                        req.precise,
                        !req.force_master,
                        takeout_id,
                    ) => Ok((r, started.elapsed())),
                    () = cancel.cancelled() => Err(EngineError::Canceled),
                }
            }
            Err(proto_err) => Ok((Err(proto_err), Duration::ZERO)),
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

/// Fetches one chunk described by `req` with unified CDN redirect, `FILE_MIGRATE`,
/// slowmode, transient disconnect backoff, and flood-wait recovery.
pub(crate) async fn fetch_chunk_resilient(
    pool: &DcPoolCoordinator,
    endpoint: &ChunkEndpointState,
    req: ChunkRequest,
    policy: &ChunkRetryPolicy,
    counters: &mut ChunkRetryCounters,
    flood_handler: &mut FloodHandler<'_>,
    cancel: &CancelToken,
) -> Result<FetchAttempt, EngineError> {
    let task_id = flood_handler.task_id();
    let takeout_id = policy.takeout_id;
    let max_retries = policy.max_retries;
    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        let mut route = endpoint.route.read().await.clone();
        if req.force_master {
            route.redirect = None;
        }
        let effective_dc = route.effective_dc();
        let used_cdn = route.redirect.is_some();
        let (fetch_res, rtt) =
            fetch_pool_chunk(pool, &route, req, task_id, takeout_id, cancel).await?;
        match fetch_res {
            Ok(chunk) => {
                if task_id.is_some() {
                    pool.adaptive().on_chunk_success(effective_dc, rtt);
                }
                return Ok(FetchAttempt::Chunk { chunk, used_cdn });
            }
            Err(ProtocolError::CdnRedirect(redirect)) => {
                counters.record_redirect(req, used_cdn, redirect.dc_id)?;
                endpoint
                    .set_cdn_redirect(route.epoch, *redirect, policy.overwrite_cdn, cancel)
                    .await?;
            }
            Err(ProtocolError::FileMigrate { dc_id: target_dc }) => {
                count_file_migrate(&mut counters.migrates, req.offset)?;
                if endpoint
                    .apply_file_migrate(route.epoch, target_dc, cancel)
                    .await?
                {
                    return Ok(FetchAttempt::FileMigrated);
                }
            }
            Err(ProtocolError::FileReferenceExpired) => {
                return Ok(FetchAttempt::FileReferenceExpired {
                    attempt_epoch: route.epoch,
                });
            }
            Err(ProtocolError::SlowmodeWait { seconds }) => {
                flood_handler
                    .retry_slowmode(
                        pool,
                        &mut counters.slowmode_retries,
                        max_retries,
                        seconds,
                        cancel,
                    )
                    .await?;
            }
            Err(ProtocolError::TransientDisconnect(msg)) => {
                backoff_transient_disconnect(
                    pool,
                    effective_dc,
                    task_id.is_some(),
                    &mut counters.retries,
                    max_retries,
                    || {
                        format!(
                            "chunk at offset {} failed after {max_retries} retries: {msg}",
                            req.offset
                        )
                    },
                    cancel,
                )
                .await?;
            }
            Err(err) => {
                flood_handler
                    .retry_flood(
                        pool,
                        &mut counters.flood_retries,
                        policy.max_flood_retries,
                        effective_dc,
                        err,
                        cancel,
                    )
                    .await?;
            }
        }
    }
}

#[cfg(test)]
mod tests;
