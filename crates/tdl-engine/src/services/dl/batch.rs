use super::{
    BatchDestinations, CandidateItem, DownloadOptions, DownloadSummary, DownloadTarget,
    RETRY_PREFIX, destination_exists_error, matches_retry, record_failure,
};
use crate::engine::RetryKeyGuard;
use crate::scheduler::{KernelDownloadRequest, KernelDownloadResult};
use crate::takeout::TakeoutLease;
use crate::transfer_lock::{transfer_lock_path, try_item_lock};
use crate::{CancelToken, EngineError, EngineHandle};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
};
use tdl_core::{Namespace, SafePath, TransferId, TransferKind};
use tokio::task::{Id, JoinError, JoinSet};

async fn resolve_planned_task_id(
    shared: &DownloadBatchShared,
    cand: &CandidateItem,
    guard: &RetryKeyGuard<'_>,
) -> Result<TransferId, EngineError> {
    if let Some(id) = cand.verify_task_id {
        return Ok(id);
    }
    // A new or unfinished transfer already has the correct deterministic ID.
    if !shared.restart
        && shared
            .engine
            .storage()
            .get_task(cand.det_id)
            .await?
            .is_none_or(|task| !task.state.is_terminal())
    {
        return Ok(cand.det_id);
    }
    if !shared.overwrite {
        let path = cand.final_path.clone();
        let exists = tokio::task::spawn_blocking(move || std::fs::symlink_metadata(path))
            .await
            .map_err(|e| EngineError::Io(e.to_string()))?;
        match exists {
            Ok(_) if cand.reviewed.is_some() => {
                return Err(super::ReviewedDestination::appeared(&cand.final_path));
            }
            Ok(_) => return Err(destination_exists_error(&cand.final_path)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    if shared.restart {
        guard
            .prepare_restart(
                &shared.namespace,
                TransferKind::Download,
                Some(&cand.final_path),
            )
            .await?;
        return Ok(cand.det_id);
    }
    guard
        .retry_id(&shared.namespace, TransferKind::Download, |t| {
            matches_retry(t, &cand.media, &cand.final_path, shared.rewrite.is_some())
        })
        .await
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

type BatchResult = Result<KernelDownloadResult, EngineError>;
type InFlight = HashMap<Id, (usize, usize, String)>;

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

type ReviewedParents = BTreeMap<PathBuf, (PathBuf, Arc<super::ReviewedDestination>)>;

// Collect the missing suffix of each approved parent, including -d itself.
fn pending_directories(
    parents: &ReviewedParents,
    cancel: &CancelToken,
) -> Result<BTreeSet<PathBuf>, EngineError> {
    let mut dirs = BTreeSet::new();
    for parent in parents.keys() {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        for dir in parent.ancestors() {
            if dirs.contains(dir) || dir.try_exists()? {
                break;
            }
            dirs.insert(dir.to_owned());
        }
    }
    Ok(dirs)
}

fn create_and_sync_directories(
    base: &Path,
    parents: ReviewedParents,
    dirs: &BTreeSet<PathBuf>,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    for (parent, (relative, reviewed)) in parents {
        if !dirs.contains(&parent) {
            continue;
        }
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        reviewed.verify_path(&SafePath::preview_contained(base, &relative)?)?;
        let path = SafePath::resolve_contained_or_create_base(base, &relative)?;
        reviewed.verify_path(path.as_path())?;
        path.create_parent_dirs_checked()?;
        path.reverify()?;
    }
    // Each entry belongs to its parent, including the first existing
    // ancestor. Flush shared parents once, children before parents.
    let to_sync: BTreeSet<_> = dirs.iter().filter_map(|dir| dir.parent()).collect();
    for parent in to_sync.into_iter().rev() {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        tdl_storage::sync_directory(parent)
            .map_err(|err| EngineError::from_io_with_path(parent.display().to_string(), err))?;
    }
    Ok(())
}

pub(super) async fn prepare_checked_directories(
    engine: &EngineHandle,
    base: &Path,
    planned: &[CandidateItem],
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    const DIR_SYNC: &str = "dl_dir_sync:";
    if planned.is_empty() {
        return Ok(());
    }
    let mut parents = ReviewedParents::new();
    for item in planned {
        let parent = item.final_path.parent().expect("download parent");
        parents.entry(parent.to_owned()).or_insert_with(|| {
            (
                item.rel_path.clone(),
                item.reviewed.clone().expect("checked destination"),
            )
        });
    }
    let token = cancel.clone();
    let (mut dirs, parents) = tokio::task::spawn_blocking(move || {
        let dirs = pending_directories(&parents, &token)?;
        Ok::<_, EngineError>((dirs, parents))
    })
    .await
    .map_err(|e| EngineError::Io(e.to_string()))??;
    // Observe names first. Another process must have logged a newly
    // visible directory before creating it, or already synced its parent.
    let storage = engine.storage();
    let pending = storage
        .filter_app_metadata_prefix(DIR_SYNC, |key, _| {
            tdl_storage::decode_path(key.strip_prefix(DIR_SYNC)?).ok()
        })
        .await?;
    dirs.extend(pending.into_iter().filter(|dir| {
        dir.parent().is_some()
            && parents
                .range::<PathBuf, _>(dir..)
                .next()
                .is_some_and(|(parent, _)| parent.starts_with(dir))
    }));
    if dirs.is_empty() {
        return Ok(());
    }

    // Mark the entire chain before mkdir. A later batch may take over the
    // same name, so only acknowledge records written by this attempt.
    let generation = TransferId::new().to_string();
    let keys: Vec<_> = dirs
        .iter()
        .map(|dir| format!("{DIR_SYNC}{}", tdl_storage::encode_path(dir)))
        .collect();
    let entries = keys
        .iter()
        .map(|key| (key.clone(), generation.clone()))
        .collect();
    storage
        .save_app_metadata_batch(entries, tdl_core::now_unix_ms())
        .await?;
    let base = base.to_owned();
    let token = cancel.clone();
    tokio::task::spawn_blocking(move || create_and_sync_directories(&base, parents, &dirs, &token))
        .await
        .map_err(|e| EngineError::Io(e.to_string()))??;
    for key in keys {
        storage.delete_app_metadata_if(&key, &generation).await?;
    }
    Ok(())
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
    // Keep dispatch metadata outside each task so a panic cannot lose its slot or receipt.
    let mut active = InFlight::with_capacity(concurrency);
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
    let mut stop_error = EngineError::Canceled;

    loop {
        while !batch_cancel.is_cancelled() && join_set.len() < concurrency {
            let Some((idx, class, item)) =
                next_item(&mut queues, dispatched, engine.pool().queue_limits())
            else {
                break;
            };
            if !delay.is_zero() && idx > 0 {
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = batch_cancel.cancelled() => break,
                }
            }

            let item_cancel = batch_cancel.clone();
            let item_key = format!("{}/{}", item.peer_id, item.msg_id);
            dispatched[class] += 1;
            let handle = join_set.spawn(run_download_item(Arc::clone(&shared), item, item_cancel));
            active.insert(handle.id(), (class, idx, item_key));
        }

        let Some(joined) = join_set.join_next_with_id().await else {
            break;
        };
        // Drain through the normal completion path. A worker can publish a
        // file before the caller cancels or while its siblings are pausing.
        match &joined {
            Ok((_, Err(err))) if err.is_canceled() => batch_cancel.cancel(),
            Ok((_, Err(err @ EngineError::Storage(_)))) if batch_cancel.is_cancelled() => {
                stop_error = err.clone();
            }
            _ => {}
        }
        finish_item(joined, &mut active, &mut dispatched, summary, first_err);
    }
    if batch_cancel.is_cancelled() {
        Err(stop_error)
    } else {
        Ok(())
    }
}

fn finish_item(
    joined: Result<(Id, BatchResult), JoinError>,
    active: &mut InFlight,
    dispatched: &mut [usize; 2],
    summary: &mut DownloadSummary,
    first_err: &mut Option<EngineError>,
) {
    let (id, result) = match joined {
        Ok(item) => item,
        Err(err) => (
            err.id(),
            Err(EngineError::Protocol(format!(
                "download failed for task: {err}"
            ))),
        ),
    };
    let (class, idx, key) = active
        .remove(&id)
        .expect("every spawned download is registered");
    dispatched[class] -= 1;
    if let Err(EngineError::PartialDownload {
        source,
        summary: published,
    }) = result
    {
        let warning = if source.is_canceled() {
            "interrupted during download sync".to_owned()
        } else {
            let warning = source.to_string();
            summary.plan_error.get_or_insert(*source);
            warning
        };
        if let Some(receipt) = &mut summary.receipt {
            for item in &published.completed {
                receipt.outcomes.push(serde_json::json!({
                    "plan_index": idx, "task_id": item.task_id, "warning": warning
                }));
            }
        }
        summary.completed.extend(published.completed);
        return;
    }
    if let Some(receipt) = &mut summary.receipt {
        receipt.outcomes.push(match &result {
            Ok(item) => serde_json::json!({"plan_index": idx, "task_id": item.task_id}),
            Err(error) => {
                let mut outcome = serde_json::json!({
                    "plan_index": idx, "source": key, "code": error.detail_code().unwrap_or("download_failed"),
                    "retryable": error.is_retryable()
                });
                if let EngineError::PlanChanged { phase, changes } = error {
                    outcome["phase"] = (*phase).into();
                    outcome["changes"] = changes.clone();
                    summary.plan_error.get_or_insert_with(|| error.clone());
                }
                outcome
            }
        });
    }
    match result {
        Ok(item) => summary.completed.push(item),
        Err(err) => record_failure(summary, first_err, key, err),
    }
}

async fn run_download_item(
    shared: Arc<DownloadBatchShared>,
    item: CandidateItem,
    item_cancel: CancelToken,
) -> Result<KernelDownloadResult, EngineError> {
    // Another process may have started or paused this retry while the item
    // was queued. Resolve it only now and hold one key through cleanup.
    let engine = &shared.engine;
    let guard = engine.acquire_retry_key(format!("{RETRY_PREFIX}{}", item.det_id), item.det_id)?;
    let _lock = if let Some(base) = transfer_lock_path(engine.storage(), engine.config()) {
        let path = base.with_file_name(format!("tdln.retry.{}.lock", item.det_id));
        let lock = tokio::task::spawn_blocking(move || try_item_lock(&path))
            .await
            .map_err(|e| EngineError::Io(e.to_string()))??;
        Some(lock.ok_or_else(|| EngineError::transfer_in_progress(item.det_id))?)
    } else {
        None
    };
    if item_cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let task_id = resolve_planned_task_id(&shared, &item, &guard).await?;
    let req = KernelDownloadRequest {
        task_id: Some(task_id),
        namespace: shared.namespace.clone(),
        media: item.media,
        base_dir: shared.base_dir.clone(),
        relative_path: item.rel_path,
        create_base_dir: item.reviewed.is_none(),
        overwrite: shared.overwrite,
        restart: shared.restart,
        pause_on_cancel: true,
        takeout: shared.takeout.clone(),
    };
    let result = engine
        .run_download_to(
            req,
            DownloadTarget::File(shared.rewrite.as_ref()),
            item.reviewed,
            item_cancel,
        )
        .await?;
    if result.sync_error.is_none() {
        guard.completed(task_id).await;
    }
    Ok(result)
}

#[cfg(test)]
#[tokio::test]
async fn panicked_download_releases_its_class_and_reports_the_source() {
    let mut tasks = JoinSet::<BatchResult>::new();
    let id = tasks.spawn(async { panic!("interrupted worker") }).id();
    let mut active = InFlight::from([(id, (1, 7, "2001/11".into()))]);
    let mut dispatched = [0, 1];
    let mut summary = DownloadSummary::default();
    let mut error = None;
    let joined = tasks.join_next_with_id().await.expect("one worker");
    finish_item(
        joined,
        &mut active,
        &mut dispatched,
        &mut summary,
        &mut error,
    );
    assert!(active.is_empty());
    assert_eq!(dispatched, [0, 0]);
    assert_eq!(summary.failed[0].0, "2001/11");
    assert!(matches!(error, Some(EngineError::Protocol(_))));
}
