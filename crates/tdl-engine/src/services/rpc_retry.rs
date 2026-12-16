use tdl_protocol::{PeerRefData, ProtocolError};

use crate::rate_limit::{extract_flood_wait, flood_retry_budget_exhausted};
use crate::{CancelToken, EngineError, EngineHandle};

/// Keep the protocol error available to callers that can recover from it.
/// A peer enables its slow-mode budget in addition to the DC flood budget.
pub(crate) async fn retry_rpc_raw<Fut, T>(
    engine: &EngineHandle,
    slowmode_peer: Option<&PeerRefData>,
    cancel: &CancelToken,
    mut op: impl FnMut() -> Fut,
) -> Result<Result<T, ProtocolError>, EngineError>
where
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    let max_retries = engine.config().max_flood_retries();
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
            if slowmode_attempts >= max_retries {
                return Ok(Err(err));
            }
            slowmode_attempts += 1;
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

/// Retries a home-DC RPC and converts any final protocol error to an engine error.
pub(crate) async fn retry_rpc<Fut, T>(
    engine: &EngineHandle,
    slowmode_peer: Option<&PeerRefData>,
    cancel: &CancelToken,
    op: impl FnMut() -> Fut,
) -> Result<T, EngineError>
where
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    retry_rpc_raw(engine, slowmode_peer, cancel, op)
        .await?
        .map_err(EngineError::from)
}
