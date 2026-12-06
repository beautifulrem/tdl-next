mod rewrite;
mod serve;
pub(super) mod sources;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use tdl_core::{
    ChunkBitmap, CompiledTemplate, FileTemplateContext, MediaDescriptor, Namespace, SafePath,
    TemplateRenderer, TransferId, TransferState,
};
use tdl_protocol::PeerIdKind;
use tokio::task::JoinSet;

use crate::CancelToken;
use crate::engine::{DestCollisionKey, EngineHandle, dest_collision_key};
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::scheduler::{KernelDownloadRequest, KernelDownloadResult};
use crate::services::{ext_filters, matches_ext_filters, media_display_name};
use crate::takeout::TakeoutLease;
use rewrite::{compute_dl_task_id, matches_existing_post_rewrite, maybe_rewrite_ext};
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
    final_safe: SafePath,
    det_id: TransferId,
}

#[derive(Debug)]
struct PlannedItem {
    peer_id: i64,
    msg_id: i32,
    media: MediaDescriptor,
    rel_path: PathBuf,
    final_safe: SafePath,
    task_id: TransferId,
    restart: bool,
}

pub(crate) async fn submit_download(
    engine: &EngineHandle,
    opts: DownloadOptions,
    cancel: CancelToken,
) -> Result<DownloadSummary, EngineError> {
    if opts.sources.is_empty() {
        return Err(EngineError::InvalidInput(
            "no urls or files provided".to_string(),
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

    let takeout_lease: Option<Arc<TakeoutLease>> = if opts.takeout {
        let cfg = engine.config().takeout.clone().unwrap_or_default();
        Some(Arc::new(engine.acquire_takeout(cfg, &cancel).await?))
    } else {
        None
    };

    let res = execute_download_plan(
        engine,
        &opts,
        &include_exts,
        &exclude_exts,
        &compiled_template,
        dialog_specs,
        initial_failed,
        takeout_lease.clone(),
        &cancel,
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

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
async fn execute_download_plan(
    engine: &EngineHandle,
    opts: &DownloadOptions,
    include_exts: &[String],
    exclude_exts: &[String],
    compiled_template: &CompiledTemplate,
    dialog_specs: Vec<DialogSourceSpec>,
    initial_failed: Vec<(String, String)>,
    takeout_lease: Option<Arc<TakeoutLease>>,
    cancel: &CancelToken,
) -> Result<DownloadSummary, EngineError> {
    let mut summary = DownloadSummary {
        failed: initial_failed,
        ..DownloadSummary::default()
    };

    let candidates = collect_download_candidates(
        engine,
        opts,
        include_exts,
        exclude_exts,
        compiled_template,
        dialog_specs,
        takeout_lease.as_deref().map(TakeoutLease::id),
        &mut summary,
        cancel,
    )
    .await?;

    let (planned, mut first_err) =
        plan_download_items(engine, opts, candidates, &mut summary).await?;

    if summary.skipped_deleted > 0 {
        engine.bus().emit(EngineEvent::LogNotice {
            level: NoticeLevel::Warn,
            task_id: None,
            message: super::deleted_messages_notice(summary.skipped_deleted, &summary.deleted_ids),
        });
    }

    run_download_batch(
        engine,
        opts,
        planned,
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

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors execute_download_plan without forwarding boilerplate"
)]
async fn collect_download_candidates(
    engine: &EngineHandle,
    opts: &DownloadOptions,
    include_exts: &[String],
    exclude_exts: &[String],
    compiled_template: &CompiledTemplate,
    dialog_specs: Vec<DialogSourceSpec>,
    takeout_id: Option<tdl_protocol::TakeoutSessionId>,
    summary: &mut DownloadSummary,
    cancel: &CancelToken,
) -> Result<Vec<CandidateItem>, EngineError> {
    let mut seen_messages: HashSet<(PeerIdKind, i64, i32)> = HashSet::new();
    let mut candidates = Vec::new();
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let active_mime_filters: Vec<String> = opts
        .mime_filters
        .iter()
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect();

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
            let matches_filters = matches_ext_filters(&display_name, include_exts, exclude_exts)
                && (active_mime_filters.is_empty()
                    || active_mime_filters
                        .iter()
                        .any(|p| mime_str.to_ascii_lowercase().starts_with(p)))
                && opts
                    .min_size
                    .is_none_or(|min_sz| size_opt.is_none_or(|s| s >= min_sz))
                && opts
                    .max_size
                    .is_none_or(|max_sz| size_opt.is_none_or(|s| s <= max_sz));
            if !matches_filters {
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
            let rel_path = PathBuf::from(compiled_template.render(&ctx)?);
            let final_safe = SafePath::resolve_contained_or_create_base(&opts.dir, &rel_path)?;

            if opts.skip_same
                && matches_existing_post_rewrite(
                    &final_safe,
                    media.mime_type.as_deref(),
                    size_opt,
                    opts.rewrite_ext,
                )
            {
                summary.skipped_existing += 1;
                continue;
            }

            let msg_id = m.id;
            let media_desc = MediaDescriptor::try_from(m)?;
            let det_id =
                compute_dl_task_id(&opts.namespace, &spec.peer, msg_id, final_safe.as_path());
            candidates.push(CandidateItem {
                peer_id: spec.peer.id,
                msg_id,
                media: media_desc,
                rel_path,
                final_safe,
                det_id,
            });
        }
    }

    Ok(candidates)
}

async fn plan_download_items(
    engine: &EngineHandle,
    opts: &DownloadOptions,
    candidates: Vec<CandidateItem>,
    summary: &mut DownloadSummary,
) -> Result<(Vec<PlannedItem>, Option<EngineError>), EngineError> {
    let existing_map = if opts.restart || candidates.is_empty() {
        std::collections::HashMap::new()
    } else {
        let ids: Vec<TransferId> = candidates.iter().map(|c| c.det_id).collect();
        engine.storage().get_tasks_by_ids(&ids).await?
    };

    let mut planned = Vec::with_capacity(candidates.len());
    let mut first_err: Option<EngineError> = None;
    let mut seen_dest_paths: HashSet<DestCollisionKey> = HashSet::new();

    for cand in candidates {
        let (task_id, restart) = if opts.restart {
            (cand.det_id, true)
        } else if let Some(existing) = existing_map.get(&cand.det_id) {
            if existing.state.is_terminal() {
                if opts.overwrite || !cand.final_safe.as_path().exists() {
                    (TransferId::new(), false)
                } else {
                    let err = EngineError::InvalidInput(format!(
                        "destination '{}' already exists; pass --skip-same to skip matching files or \
                         --overwrite to replace it",
                        cand.final_safe.as_path().display()
                    ));
                    summary
                        .failed
                        .push((format!("{}/{}", cand.peer_id, cand.msg_id), err.to_string()));
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
            } else {
                (cand.det_id, false)
            }
        } else {
            (cand.det_id, false)
        };

        if !seen_dest_paths.insert(dest_collision_key(cand.final_safe.as_path())) {
            let err = EngineError::InvalidInput(format!(
                "duplicate destination '{}' in download batch; include '{{{{ .MessageID }}}}' in template",
                cand.final_safe.as_path().display()
            ));
            summary
                .failed
                .push((format!("{}/{}", cand.peer_id, cand.msg_id), err.to_string()));
            if first_err.is_none() {
                first_err = Some(err);
            }
            continue;
        }

        planned.push(PlannedItem {
            peer_id: cand.peer_id,
            msg_id: cand.msg_id,
            media: cand.media,
            rel_path: cand.rel_path,
            final_safe: cand.final_safe,
            task_id,
            restart,
        });
    }

    Ok((planned, first_err))
}

async fn run_download_batch(
    engine: &EngineHandle,
    opts: &DownloadOptions,
    planned: Vec<PlannedItem>,
    takeout_lease: Option<Arc<TakeoutLease>>,
    summary: &mut DownloadSummary,
    first_err: &mut Option<EngineError>,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    let concurrency = engine.config().app.limit.clamp(1, 64);
    let delay = engine.config().app.delay;
    let rewrite_lock = Arc::new(StdMutex::new(()));
    let mut join_set: JoinSet<(String, Result<KernelDownloadResult, EngineError>)> = JoinSet::new();
    let mut planned = planned.into_iter().enumerate();
    // Stops the items still running when the batch is canceled, without canceling the caller.
    let batch_cancel = cancel.child_token();

    loop {
        while join_set.len() < concurrency {
            let Some((idx, item)) = planned.next() else {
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

            let eng = engine.clone();
            let ns = opts.namespace.clone();
            let base_dir = opts.dir.clone();
            let overwrite = opts.overwrite;
            let rewrite_ext = opts.rewrite_ext;
            let rewrite_lock = Arc::clone(&rewrite_lock);
            let lease = takeout_lease.clone();
            let item_cancel = batch_cancel.clone();
            let item_key = format!("{}/{}", item.peer_id, item.msg_id);

            join_set.spawn(async move {
                let res = run_download_item(
                    eng,
                    ns,
                    base_dir,
                    overwrite,
                    rewrite_ext,
                    rewrite_lock,
                    lease,
                    item,
                    item_cancel,
                )
                .await;
                (item_key, res)
            });
        }

        let Some(joined) = join_set.join_next().await else {
            break;
        };
        match joined {
            Ok((_, Ok(res))) => summary.completed.push(res),
            Ok((_, Err(EngineError::Canceled))) => {
                return Err(cancel_batch(&batch_cancel, &mut join_set).await);
            }
            Ok((key, Err(err))) => {
                summary.failed.push((key, err.to_string()));
                if first_err.is_none() {
                    *first_err = Some(err);
                }
            }
            Err(join_err) => {
                let msg = join_err.to_string();
                summary.failed.push(("task".to_string(), msg.clone()));
                if first_err.is_none() {
                    *first_err = Some(EngineError::Protocol(format!(
                        "download failed for task: {msg}"
                    )));
                }
            }
        }
    }

    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "task spawn closure forwards owned per-item download parameters"
)]
async fn run_download_item(
    eng: EngineHandle,
    ns: Namespace,
    base_dir: PathBuf,
    overwrite: bool,
    rewrite_ext: bool,
    rewrite_lock: Arc<StdMutex<()>>,
    lease: Option<Arc<TakeoutLease>>,
    item: PlannedItem,
    item_cancel: CancelToken,
) -> Result<KernelDownloadResult, EngineError> {
    let req = KernelDownloadRequest {
        task_id: Some(item.task_id),
        namespace: ns,
        media: item.media,
        base_dir: base_dir.clone(),
        relative_path: item.rel_path,
        create_base_dir: true,
        overwrite,
        restart: item.restart,
        pause_on_cancel: true,
        takeout: lease,
    };
    let mut dl_res = eng.run_download(req, item_cancel).await?;
    if !rewrite_ext {
        return Ok(dl_res);
    }

    let final_safe = item.final_safe;
    let dl_dest = dl_res.destination.clone();
    let rewrite_res = tokio::task::spawn_blocking(move || {
        let _guard = rewrite_lock.lock().unwrap_or_else(|e| e.into_inner());
        match maybe_rewrite_ext(&base_dir, &final_safe, &dl_dest, overwrite) {
            Ok(new_dest) => Ok(new_dest),
            Err(err) => {
                if let Ok(meta) = std::fs::symlink_metadata(&dl_dest)
                    && !meta.file_type().is_symlink()
                    && meta.is_file()
                {
                    let _ = std::fs::remove_file(&dl_dest);
                }
                Err(err)
            }
        }
    })
    .await
    .map_err(|e| EngineError::Io(format!("rewrite-ext task panicked: {e}")))
    .and_then(|res| res);

    match rewrite_res {
        Ok(new_dest) => {
            if new_dest != dl_res.destination {
                if let Ok(Some(mut task)) = eng.storage().get_task(dl_res.task_id).await {
                    task.destination = Some(new_dest.clone());
                    let _ = eng.storage().upsert_task(&task).await;
                }
                dl_res.destination = new_dest;
            }
            Ok(dl_res)
        }
        Err(err) => {
            if let Ok(Some(mut task)) = eng.storage().get_task(dl_res.task_id).await {
                let prev = task.state;
                task.state = TransferState::Failed;
                task.destination = None;
                task.last_error = Some(err.to_string());
                task.bitmap = ChunkBitmap::new(task.bitmap.total_size());
                let _ = eng.storage().upsert_task(&task).await;
                if prev != TransferState::Failed {
                    eng.bus().emit(EngineEvent::TaskStateChanged {
                        task_id: dl_res.task_id,
                        from: Some(prev),
                        to: TransferState::Failed,
                        reason: Some(err.to_string()),
                        at_ms: crate::scheduler::now_unix_ms(),
                    });
                }
            }
            eng.bus().emit(EngineEvent::Error {
                task_id: Some(dl_res.task_id),
                message: err.to_string(),
                retryable: err.is_retryable(),
            });
            Err(err)
        }
    }
}

/// Cancels the items still running and waits for each to persist its paused state, instead of
/// aborting them mid-transfer.
async fn cancel_batch<T: 'static>(
    batch_cancel: &CancelToken,
    join_set: &mut JoinSet<T>,
) -> EngineError {
    batch_cancel.cancel();
    while join_set.join_next().await.is_some() {}
    EngineError::Canceled
}
