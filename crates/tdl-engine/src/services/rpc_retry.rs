use tdl_protocol::{PeerRefData, ProtocolError};

use crate::rate_limit::flood_retry_budget_exhausted;
use crate::scheduler::download_common::extract_flood_wait;
use crate::{CancelToken, EngineError, EngineHandle};

async fn retry_rpc_raw<F, Fut, T>(
    engine: &EngineHandle,
    slowmode_peer: Option<&PeerRefData>,
    cancel: &CancelToken,
    mut op: F,
) -> Result<Result<T, ProtocolError>, EngineError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    let max_retries = engine.config().max_chunk_retries.max(3);
    let mut flood_attempts: u32 = 0;
    let mut slowmode_attempts: u32 = 0;
    let home_dc = engine.backend().home_dc();
    let pool = engine.pool();
    let cooldowns = pool.cooldowns();

    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        cooldowns
            .wait_dc_ready(home_dc, None, cancel, pool.bus())
            .await?;
        if let Some(peer) = slowmode_peer
            && cooldowns
                .wait_slowmode_ready(peer, None, cancel, pool.bus())
                .await?
        {
            continue;
        }
        // A paginated query can cross a cooldown recorded after the first page.
        let (outcome, _) = pool.run_dc_rpc(None, cancel, op()).await?;
        let err = match outcome {
            Ok(val) => return Ok(Ok(val)),
            Err(err) => err,
        };
        if let (Some(peer), ProtocolError::SlowmodeWait { seconds }) = (slowmode_peer, &err) {
            cooldowns.record_slowmode(peer, *seconds);
            slowmode_attempts += 1;
            if slowmode_attempts > max_retries {
                return Ok(Err(err));
            }
            continue;
        }
        let Some((dc_id, seconds, premium)) = extract_flood_wait(&err, home_dc) else {
            return Ok(Err(err));
        };
        cooldowns.record_dc_flood(dc_id, seconds, premium);
        if flood_retry_budget_exhausted(&mut flood_attempts, max_retries, premium) {
            return Ok(Err(err));
        }
        cooldowns
            .wait_dc_ready(dc_id, None, cancel, pool.bus())
            .await?;
    }
}

/// Retries a home-DC RPC on `ProtocolError::FloodWait` using the engine's `CooldownRegistry`,
/// returning non-`FloodWait` protocol errors (or `FloodWait` once retries are exhausted) intact.
/// `FLOOD_PREMIUM_WAIT` never exhausts the retries; see [`flood_retry_budget_exhausted`].
pub(crate) async fn retry_on_flood_raw<F, Fut, T>(
    engine: &EngineHandle,
    cancel: &CancelToken,
    op: F,
) -> Result<Result<T, ProtocolError>, EngineError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    retry_rpc_raw(engine, None, cancel, op).await
}

/// Retries a home-DC RPC on `ProtocolError::FloodWait` and converts remaining protocol errors into [`EngineError`].
pub(crate) async fn retry_on_flood<F, Fut, T>(
    engine: &EngineHandle,
    cancel: &CancelToken,
    op: F,
) -> Result<T, EngineError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    match retry_on_flood_raw(engine, cancel, op).await? {
        Ok(val) => Ok(val),
        Err(err) => Err(EngineError::from(err)),
    }
}

/// Retries a peer-targeted send/forward RPC on both DC `FloodWait` and per-peer `SlowmodeWait`.
pub(crate) async fn retry_on_flood_and_slowmode_raw<F, Fut, T>(
    engine: &EngineHandle,
    peer: &PeerRefData,
    cancel: &CancelToken,
    op: F,
) -> Result<Result<T, ProtocolError>, EngineError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    retry_rpc_raw(engine, Some(peer), cancel, op).await
}

/// Retries a peer-targeted send/forward RPC on DC `FloodWait` and per-peer `SlowmodeWait`,
/// converting remaining protocol errors into [`EngineError`].
pub(crate) async fn retry_on_flood_and_slowmode<F, Fut, T>(
    engine: &EngineHandle,
    peer: &PeerRefData,
    cancel: &CancelToken,
    op: F,
) -> Result<T, EngineError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    match retry_on_flood_and_slowmode_raw(engine, peer, cancel, op).await? {
        Ok(val) => Ok(val),
        Err(err) => Err(EngineError::from(err)),
    }
}
