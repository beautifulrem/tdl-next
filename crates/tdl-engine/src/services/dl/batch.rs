use super::{
    BatchDestinations, CandidateItem, DownloadOptions, DownloadSummary, destination_exists_error,
    record_failure, rewrite,
};
use crate::engine::RetryKeyGuard;
use crate::scheduler::{KernelDownloadRequest, KernelDownloadResult, same_download_payload};
use crate::services::{prepare_restart_for_det_id, resolve_tracked_retry_id};
use crate::takeout::TakeoutLease;
use crate::transfer_lock::{transfer_lock_path, try_item_lock};
use crate::{CancelToken, EngineError, EngineHandle};
use std::{collections::VecDeque, path::PathBuf, sync::Arc};
use tdl_core::{Namespace, TransferId, TransferKind};
use tokio::task::JoinSet;

fn dl_retry_key(det_id: TransferId) -> String {
    format!("dl_retry:{det_id}")
}

async fn resolve_planned_task_id(
    shared: &DownloadBatchShared,
    cand: &CandidateItem,
    meta_key: &str,
    retry_guard: &RetryKeyGuard,
) -> Result<(TransferId, bool), EngineError> {
    let engine = &shared.engine;
    let terminal_existing = !shared.restart
        && engine
            .storage()
            .get_task(cand.det_id)
            .await?
            .is_some_and(|task| task.state.is_terminal());
    if (shared.restart || terminal_existing) && !shared.overwrite {
        let path = cand.final_path.clone();
        let exists = tokio::task::spawn_blocking(move || std::fs::symlink_metadata(path))
            .await
            .map_err(|e| EngineError::Io(e.to_string()))?;
        match exists {
            Ok(_) => return Err(destination_exists_error(&cand.final_path)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    if shared.restart {
        prepare_restart_for_det_id(
            engine,
            meta_key,
            cand.det_id,
            &shared.namespace,
            TransferKind::Download,
            Some(cand.final_path.as_path()),
            retry_guard,
        )
        .await?;
        Ok((cand.det_id, true))
    } else if terminal_existing {
        let dest_path = cand.final_path.as_path();
        let id = resolve_tracked_retry_id(
            engine,
            meta_key,
            &shared.namespace,
            TransferKind::Download,
            |t| {
                t.destination.as_deref().is_none_or(|d| {
                    d == dest_path
                        || (shared.rewrite.is_some()
                            && t.bitmap.is_complete()
                            && rewrite::is_rewritten_destination(dest_path, d))
                }) && t.media.as_ref().is_some_and(|m| {
                    m.origin == cand.media.origin
                        && same_download_payload(&m.location, &cand.media.location)
                })
            },
            retry_guard,
        )
        .await?;
        Ok((id, false))
    } else {
        Ok((cand.det_id, false))
    }
}

struct DownloadBatchShared {
    engine: EngineHandle,
    namespace: Namespace,
    base_dir: PathBuf,
    overwrite: bool,
    restart: bool,
    rewrite: Option<BatchDestinations>,
    takeout: Option<Arc<TakeoutLease>>,
}

type BatchResult = (usize, String, Result<KernelDownloadResult, EngineError>);

fn next_item(
    queues: &mut [VecDeque<(usize, CandidateItem)>; 2],
    dispatched: [usize; 2],
    (small, large): (usize, usize),
) -> Option<(usize, usize, CandidateItem)> {
    let limits = [small, large];
    let (_, idx, class) = queues
        .iter()
        .enumerate()
        .filter_map(|(class, queue)| {
            let (index, _) = queue.front()?;
            Some((dispatched[class] >= limits[class], *index, class))
        })
        .min()?;
    let (_, item) = queues[class].pop_front()?;
    Some((idx, class, item))
}

pub(super) async fn run_download_batch(
    engine: &EngineHandle,
    opts: &DownloadOptions,
    (planned, rewrite): (Vec<CandidateItem>, Option<BatchDestinations>),
    takeout_lease: Option<Arc<TakeoutLease>>,
    summary: &mut DownloadSummary,
    first_err: &mut Option<EngineError>,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    let concurrency = engine.config().app.limit.clamp(1, 64);
    let delay = engine.config().app.delay;
    let shared = Arc::new(DownloadBatchShared {
        engine: engine.clone(),
        namespace: opts.namespace.clone(),
        base_dir: opts.dir.clone(),
        overwrite: opts.overwrite,
        restart: opts.restart,
        rewrite,
        takeout: takeout_lease,
    });
    let mut join_set: JoinSet<BatchResult> = JoinSet::new();
    // Keep FIFO order within each class. Prefer the earliest item unless its
    // class already fills its quota and the other class has room to run.
    let mut queues = [VecDeque::new(), VecDeque::new()];
    let mut dispatched = [0usize; 2];
    for (index, item) in planned.into_iter().enumerate() {
        let large = concurrency > 1
            && !opts.desc
            && item
                .media
                .size
                .is_some_and(|size| size > tdl_core::BIG_FILE_THRESHOLD);
        queues[usize::from(large)].push_back((index, item));
    }
    if queues.iter().all(|q| !q.is_empty()) {
        engine.pool().ensure_queue_hints(cancel).await?;
    }
    // Stops the items still running when the batch is canceled, without canceling the caller.
    let batch_cancel = cancel.child_token();

    loop {
        while join_set.len() < concurrency {
            let Some((idx, class, item)) =
                next_item(&mut queues, dispatched, engine.pool().queue_limits())
            else {
                break;
            };
            if cancel.is_cancelled() {
                return Err(cancel_batch(&batch_cancel, &mut join_set).await);
            }
            if !delay.is_zero() && idx > 0 {
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = cancel.cancelled() => {
                        return Err(cancel_batch(&batch_cancel, &mut join_set).await);
                    }
                }
            }

            let batch_shared = Arc::clone(&shared);
            let item_cancel = batch_cancel.clone();
            let item_key = format!("{}/{}", item.peer_id, item.msg_id);
            dispatched[class] += 1;
            join_set.spawn(async move {
                let res = run_download_item(batch_shared, item, item_cancel).await;
                (class, item_key, res)
            });
        }

        let Some(joined) = join_set.join_next().await else {
            break;
        };
        if let Ok((class, ..)) = &joined {
            dispatched[*class] -= 1;
        }
        match joined {
            Ok((_, _, Ok(res))) => summary.completed.push(res),
            Ok((_, _, Err(EngineError::Canceled))) => {
                return Err(cancel_batch(&batch_cancel, &mut join_set).await);
            }
            Ok((_, key, Err(err))) => record_failure(summary, first_err, key, err),
            Err(join_err) => record_failure(
                summary,
                first_err,
                "task".to_string(),
                EngineError::Protocol(format!("download failed for task: {join_err}")),
            ),
        }
    }

    Ok(())
}

async fn run_download_item(
    shared: Arc<DownloadBatchShared>,
    item: CandidateItem,
    item_cancel: CancelToken,
) -> Result<KernelDownloadResult, EngineError> {
    // Another process may have started or paused this retry while the item
    // was queued. Resolve it only now and hold one key through cleanup.
    let engine = &shared.engine;
    let meta_key = dl_retry_key(item.det_id);
    let guard = engine.acquire_retry_key(meta_key.clone(), item.det_id)?;
    let _lock = if let Some(base) = transfer_lock_path(engine.storage(), engine.config()) {
        let path = base.with_file_name(format!("tdln.retry.{}.lock", item.det_id));
        let lock = tokio::task::spawn_blocking(move || try_item_lock(&path))
            .await
            .map_err(|e| EngineError::Io(e.to_string()))??;
        Some(lock.ok_or_else(|| {
            EngineError::InvalidInput(format!(
                "task {} already has an active transfer in progress",
                item.det_id
            ))
        })?)
    } else {
        None
    };
    if item_cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let (task_id, restart) = resolve_planned_task_id(&shared, &item, &meta_key, &guard).await?;
    let req = KernelDownloadRequest {
        task_id: Some(task_id),
        namespace: shared.namespace.clone(),
        media: item.media,
        base_dir: shared.base_dir.clone(),
        relative_path: item.rel_path,
        create_base_dir: true,
        overwrite: shared.overwrite,
        restart,
        pause_on_cancel: true,
        takeout: shared.takeout.clone(),
    };
    let res = shared
        .engine
        .run_download_with_rewrite(req, shared.rewrite.as_ref(), item_cancel)
        .await;
    if res.is_ok() && task_id != item.det_id {
        let _ = shared
            .engine
            .storage()
            .delete_app_metadata_if(&meta_key, &task_id.to_string())
            .await;
    }
    res
}

/// Cancels the items still running and waits for each to persist its paused state, instead of
/// aborting them mid-transfer.
async fn cancel_batch(
    batch_cancel: &CancelToken,
    join_set: &mut JoinSet<BatchResult>,
) -> EngineError {
    batch_cancel.cancel();
    let mut result = EngineError::Canceled;
    while let Some(joined) = join_set.join_next().await {
        if let Ok((_, _, Err(err @ EngineError::Storage(_)))) = joined {
            result = err;
        }
    }
    result
}
