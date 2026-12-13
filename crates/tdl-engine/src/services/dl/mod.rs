pub(crate) mod rewrite;
mod serve;
pub(super) mod sources;

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tdl_core::{
    CompiledTemplate, FileTemplateContext, MediaDescriptor, Namespace, SafePath, TemplateRenderer,
    TransferId, TransferKind,
};
use tdl_protocol::PeerIdKind;
use tokio::task::JoinSet;

use crate::CancelToken;
use crate::engine::{EngineHandle, RetryKeyGuard, dest_collision_key};
use crate::error::EngineError;
use crate::scheduler::{
    KernelDownloadRequest, KernelDownloadResult, now_unix_ms, same_download_payload,
};
use crate::services::{
    ext_filters, matches_ext_filters, media_display_name, prepare_restart_for_det_id,
    resolve_tracked_retry_id,
};
use crate::takeout::TakeoutLease;
use crate::transfer_lock::{transfer_lock_path, try_item_lock};
use rewrite::{RewriteIndex, compute_dl_task_id, existing_post_rewrite};
pub use serve::ServeSession;
pub(crate) use serve::prepare_serve_session;
use sources::{DialogSourceSpec, collect_message_sources, fetch_dialog_message_groups};

/// Headless options for `EngineHandle::submit_download`.
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub namespace: Namespace,
    pub dir: PathBuf,
    pub template: String,
    pub sources: Vec<String>,
    pub include_exts: Vec<String>,
    pub exclude_exts: Vec<String>,
    pub mime_filters: Vec<String>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    pub rewrite_ext: bool,
    pub skip_same: bool,
    pub desc: bool,
    pub takeout: bool,
    pub group: bool,
    pub continue_resume: bool,
    pub restart: bool,
    pub overwrite: bool,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            namespace: Namespace::default(),
            dir: PathBuf::from("downloads"),
            template: String::new(),
            sources: Vec::new(),
            include_exts: Vec::new(),
            exclude_exts: Vec::new(),
            mime_filters: Vec::new(),
            min_size: None,
            max_size: None,
            rewrite_ext: false,
            skip_same: false,
            desc: false,
            takeout: false,
            group: false,
            continue_resume: false,
            restart: false,
            overwrite: false,
        }
    }
}

/// One planned download as `EngineHandle::preview_download` reports it, resolved without
/// creating directories, touching transfer storage, or fetching media chunks.
#[derive(Debug, serde::Serialize)]
pub struct DownloadPreviewItem {
    pub peer_id: i64,
    pub message_id: i32,
    #[serde(serialize_with = "crate::services::serialize_path_display")]
    pub destination: PathBuf,
    pub total_bytes: Option<u64>,
}

/// Summary returned by `EngineHandle::submit_download`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloadSummary {
    pub completed: Vec<KernelDownloadResult>,
    pub skipped_existing: usize,
    pub skipped_filtered: usize,
    pub skipped_deleted: usize,
    pub deleted_ids: Vec<String>,
    pub failed: Vec<(String, String)>,
}

#[derive(Debug)]
struct CandidateItem {
    peer_id: i64,
    msg_id: i32,
    media: MediaDescriptor,
    rel_path: PathBuf,
    final_path: PathBuf,
    det_id: TransferId,
}

fn dl_retry_key(det_id: TransferId) -> String {
    format!("dl_retry:{det_id}")
}

pub(crate) async fn submit_download(
    engine: &EngineHandle,
    opts: DownloadOptions,
    cancel: CancelToken,
    preview: Option<&mut Vec<DownloadPreviewItem>>,
) -> Result<DownloadSummary, EngineError> {
    if opts.sources.is_empty() {
        return Err(EngineError::InvalidInput(
            "no urls or files provided".to_string(),
        ));
    }
    if preview.is_some() && opts.takeout {
        return Err(EngineError::InvalidInput(
            "--takeout cannot be combined with --dry-run".to_string(),
        ));
    }
    let (include_exts, exclude_exts) = ext_filters(&opts.include_exts, &opts.exclude_exts)?;
    if opts.continue_resume && opts.restart {
        return Err(EngineError::InvalidInput(
            "conflicting flags: --continue and --restart cannot be used together".to_string(),
        ));
    }
    if let (Some(min), Some(max)) = (opts.min_size, opts.max_size)
        && min > max
    {
        return Err(EngineError::InvalidInput(format!(
            "min_size ({min}) cannot exceed max_size ({max})"
        )));
    }

    let template_str = if opts.template.trim().is_empty() {
        engine.config().app.dl_template.clone()
    } else {
        opts.template.clone()
    };
    let compiled_template = TemplateRenderer::compile(&template_str)?;

    let (dialog_specs, initial_failed) =
        collect_message_sources(engine, &opts.sources, true, true, "downloaded", &cancel).await?;
    if dialog_specs.is_empty() {
        return Err(EngineError::InvalidInput(
            "you must specify at least one message".to_string(),
        ));
    }

    let takeout_lease = engine
        .acquire_optional_takeout(opts.takeout, &cancel)
        .await?
        .map(Arc::new);
    let plan_ctx = DownloadPlanCtx {
        opts: &opts,
        include_exts: &include_exts,
        exclude_exts: &exclude_exts,
        mime_filters: opts
            .mime_filters
            .iter()
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect(),
        compiled_template: &compiled_template,
    };

    let res = execute_download_plan(
        engine,
        &plan_ctx,
        dialog_specs,
        initial_failed,
        takeout_lease.clone(),
        &cancel,
        preview,
    )
    .await;

    if let Some(arc_lease) = takeout_lease
        && let Ok(lease) = Arc::try_unwrap(arc_lease)
    {
        let _ = lease
            .finish(res.as_ref().is_ok_and(|s| s.failed.is_empty()))
            .await;
    }

    res
}

struct DownloadPlanCtx<'a> {
    opts: &'a DownloadOptions,
    include_exts: &'a [String],
    exclude_exts: &'a [String],
    mime_filters: Vec<String>,
    compiled_template: &'a CompiledTemplate,
}

impl DownloadPlanCtx<'_> {
    fn matches_media(&self, display_name: &str, mime_str: &str, size_opt: Option<u64>) -> bool {
        matches_ext_filters(display_name, self.include_exts, self.exclude_exts)
            && (self.mime_filters.is_empty()
                || self
                    .mime_filters
                    .iter()
                    .any(|p| mime_str.to_ascii_lowercase().starts_with(p)))
            && self
                .opts
                .min_size
                .is_none_or(|min_sz| size_opt.is_some_and(|s| s >= min_sz))
            && self
                .opts
                .max_size
                .is_none_or(|max_sz| size_opt.is_some_and(|s| s <= max_sz))
    }
}

fn record_failure(
    summary: &mut DownloadSummary,
    first_err: &mut Option<EngineError>,
    key: String,
    err: EngineError,
) {
    summary.failed.push((key, err.to_string()));
    if first_err.is_none() {
        *first_err = Some(err);
    }
}

async fn execute_download_plan(
    engine: &EngineHandle,
    plan_ctx: &DownloadPlanCtx<'_>,
    dialog_specs: Vec<DialogSourceSpec>,
    initial_failed: Vec<(String, String)>,
    takeout_lease: Option<Arc<TakeoutLease>>,
    cancel: &CancelToken,
    preview: Option<&mut Vec<DownloadPreviewItem>>,
) -> Result<DownloadSummary, EngineError> {
    let mut summary = DownloadSummary {
        failed: initial_failed,
        ..DownloadSummary::default()
    };

    let candidates = collect_download_candidates(
        engine,
        plan_ctx,
        dialog_specs,
        takeout_lease.as_deref().map(TakeoutLease::id),
        &mut summary,
        cancel,
        preview.is_some(),
    )
    .await?;

    // Dry-run previews stop after destination resolution: no retry keys, task rows,
    // restart bookkeeping, or downloads — destinations and conflicts are advisory only.
    // The existence checks touch the filesystem, so they run off the async executor.
    if let Some(items) = preview {
        let overwrite = plan_ctx.opts.overwrite;
        let cancel = cancel.clone();
        let (planned, summary) = tokio::task::spawn_blocking(move || {
            let planned = preview_items(candidates, overwrite, &cancel, &mut summary)?;
            Ok::<_, EngineError>((planned, summary))
        })
        .await
        .map_err(|e| EngineError::Io(format!("preview task panicked: {e}")))??;
        *items = planned;
        return Ok(summary);
    }

    let DownloadCandidates { items, skipped } = candidates;
    // A sniffed rewrite must also respect the files kept by --skip-same.
    let rewrite = plan_ctx
        .opts
        .rewrite_ext
        .then(|| Arc::new(std::sync::Mutex::new(skipped.clone())));
    let (planned, mut first_err) = plan_download_items(items, skipped, &mut summary, cancel)?;

    super::emit_deleted_messages_notice(engine, summary.skipped_deleted, &summary.deleted_ids);

    run_download_batch(
        engine,
        plan_ctx.opts,
        (planned, rewrite),
        takeout_lease,
        &mut summary,
        &mut first_err,
        cancel,
    )
    .await?;

    if summary.completed.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }

    Ok(summary)
}

/// Batch candidates plus every existing file counted as skipped by `--skip-same`, so a
/// later item in the same batch can never plan or rewrite onto an already-skipped target.
struct DownloadCandidates {
    items: Vec<CandidateItem>,
    skipped: BTreeSet<PathBuf>,
}

async fn collect_download_candidates(
    engine: &EngineHandle,
    plan_ctx: &DownloadPlanCtx<'_>,
    dialog_specs: Vec<DialogSourceSpec>,
    takeout_id: Option<tdl_protocol::TakeoutSessionId>,
    summary: &mut DownloadSummary,
    cancel: &CancelToken,
    preview: bool,
) -> Result<DownloadCandidates, EngineError> {
    let opts = plan_ctx.opts;
    let mut seen_messages: HashSet<(PeerIdKind, i64, i32)> = HashSet::new();
    let mut candidates = Vec::new();
    let mut dir_index = RewriteIndex::default();
    let mut skipped_paths = BTreeSet::new();
    let now_secs = now_unix_ms() / 1000;

    for spec in dialog_specs {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        let fetched = fetch_dialog_message_groups(
            engine,
            &spec,
            opts.desc,
            opts.group,
            takeout_id,
            &mut seen_messages,
            cancel,
        )
        .await?;
        summary.skipped_deleted += fetched.deleted_ids.len();
        summary.deleted_ids.extend(fetched.deleted_ids);

        let mut pending = Vec::new();
        for m in fetched.groups.into_iter().flatten() {
            let Some(media) = m.media.as_ref() else {
                summary.skipped_filtered += 1;
                continue;
            };
            let display_name = media_display_name(&m);
            let mime_str = media
                .mime_type
                .as_deref()
                .unwrap_or("application/octet-stream");
            let size_opt = media.size;
            if !plan_ctx.matches_media(&display_name, mime_str, size_opt) {
                summary.skipped_filtered += 1;
                continue;
            }

            let ctx = FileTemplateContext::from_raw(
                spec.peer.id,
                m.id,
                i64::from(m.date),
                &display_name,
                &m.text,
                size_opt.unwrap_or(0),
                now_secs,
            );
            let rel_path = PathBuf::from(plan_ctx.compiled_template.render(&ctx));
            let mime_hint = media.mime_type.clone();
            let msg_id = m.id;
            let media_desc = MediaDescriptor::try_from(m)?;
            pending.push((msg_id, media_desc, rel_path, mime_hint, size_opt));
        }

        if pending.is_empty() {
            continue;
        }

        let base_dir = opts.dir.clone();
        let namespace = opts.namespace.clone();
        let peer = spec.peer.clone();
        let skip_same = opts.skip_same;
        let rewrite_ext = opts.rewrite_ext;
        let (batch_candidates, skipped_existing, next_index, next_skipped) =
            tokio::task::spawn_blocking(move || -> Result<_, EngineError> {
                let mut resolved = Vec::with_capacity(pending.len());
                let mut skipped = 0usize;
                for (msg_id, media_desc, rel_path, mime_hint, size_opt) in pending {
                    let final_path = if preview {
                        SafePath::preview_contained(&base_dir, &rel_path)?
                    } else {
                        SafePath::resolve_contained_or_create_base(&base_dir, &rel_path)?
                            .as_path()
                            .to_owned()
                    };
                    if skip_same
                        && let Some(existing) = existing_post_rewrite(
                            &final_path,
                            mime_hint.as_deref(),
                            size_opt,
                            rewrite_ext,
                            &mut dir_index,
                        )
                    {
                        skipped_paths.insert(dest_collision_key(&existing).into_path());
                        skipped += 1;
                        continue;
                    }
                    let det_id = compute_dl_task_id(&namespace, &peer, msg_id, &final_path);
                    resolved.push(CandidateItem {
                        peer_id: peer.id,
                        msg_id,
                        media: media_desc,
                        rel_path,
                        final_path,
                        det_id,
                    });
                }
                Ok((resolved, skipped, dir_index, skipped_paths))
            })
            .await
            .map_err(|e| {
                EngineError::Io(format!("resolve candidate paths task panicked: {e}"))
            })??;

        dir_index = next_index;
        skipped_paths = next_skipped;
        summary.skipped_existing += skipped_existing;
        candidates.extend(batch_candidates);
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
    }

    // Dialogs are fetched separately. Order the combined plan before
    // resolving destination conflicts so previews and execution agree.
    if opts.desc {
        candidates.sort_by_key(|item| std::cmp::Reverse(item.msg_id));
    }
    Ok(DownloadCandidates {
        items: candidates,
        skipped: skipped_paths,
    })
}

fn preview_items(
    candidates: DownloadCandidates,
    overwrite: bool,
    cancel: &CancelToken,
    summary: &mut DownloadSummary,
) -> Result<Vec<DownloadPreviewItem>, EngineError> {
    let DownloadCandidates {
        items: candidates,
        skipped: mut seen,
    } = candidates;
    let mut items = Vec::with_capacity(candidates.len());
    for cand in candidates {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let destination = cand.final_path.as_path();
        let label = format!("{}/{}", cand.peer_id, cand.msg_id);
        if let Err(err) = check_unique_destination(&mut seen, destination) {
            summary.failed.push((label, err.to_string()));
            continue;
        }
        if !overwrite && destination.try_exists()? {
            summary
                .failed
                .push((label, destination_exists_error(destination).to_string()));
            continue;
        }
        items.push(DownloadPreviewItem {
            peer_id: cand.peer_id,
            message_id: cand.msg_id,
            destination: destination.to_path_buf(),
            total_bytes: cand.media.size,
        });
    }
    Ok(items)
}

/// Destinations claimed by one `submit_download` batch, consulted under `--rewrite-ext` so a
/// rewritten name cannot collide with another item's final or rewritten target.
pub(crate) type BatchDestinations = Arc<std::sync::Mutex<BTreeSet<PathBuf>>>;

pub(crate) fn check_unique_destination(
    seen: &mut BTreeSet<PathBuf>,
    path: &Path,
) -> Result<(), EngineError> {
    let key = dest_collision_key(path).into_path();
    // Paths sort by component. All descendants follow their parent together,
    // and no two previously accepted files can be ancestors of each other.
    let next = seen.range::<PathBuf, _>(&key..).next();
    if next == Some(&key) {
        return Err(duplicate_destination_error(path));
    }
    if next.is_some_and(|other| other.starts_with(&key))
        || seen
            .range::<PathBuf, _>(..&key)
            .next_back()
            .is_some_and(|other| key.starts_with(other))
    {
        return Err(EngineError::InvalidInput(format!(
            "destination '{}' creates a file/directory conflict in the download batch",
            path.display()
        )));
    }
    seen.insert(key);
    Ok(())
}

fn duplicate_destination_error(path: &Path) -> EngineError {
    EngineError::InvalidInput(format!(
        "duplicate destination '{}' in download batch; include '{{{{ .MessageID }}}}' in template",
        path.display()
    ))
}

fn destination_exists_error(path: &Path) -> EngineError {
    EngineError::InvalidInput(format!(
        "destination '{}' already exists; pass --skip-same to skip matching files or \
         --overwrite to replace it",
        path.display()
    ))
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

fn plan_download_items(
    candidates: Vec<CandidateItem>,
    mut seen_dest_paths: BTreeSet<PathBuf>,
    summary: &mut DownloadSummary,
    cancel: &CancelToken,
) -> Result<(Vec<CandidateItem>, Option<EngineError>), EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let mut first_err: Option<EngineError> = None;
    let mut planned = Vec::with_capacity(candidates.len());

    for cand in candidates {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let label = format!("{}/{}", cand.peer_id, cand.msg_id);
        if let Err(err) = check_unique_destination(&mut seen_dest_paths, cand.final_path.as_path())
        {
            record_failure(summary, &mut first_err, label, err);
            continue;
        }
        planned.push(cand);
    }
    Ok((planned, first_err))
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

async fn run_download_batch(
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
            let (small, large) = engine.pool().queue_limits();
            let limits = [small, large];
            let next = queues
                .iter()
                .enumerate()
                .filter_map(|(class, queue)| {
                    let (index, _) = queue.front()?;
                    Some((dispatched[class] >= limits[class], *index, class))
                })
                .min();
            let Some((_, idx, class)) = next else {
                break;
            };
            let (_, item) = queues[class]
                .pop_front()
                .expect("selected a nonempty queue");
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

#[cfg(test)]
#[test]
fn batch_destinations_reject_ancestors_and_descendants_in_any_order() {
    let mut names = [
        "report",
        "report-old",
        "report.png",
        "report/a/b",
        "report/a",
        "report/a/c",
        "report/ab",
        "report/a/b",
        "Report/A",
        "résumé",
        "re\u{301}sume\u{301}/a",
    ];
    for _ in 0..names.len() {
        let mut seen = BTreeSet::new();
        let mut accepted = Vec::<PathBuf>::new();
        for name in names {
            let path = Path::new(name);
            let key = dest_collision_key(path).into_path();
            let conflict = accepted
                .iter()
                .any(|p| p.starts_with(&key) || key.starts_with(p));
            assert_eq!(
                check_unique_destination(&mut seen, path).is_err(),
                conflict,
                "{name} after {accepted:?}"
            );
            if !conflict {
                accepted.push(key);
            }
        }
        assert_eq!(seen.len(), accepted.len());
        names.rotate_left(1);
    }
}

#[cfg(test)]
#[test]
fn size_filters_require_a_known_size_and_include_the_boundary() {
    let template = TemplateRenderer::compile("file.bin").expect("literal template");
    for (min_size, max_size) in [
        (None, None),
        (Some(8), None),
        (None, Some(8)),
        (Some(8), Some(8)),
    ] {
        let opts = DownloadOptions {
            min_size,
            max_size,
            ..Default::default()
        };
        let ctx = DownloadPlanCtx {
            opts: &opts,
            include_exts: &[],
            exclude_exts: &[],
            mime_filters: Vec::new(),
            compiled_template: &template,
        };
        let matches = |size| ctx.matches_media("file.bin", "application/octet-stream", size);
        assert_eq!(matches(None), min_size.is_none() && max_size.is_none());
        assert!(matches(Some(8)));
        assert_eq!(matches(Some(7)), min_size.is_none());
        assert_eq!(matches(Some(9)), max_size.is_none());
    }
}
