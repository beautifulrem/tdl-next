use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tdl_core::{
    CompiledTemplate, ExportStreamParser, FileTemplateContext, LinkTarget, MediaDescriptor,
    MessageSourceInput, Namespace, SafePath, TemplateRenderer, TransferId, parse_message_source,
};
use tdl_protocol::{MessageSummary, PeerIdKind, PeerRefData};
use tokio::task::JoinSet;

use crate::cancel::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::scheduler::{KernelDownloadRequest, KernelDownloadResult};
use crate::serve_stream::{ServeAllowlist, ServeMediaEntry};
use crate::services::{
    deterministic_transfer_id, expand_grouped_messages, matches_ext_filters, media_display_name,
    normalize_ext_filters, peer_kind_tag, retry_on_flood,
};
use crate::takeout::TakeoutLease;

use super::mime;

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

#[derive(Debug, Clone)]
struct PlannedItem {
    peer: PeerRefData,
    msg: MessageSummary,
    media: MediaDescriptor,
    rel_path: PathBuf,
    final_safe: SafePath,
    task_id: TransferId,
    restart: bool,
}

#[derive(Debug, Clone)]
struct DialogSourceSpec {
    peer: PeerRefData,
    items: Vec<(i32, bool)>, // (msg_id, single_flag)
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
    let include_exts = normalize_ext_filters(&opts.include_exts);
    let exclude_exts = normalize_ext_filters(&opts.exclude_exts);
    if !include_exts.is_empty() && !exclude_exts.is_empty() {
        return Err(EngineError::InvalidInput(
            "conflicting flags: --include and --exclude cannot be used together".to_string(),
        ));
    }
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

    let dialog_specs = collect_download_sources(engine, &opts.sources, &cancel).await?;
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

#[allow(clippy::too_many_arguments)]
async fn execute_download_plan(
    engine: &EngineHandle,
    opts: &DownloadOptions,
    include_exts: &[String],
    exclude_exts: &[String],
    compiled_template: &CompiledTemplate,
    dialog_specs: Vec<DialogSourceSpec>,
    takeout_lease: Option<Arc<TakeoutLease>>,
    cancel: &CancelToken,
) -> Result<DownloadSummary, EngineError> {
    struct CandidateItem {
        peer: PeerRefData,
        msg: MessageSummary,
        media: MediaDescriptor,
        rel_path: PathBuf,
        final_safe: SafePath,
        det_id: TransferId,
    }

    let mut summary = DownloadSummary::default();
    let mut seen_messages: HashSet<(PeerIdKind, i64, i32)> = HashSet::new();
    let mut candidates: Vec<CandidateItem> = Vec::new();
    let mut planned: Vec<PlannedItem> = Vec::new();
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    for spec in dialog_specs {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        // Preserve single flag per message ID; sort deterministically asc or desc.
        let mut single_by_id: BTreeMap<i32, bool> = BTreeMap::new();
        for (id, single) in spec.items {
            single_by_id
                .entry(id)
                .and_modify(|s| *s = *s && single)
                .or_insert(single);
        }
        let mut req_ids: Vec<i32> = single_by_id.keys().copied().collect();
        if opts.desc {
            req_ids.reverse();
        }

        for chunk in req_ids.chunks(100) {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let fetched = retry_on_flood(engine, cancel, || {
                engine.backend().get_messages(&spec.peer, chunk)
            })
            .await?;
            let by_id: BTreeMap<i32, MessageSummary> =
                fetched.into_iter().map(|m| (m.id, m)).collect();

            for &req_id in chunk {
                let Some(msg) = by_id.get(&req_id).cloned() else {
                    summary.skipped_deleted += 1;
                    summary
                        .deleted_ids
                        .push(format!("{}/{}", spec.peer.id, req_id));
                    continue;
                };

                let is_single = single_by_id.get(&req_id).copied().unwrap_or(false);
                let mut group_msgs = if opts.group && !is_single && msg.grouped_id.is_some() {
                    let mut expanded = expand_grouped_messages(
                        engine,
                        &spec.peer,
                        &msg,
                        takeout_lease.as_deref().map(TakeoutLease::id),
                        cancel,
                    )
                    .await?;
                    if opts.desc {
                        expanded.reverse();
                    }
                    expanded
                } else {
                    vec![msg]
                };

                for m in group_msgs.drain(..) {
                    if !seen_messages.insert((spec.peer.kind, spec.peer.id, m.id)) {
                        continue;
                    }
                    if m.media.is_none() {
                        summary.skipped_filtered += 1;
                        continue;
                    }
                    let display_name = media_display_name(&m);
                    if !matches_ext_filters(&display_name, include_exts, exclude_exts) {
                        summary.skipped_filtered += 1;
                        continue;
                    }
                    let mime_str = m
                        .media
                        .as_ref()
                        .and_then(|med| med.mime_type.as_deref())
                        .unwrap_or("application/octet-stream");
                    if !opts.mime_filters.is_empty()
                        && !opts.mime_filters.iter().any(|pat| {
                            let p = pat.trim().to_ascii_lowercase();
                            mime_str.to_ascii_lowercase().starts_with(&p)
                        })
                    {
                        summary.skipped_filtered += 1;
                        continue;
                    }
                    let size_opt = m.media.as_ref().and_then(|med| med.size);
                    if let Some(min_sz) = opts.min_size
                        && size_opt.is_some_and(|s| s < min_sz)
                    {
                        summary.skipped_filtered += 1;
                        continue;
                    }
                    if let Some(max_sz) = opts.max_size
                        && size_opt.is_some_and(|s| s > max_sz)
                    {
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
                    let rendered = compiled_template.render(&ctx)?;
                    let rel_path = PathBuf::from(&rendered);
                    let final_safe =
                        SafePath::resolve_contained_or_create_base(&opts.dir, &rel_path)?;

                    if opts.skip_same
                        && matches_existing_post_rewrite(
                            &final_safe,
                            m.media.as_ref().and_then(|med| med.mime_type.as_deref()),
                            size_opt,
                            opts.rewrite_ext,
                        )?
                    {
                        summary.skipped_existing += 1;
                        continue;
                    }

                    let media_desc = MediaDescriptor::try_from(m.clone())?;
                    let det_id =
                        compute_dl_task_id(&opts.namespace, &spec.peer, m.id, final_safe.as_path());
                    candidates.push(CandidateItem {
                        peer: spec.peer.clone(),
                        msg: m,
                        media: media_desc,
                        rel_path,
                        final_safe,
                        det_id,
                    });
                }
            }
        }
    }

    let existing_map = if opts.restart || candidates.is_empty() {
        std::collections::HashMap::new()
    } else {
        let ids: Vec<TransferId> = candidates.iter().map(|c| c.det_id).collect();
        engine.storage().get_tasks_by_ids(&ids).await?
    };

    let mut first_err: Option<EngineError> = None;
    let mut seen_dest_paths: HashSet<PathBuf> = HashSet::new();

    for cand in candidates {
        let (task_id, restart) = if opts.restart {
            (cand.det_id, true)
        } else if let Some(existing) = existing_map.get(&cand.det_id) {
            if existing.state.is_terminal() {
                if opts.overwrite || !cand.final_safe.as_path().exists() {
                    (TransferId::new(), false)
                } else if opts.skip_same {
                    summary.skipped_existing += 1;
                    continue;
                } else {
                    let err = EngineError::InvalidInput(format!(
                        "destination '{}' already exists and overwrite is disabled",
                        cand.final_safe.as_path().display()
                    ));
                    summary
                        .failed
                        .push((format!("{}/{}", cand.peer.id, cand.msg.id), err.to_string()));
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

        if !seen_dest_paths.insert(cand.final_safe.as_path().to_path_buf()) {
            let err = EngineError::InvalidInput(format!(
                "duplicate destination '{}' in download batch; include '{{{{ .MessageID }}}}' in template",
                cand.final_safe.as_path().display()
            ));
            summary
                .failed
                .push((format!("{}/{}", cand.peer.id, cand.msg.id), err.to_string()));
            if first_err.is_none() {
                first_err = Some(err);
            }
            continue;
        }

        planned.push(PlannedItem {
            peer: cand.peer,
            msg: cand.msg,
            media: cand.media,
            rel_path: cand.rel_path,
            final_safe: cand.final_safe,
            task_id,
            restart,
        });
    }

    if summary.skipped_deleted > 0 {
        let preview = if summary.deleted_ids.len() <= 5 {
            summary.deleted_ids.join(", ")
        } else {
            format!(
                "{} ... and {} more",
                summary.deleted_ids[..5].join(", "),
                summary.deleted_ids.len() - 5
            )
        };
        engine.bus().emit(EngineEvent::LogNotice {
            level: NoticeLevel::Warn,
            task_id: None,
            message: format!(
                "{} message(s) were skipped because they were deleted: [{}]",
                summary.skipped_deleted, preview
            ),
        });
    }

    let concurrency = engine.config().app.limit.clamp(1, 64);
    let delay = engine.config().app.delay;
    let mut join_set: JoinSet<(String, Result<KernelDownloadResult, EngineError>)> = JoinSet::new();
    let mut idx = 0usize;

    while idx < planned.len() || !join_set.is_empty() {
        while join_set.len() < concurrency && idx < planned.len() {
            if cancel.is_cancelled() {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                return Err(EngineError::Canceled);
            }
            let item = planned[idx].clone();
            idx += 1;

            if !delay.is_zero() && idx > 1 {
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = cancel.cancelled() => {
                        join_set.abort_all();
                        while join_set.join_next().await.is_some() {}
                        return Err(EngineError::Canceled);
                    }
                }
            }

            let eng = engine.clone();
            let ns = opts.namespace.clone();
            let base_dir = opts.dir.clone();
            let overwrite = opts.overwrite;
            let rewrite_ext = opts.rewrite_ext;
            let lease = takeout_lease.clone();
            let item_cancel = cancel.child_token();
            let item_key = format!("{}/{}", item.peer.id, item.msg.id);

            join_set.spawn(async move {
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
                let res = match eng.run_download(req, item_cancel).await {
                    Ok(mut dl_res) => {
                        if rewrite_ext {
                            match maybe_rewrite_ext(
                                &base_dir,
                                &item.final_safe,
                                &dl_res.destination,
                                overwrite,
                                dl_res.mtime,
                            ) {
                                Ok(new_dest) => dl_res.destination = new_dest,
                                Err(err) => {
                                    // Remove orphaned pre-rewrite file so it cannot poison subsequent
                                    // --rewrite-ext --skip-same --overwrite runs.
                                    if let Ok(meta) = std::fs::symlink_metadata(&dl_res.destination)
                                        && !meta.file_type().is_symlink()
                                        && meta.is_file()
                                    {
                                        let _ = std::fs::remove_file(&dl_res.destination);
                                    }
                                    return (item_key, Err(err));
                                }
                            }
                        }
                        Ok(dl_res)
                    }
                    Err(err) => Err(err),
                };
                (item_key, res)
            });
        }

        if let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((_, Ok(res))) => summary.completed.push(res),
                Ok((_, Err(EngineError::Canceled))) => {
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    return Err(EngineError::Canceled);
                }
                Ok((key, Err(err))) => {
                    summary.failed.push((key, err.to_string()));
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                Err(join_err) => {
                    let msg = join_err.to_string();
                    summary.failed.push(("task".to_string(), msg.clone()));
                    if first_err.is_none() {
                        first_err = Some(EngineError::Protocol(format!(
                            "download failed for task: {msg}"
                        )));
                    }
                }
            }
        }
    }

    if summary.completed.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }

    Ok(summary)
}

/// Resolved HTTP serve session containing allowlisted entries and an optional active takeout lease.
#[derive(Debug)]
pub struct ServeSession {
    pub allowlist: ServeAllowlist,
    pub entries: Vec<ServeMediaEntry>,
    pub takeout_lease: Option<TakeoutLease>,
}

/// Resolves `dl` sources into a [`ServeSession`] (retaining any active [`TakeoutLease`]).
pub(crate) async fn prepare_serve_session(
    engine: &EngineHandle,
    sources: &[String],
    takeout: bool,
    cancel: &CancelToken,
) -> Result<ServeSession, EngineError> {
    if sources.is_empty() {
        return Err(EngineError::InvalidInput(
            "no urls or files provided for serve".to_string(),
        ));
    }

    let dialog_specs = collect_download_sources(engine, sources, cancel).await?;
    if dialog_specs.is_empty() {
        return Err(EngineError::InvalidInput(
            "you must specify at least one message for serve".to_string(),
        ));
    }

    let takeout_lease: Option<TakeoutLease> = if takeout {
        let cfg = engine.config().takeout.clone().unwrap_or_default();
        Some(engine.acquire_takeout(cfg, cancel).await?)
    } else {
        None
    };

    let mut entries = Vec::new();
    let mut seen: HashSet<(i64, i32)> = HashSet::new();
    let mut skipped_unknown_size = 0usize;
    let res: Result<(), EngineError> = async {
        for spec in dialog_specs {
            let ids: Vec<i32> = spec.items.iter().map(|(id, _)| *id).collect();
            for chunk in ids.chunks(100) {
                if cancel.is_cancelled() {
                    return Err(EngineError::Canceled);
                }
                let msgs = retry_on_flood(engine, cancel, || {
                    engine.backend().get_messages(&spec.peer, chunk)
                })
                .await?;
                for msg in msgs {
                    if msg.media.is_none() || !seen.insert((spec.peer.id, msg.id)) {
                        continue;
                    }
                    let Some(total_size) = msg.media.as_ref().and_then(|m| m.size) else {
                        skipped_unknown_size += 1;
                        engine.bus().emit(EngineEvent::LogNotice {
                            level: NoticeLevel::Warn,
                            task_id: None,
                            message: format!(
                                "skipping message {}/{} in serve because media byte size is unknown",
                                spec.peer.id, msg.id
                            ),
                        });
                        continue;
                    };
                    let file_name = media_display_name(&msg);
                    let mime_type = msg
                        .media
                        .as_ref()
                        .and_then(|m| m.mime_type.clone())
                        .unwrap_or_else(|| "application/octet-stream".to_string());
                    let mtime = Some(i64::from(msg.date));
                    let media = MediaDescriptor::try_from(msg.clone())?;
                    entries.push(ServeMediaEntry {
                        dialog_id: spec.peer.id,
                        message_id: msg.id,
                        file_name,
                        mime_type,
                        total_size,
                        mtime,
                        media,
                    });
                }
            }
        }
        if entries.is_empty() && skipped_unknown_size > 0 {
            return Err(EngineError::InvalidInput(
                "no streamable media with known byte size found for serve".to_string(),
            ));
        }
        Ok(())
    }
    .await;

    if let Err(err) = res {
        if let Some(lease) = takeout_lease {
            let _ = lease.finish(false).await;
        }
        return Err(err);
    }

    entries.sort_by_key(|e| (e.dialog_id, e.message_id));
    let allowlist = ServeAllowlist::new(entries.clone());
    Ok(ServeSession {
        allowlist,
        entries,
        takeout_lease,
    })
}

/// Resolves `dl` sources into a strict [`ServeAllowlist`] and [`ServeMediaEntry`] list for `tdl-serve`.
pub(crate) async fn prepare_serve_stream(
    engine: &EngineHandle,
    sources: &[String],
    takeout: bool,
    cancel: &CancelToken,
) -> Result<(ServeAllowlist, Vec<ServeMediaEntry>), EngineError> {
    let session = prepare_serve_session(engine, sources, takeout, cancel).await?;
    if let Some(lease) = session.takeout_lease {
        let _ = lease.finish(true).await;
    }
    Ok((session.allowlist, session.entries))
}

type GroupedDialogSources = BTreeMap<(i64, u8), (PeerRefData, Vec<(i32, bool)>)>;

async fn collect_download_sources(
    engine: &EngineHandle,
    sources: &[String],
    cancel: &CancelToken,
) -> Result<Vec<DialogSourceSpec>, EngineError> {
    let mut grouped: GroupedDialogSources = BTreeMap::new();

    for raw in sources {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        match parse_message_source(raw)? {
            MessageSourceInput::Link(link) => {
                let mut peer = retry_on_flood(engine, cancel, || {
                    engine.backend().resolve_peer(&link.target)
                })
                .await?;
                let msg_id = if let Some(comment_id) = link.comment_id {
                    peer =
                        retry_on_flood(engine, cancel, || engine.backend().get_linked_chat(&peer))
                            .await?
                            .ok_or_else(|| {
                                EngineError::NotFound(
                                    "channel has no linked discussion group".to_string(),
                                )
                            })?;
                    comment_id
                } else {
                    link.message_id
                };
                let key = (peer.id, peer_kind_tag(peer.kind));
                grouped
                    .entry(key)
                    .or_insert_with(|| (peer, Vec::new()))
                    .1
                    .push((msg_id, link.single));
            }
            MessageSourceInput::ExportFile(path) => {
                let p_str = path.display().to_string();
                let meta = std::fs::symlink_metadata(&path)
                    .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(EngineError::UnsafePath(format!(
                        "export file '{}' must be a regular non-symlink file",
                        path.display()
                    )));
                }
                let file =
                    File::open(&path).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
                let (chat_id, ids) =
                    ExportStreamParser::collect_message_ids(BufReader::new(file), true)?;
                if ids.is_empty() {
                    continue;
                }
                let channel_target = LinkTarget::ChannelId(chat_id);
                let peer = match retry_on_flood(engine, cancel, || {
                    engine.backend().resolve_peer(&channel_target)
                })
                .await
                {
                    Ok(p) => p,
                    Err(EngineError::NotFound(_) | EngineError::PermissionDenied(_)) => {
                        let numeric_target = LinkTarget::NumericId(chat_id);
                        retry_on_flood(engine, cancel, || {
                            engine.backend().resolve_peer(&numeric_target)
                        })
                        .await?
                    }
                    Err(err) => return Err(err),
                };
                let key = (peer.id, peer_kind_tag(peer.kind));
                let entry = grouped.entry(key).or_insert_with(|| (peer, Vec::new()));
                for id in ids {
                    entry.1.push((id, false));
                }
            }
            MessageSourceInput::Peer(p) => {
                return Err(EngineError::InvalidInput(format!(
                    "bare peer '@{p}' without a message ID cannot be downloaded directly"
                )));
            }
        }
    }

    Ok(grouped
        .into_values()
        .map(|(peer, items)| DialogSourceSpec { peer, items })
        .collect())
}

fn compute_dl_task_id(
    ns: &Namespace,
    peer: &PeerRefData,
    msg_id: i32,
    abs_path: &Path,
) -> TransferId {
    let seed = format!(
        "dl|{}|{}|{}|{}|{}",
        ns.as_str(),
        peer_kind_tag(peer.kind),
        peer.id,
        msg_id,
        abs_path.display()
    );
    deterministic_transfer_id(seed.as_bytes())
}

fn matches_existing_post_rewrite(
    final_safe: &SafePath,
    mime_hint: Option<&str>,
    expected_size: Option<u64>,
    rewrite_ext: bool,
) -> Result<bool, EngineError> {
    let exact_path = final_safe.as_path();
    if !rewrite_ext {
        return Ok(file_matches_size(exact_path, expected_size));
    }

    let Some(file_name) = exact_path.file_name().and_then(|s| s.to_str()) else {
        return Ok(file_matches_size(exact_path, expected_size));
    };
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);

    let Some(parent) = exact_path.parent() else {
        return Ok(file_matches_size(exact_path, expected_size));
    };
    if !parent.exists() {
        return Ok(false);
    }

    // 1. Check predicted extension from reported MIME type first.
    // If the predicted rewritten target already exists on disk, its size is authoritative
    // so an orphaned/stale `exact_path` cannot falsely skip --skip-same --overwrite.
    if let Some(m) = mime_hint {
        let pred_ext = mime::ext_for_mime(m);
        if !pred_ext.is_empty() {
            let candidate = parent.join(format!("{stem}{pred_ext}"));
            if candidate != exact_path && std::fs::symlink_metadata(&candidate).is_ok() {
                return Ok(file_matches_size(&candidate, expected_size));
            }
        }
    }

    if file_matches_size(exact_path, expected_size) {
        return Ok(true);
    }

    // 2. Scan sibling `<stem>.*` regular files (skipping `.part` / `.tmp`) for exact size match
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Ok(false);
    };
    let prefix = format!("{stem}.");
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.ends_with(".part") || name.ends_with(".tmp") {
            continue;
        }
        if (name == stem || name.starts_with(&prefix)) && file_matches_size(&p, expected_size) {
            return Ok(true);
        }
    }

    Ok(false)
}

fn file_matches_size(path: &Path, expected_size: Option<u64>) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    match expected_size {
        Some(expected) => meta.len() == expected,
        None => true,
    }
}

fn maybe_rewrite_ext(
    base_dir: &Path,
    final_safe: &SafePath,
    downloaded_path: &Path,
    overwrite: bool,
    mtime_unix: Option<i32>,
) -> Result<PathBuf, EngineError> {
    let prefix = mime::sniff_file_prefix(downloaded_path)?;
    let hint_name = downloaded_path.file_name().and_then(|s| s.to_str());
    let (_mime, detected_ext) = mime::detect_mime_and_ext(&prefix, hint_name);
    if detected_ext.is_empty() {
        return Ok(downloaded_path.to_path_buf());
    }

    let current_ext = downloaded_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    if current_ext == detected_ext {
        return Ok(downloaded_path.to_path_buf());
    }

    let rel = final_safe.relative_path();
    let old_name = rel
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| EngineError::UnsafePath("invalid destination file name".into()))?;
    let stem = Path::new(old_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(old_name);
    let new_name = format!("{stem}{detected_ext}");
    let new_rel = match rel.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(&new_name),
        _ => PathBuf::from(&new_name),
    };

    let target_safe = SafePath::resolve_contained(base_dir, &new_rel)?;
    target_safe.reverify()?;
    final_safe.reverify()?;

    let target_p = target_safe.as_path();
    if target_p == downloaded_path {
        return Ok(downloaded_path.to_path_buf());
    }
    if !overwrite {
        match std::fs::symlink_metadata(target_p) {
            Ok(_) => {
                return Err(EngineError::InvalidInput(format!(
                    "rewrite-ext target '{}' already exists and overwrite is disabled",
                    target_p.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(EngineError::from_io_with_path(
                    target_p.display().to_string(),
                    e,
                ));
            }
        }
    }

    std::fs::rename(downloaded_path, target_p)
        .map_err(|e| EngineError::from_io_with_path(target_p.display().to_string(), e))?;

    if let Some(ts) = mtime_unix
        && ts >= 0
        && let Ok(f) = std::fs::OpenOptions::new().write(true).open(target_p)
    {
        let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(ts as u64));
    }

    Ok(target_p.to_path_buf())
}
