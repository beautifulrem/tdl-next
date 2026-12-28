use std::time::Duration;

use tdl_core::{TransferId, TransferState, TransferTask};
use tdl_protocol::ProtocolError;
use tokio::sync::Mutex;

use super::{TransferKernel, sync_task_state_fields};
use crate::CancelToken;
use crate::error::EngineError;
use crate::events::{EngineEvent, RateLimitKind};
use crate::pool::DcPoolCoordinator;
use crate::rate_limit::{
    clamp_cooldown_secs, cooldown_until_unix_ms, extract_flood_wait, flood_retry_budget_exhausted,
};

/// Workers share a state lock, streaming owns its task, and serve streams
/// honour DC cooldowns without persisting a transfer.
pub(crate) enum FloodHandler<'a> {
    Shared {
        kernel: &'a TransferKernel,
        task_id: TransferId,
        state: &'a Mutex<TransferState>,
    },
    Task {
        kernel: &'a TransferKernel,
        task: &'a mut TransferTask,
    },
    Serve,
}

impl FloodHandler<'_> {
    pub(super) fn task_id(&self) -> Option<TransferId> {
        match self {
            Self::Shared { task_id, .. } => Some(*task_id),
            Self::Task { task, .. } => Some(task.id),
            Self::Serve => None,
        }
    }

    /// Hold the shared lock across one transition, never across the cooldown.
    async fn transition(
        &mut self,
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
        match self {
            Self::Shared {
                kernel,
                task_id,
                state,
            } => {
                let mut state = state.lock().await;
                if cancel.is_cancelled() {
                    return Err(EngineError::Canceled);
                }
                if *state == from {
                    kernel
                        .persist_transition(
                            *task_id,
                            from,
                            to,
                            reason,
                            retry_after_ms,
                            Some(cancel),
                        )
                        .await?;
                    *state = to;
                }
            }
            Self::Task { kernel, task } => {
                if cancel.is_cancelled() {
                    return Err(EngineError::Canceled);
                }
                if task.state == from {
                    let updated = kernel
                        .persist_transition(task.id, from, to, reason, retry_after_ms, None)
                        .await?;
                    sync_task_state_fields(task, &updated);
                }
            }
            Self::Serve => {}
        }
        Ok(())
    }

    /// Retry a flood wait, propagating any unrelated protocol error unchanged.
    pub(super) async fn retry_flood(
        &mut self,
        pool: &DcPoolCoordinator,
        attempts: &mut u32,
        max_retries: u32,
        dc_id: i32,
        error: ProtocolError,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let Some((flood_dc, seconds, premium)) = extract_flood_wait(&error, dc_id) else {
            return Err(error.into());
        };
        // The server's deadline applies to other tasks even if this request
        // has no retries left.
        let until_ms = pool.cooldowns().record_dc_flood(flood_dc, seconds, premium);
        if self.task_id().is_some() {
            pool.adaptive().on_rate_limit_or_error(flood_dc);
        }
        if flood_retry_budget_exhausted(attempts, max_retries, premium) {
            return Err(EngineError::RateLimited { seconds, premium });
        }
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        self.transition(
            Some((
                until_ms,
                format!("flood wait {seconds}s (premium={premium})"),
            )),
            cancel,
        )
        .await?;
        pool.cooldowns()
            .wait_dc_ready(flood_dc, self.task_id(), cancel, pool.bus())
            .await?;
        self.transition(None, cancel).await
    }

    pub(super) async fn retry_slowmode(
        &mut self,
        pool: &DcPoolCoordinator,
        attempts: &mut u32,
        max_retries: u32,
        seconds: u32,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        if *attempts >= max_retries || self.task_id().is_none() {
            return Err(ProtocolError::SlowmodeWait { seconds }.into());
        }
        *attempts += 1;
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let seconds = clamp_cooldown_secs(seconds);
        let wait = Duration::from_secs(u64::from(seconds));
        let until_ms = cooldown_until_unix_ms(seconds);
        self.transition(
            Some((until_ms, format!("slowmode wait {seconds}s"))),
            cancel,
        )
        .await?;

        // Download errors do not carry a peer ID. Keep this wait task-local rather than
        // sharing a synthetic peer-0 cooldown across unrelated downloads.
        pool.bus().emit(EngineEvent::RateLimitWait {
            task_id: self.task_id(),
            dc_id: None,
            peer_id: None,
            wait_seconds: seconds,
            premium: false,
            kind: RateLimitKind::SlowmodeWait,
            until_ms,
        });
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = cancel.cancelled() => return Err(EngineError::Canceled),
        }
        self.transition(None, cancel).await
    }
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
    if *retries >= max_retries {
        return Err(EngineError::Protocol(exhausted_message()));
    }
    // Exponential backoff from 50 ms up to 1.6 s.
    let delay = Duration::from_millis(50u64 << (*retries).min(5));
    *retries += 1;
    tokio::select! {
        () = tokio::time::sleep(delay) => Ok(()),
        () = cancel.cancelled() => Err(EngineError::Canceled),
    }
}
