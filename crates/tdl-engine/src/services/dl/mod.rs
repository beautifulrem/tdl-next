mod batch;
mod preview;
pub(crate) mod rewrite;
mod serve;
pub(super) mod sources;

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use batch::run_download_batch;
use serde_json::{Value, json};
use tdl_core::{
    CompiledTemplate, FileTemplateContext, MediaDescriptor, Namespace, SafePath, TemplateRenderer,
    TransferId, TransferTask,
};
use tdl_protocol::PeerIdKind;

use crate::CancelToken;
use crate::engine::{EngineHandle, dest_collision_key};
use crate::error::EngineError;
use crate::scheduler::KernelDownloadResult;
use crate::services::plan::{PlanReceipt, TransferPlan, fingerprint};
use crate::services::{ExtensionFilter, media_display_name};
use crate::takeout::TakeoutLease;

use rewrite::{RewriteIndex, compute_dl_task_id, existing_post_rewrite};
pub use serve::ServeSession;
pub(crate) use serve::prepare_serve_session;
use sources::{DialogSourceSpec, collect_message_sources, fetch_dialog_message_groups};

const RETRY_PREFIX: &str = "dl_retry:";

/// Headless options for `EngineHandle::submit_download`.
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub expected_plan: Option<TransferPlan>,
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
            expected_plan: None,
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

pub use preview::DownloadPreviewItem;
pub(crate) use preview::ReviewedDestination;

/// Summary returned by `EngineHandle::submit_download`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloadSummary {
    pub plan: Option<TransferPlan>,
    pub receipt: Option<PlanReceipt>,
    /// First plan or publication error to return with the visible files.
    pub plan_error: Option<EngineError>,
    pub takeout_warning: Option<&'static str>,
    pub completed: Vec<KernelDownloadResult>,
    pub skipped_existing: usize,
    pub skipped_filtered: usize,
    pub skipped_deleted: usize,
    pub deleted_ids: Vec<String>,
    pub failed: Vec<(String, String)>,
}

#[derive(Debug)]
struct CandidateItem {
    reviewed: Option<Arc<ReviewedDestination>>,
    verify_task_id: Option<TransferId>,
    peer_kind: &'static str,
    peer_id: i64,
    msg_id: i32,
    media: MediaDescriptor,
    rel_path: PathBuf,
    final_path: PathBuf,
    det_id: TransferId,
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
    let preflight = preview.is_some() || opts.expected_plan.is_some();
    if preflight && opts.takeout {
        return Err(EngineError::InvalidInput(
            "--takeout cannot be combined with --dry-run or --expect-plan".to_string(),
        ));
    }
    let extensions = ExtensionFilter::new(&opts.include_exts, &opts.exclude_exts)?;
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
        &engine.config().app.dl_template
    } else {
        &opts.template
    };
    let compiled_template = TemplateRenderer::compile(template_str)?;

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
        preflight,
        extensions,
        mime_filters: opts
            .mime_filters
            .iter()
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect(),
        compiled_template: &compiled_template,
    };

    let mut res = execute_download_plan(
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
        let success = res.as_ref().is_ok_and(|s| s.failed.is_empty());
        let warning = lease.finish_with_notice(success, engine.bus()).await;
        if let Ok(summary) = &mut res {
            summary.takeout_warning = warning;
        }
    }

    res
}

struct DownloadPlanCtx<'a> {
    opts: &'a DownloadOptions,
    preflight: bool,
    extensions: ExtensionFilter,
    mime_filters: Vec<String>,
    compiled_template: &'a CompiledTemplate,
}

impl DownloadPlanCtx<'_> {
    fn matches_media(&self, display_name: &str, mime_str: &str, size_opt: Option<u64>) -> bool {
        self.extensions.matches(display_name)
            && (self.mime_filters.is_empty()
                || self.mime_filters.iter().any(|p| {
                    mime_str
                        .get(..p.len())
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(p))
                }))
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

    let opts = plan_ctx.opts;
    let dry_run = preview.is_some();
    let candidates = collect_download_candidates(
        engine,
        plan_ctx,
        dialog_specs,
        takeout_lease.as_deref().map(TakeoutLease::id),
        &mut summary,
        cancel,
    )
    .await?;

    // A sniffed rewrite must also respect the files kept by --skip-same.
    let rewrite = (!dry_run && opts.rewrite_ext)
        .then(|| Arc::new(std::sync::Mutex::new(candidates.skipped.clone())));
    let _checked_locks;
    let (planned, mut first_err) = if plan_ctx.preflight {
        let (planned, checked) = candidates
            .inspect(engine, opts, summary, cancel, preview)
            .await?;
        summary = checked;
        if dry_run {
            return Ok(summary);
        }
        let expected = opts.expected_plan.as_ref().expect("checked run");
        let current = summary.plan.take().expect("download preview");
        let (receipt, locks) = expected.begin(current, engine, cancel).await?;
        _checked_locks = locks;
        summary.receipt = Some(receipt);
        batch::prepare_checked_directories(engine, &opts.dir, &planned, cancel).await?;
        (planned, None)
    } else {
        candidates.plan(None, opts.overwrite, &mut summary, cancel)?
    };

    super::emit_deleted_messages_notice(engine, summary.skipped_deleted, &summary.deleted_ids);

    let batch = run_download_batch(
        engine,
        plan_ctx.opts,
        (planned, rewrite),
        takeout_lease,
        &mut summary,
        &mut first_err,
        cancel,
    )
    .await;
    // Keep a publication error even if cancellation arrived after that
    // worker was collected or while the remaining workers were draining.
    let keep_published = summary.receipt.is_some() || summary.plan_error.is_some();
    if let Some(source) = summary.plan_error.take().or(batch.err()) {
        // Preserve the ordinary receipt when a signal interrupts sync after rename.
        let pending = summary
            .completed
            .iter()
            .any(|file| file.sync_error.is_some());
        if pending || (keep_published && !summary.completed.is_empty()) {
            return Err(EngineError::PartialDownload {
                source: Box::new(source),
                summary: Box::new(summary),
            });
        }
        return Err(source);
    }

    if summary.completed.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }

    Ok(summary)
}

/// Batch candidates plus every existing file counted as skipped by `--skip-same`, so a
/// later item in the same batch can never plan or rewrite onto an already-skipped target.
#[derive(Default)]
struct DownloadCandidates {
    items: Vec<CandidateItem>,
    skipped: BTreeSet<PathBuf>,
    skipped_items: Vec<Value>,
}

impl DownloadCandidates {
    /// Both preview and execution reserve destinations in the same order.
    /// Only previews check existence here. Execution checks again under the item lock.
    fn plan(
        self,
        mut preview: Option<&mut Vec<DownloadPreviewItem>>,
        overwrite: bool,
        summary: &mut DownloadSummary,
        cancel: &CancelToken,
    ) -> Result<(Vec<CandidateItem>, Option<EngineError>), EngineError> {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let mut seen = self.skipped;
        let mut first_err = None;
        let mut planned = Vec::with_capacity(self.items.len());
        for item in self.items {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let path = &item.final_path;
            let check = check_unique_destination(&mut seen, path).and_then(|()| {
                if let Some(items) = &mut preview {
                    items.push(item.preview(overwrite)?);
                }
                Ok(())
            });
            match check {
                Ok(()) => planned.push(item),
                Err(err) => record_failure(
                    summary,
                    &mut first_err,
                    format!("{}/{}", item.peer_id, item.msg_id),
                    err,
                ),
            }
        }
        Ok((planned, first_err))
    }
}

struct PendingDownload {
    msg_id: i32,
    media_desc: MediaDescriptor,
    rel_path: PathBuf,
}

impl PendingDownload {
    fn resolve(&self, base_dir: &Path, preview: bool) -> Result<PathBuf, EngineError> {
        if preview {
            Ok(SafePath::preview_contained(base_dir, &self.rel_path)?)
        } else {
            Ok(
                SafePath::resolve_contained_or_create_base(base_dir, &self.rel_path)?
                    .as_path()
                    .to_owned(),
            )
        }
    }

    fn into_candidate(
        self,
        ns: &Namespace,
        peer: &tdl_protocol::PeerRefData,
        final_path: PathBuf,
    ) -> CandidateItem {
        CandidateItem {
            reviewed: None,
            verify_task_id: None,
            peer_kind: peer.kind.as_str(),
            peer_id: peer.id,
            msg_id: self.msg_id,
            media: self.media_desc,
            rel_path: self.rel_path,
            det_id: compute_dl_task_id(ns, peer, self.msg_id, &final_path),
            final_path,
        }
    }
}

fn filter_messages(
    plan_ctx: &DownloadPlanCtx<'_>,
    spec: &DialogSourceSpec,
    fetched: sources::FetchedDialogGroups,
    summary: &mut DownloadSummary,
    now_secs: i64,
    mut skips: Option<&mut Vec<Value>>,
) -> Result<Vec<PendingDownload>, EngineError> {
    let kind = spec.peer.kind.as_str();
    if let Some(items) = &mut skips {
        items.extend(fetched.deleted_ids.iter().map(|source| {
            json!({
                "peer_kind": kind, "source": source, "decision": "deleted"
            })
        }));
    }
    summary.skipped_deleted += fetched.deleted_ids.len();
    summary.deleted_ids.extend(fetched.deleted_ids);

    let mut pending = Vec::new();
    for m in fetched.groups.into_iter().flatten() {
        let display_name = media_display_name(&m);
        let media = m.media.as_ref().filter(|media| {
            let mime = media
                .mime_type
                .as_deref()
                .unwrap_or("application/octet-stream");
            plan_ctx.matches_media(&display_name, mime, media.size)
        });
        let Some(media) = media else {
            if let Some(items) = &mut skips {
                items.push(json!({
                    "peer_kind": kind, "peer_id": spec.peer.id, "message_id": m.id,
                    "decision": "filtered",
                    "media_id": m.media.as_ref().map(|media| fingerprint(media.location.payload_id()))
                }));
            }
            summary.skipped_filtered += 1;
            continue;
        };

        let ctx = FileTemplateContext::from_raw(
            spec.peer.id,
            m.id,
            i64::from(m.date),
            &display_name,
            &m.text,
            media.size.unwrap_or(0),
            now_secs,
        );
        let rel_path = PathBuf::from(plan_ctx.compiled_template.render(&ctx));
        pending.push(PendingDownload {
            msg_id: m.id,
            media_desc: MediaDescriptor::try_from(m)?,
            rel_path,
        });
    }
    Ok(pending)
}

async fn collect_download_candidates(
    engine: &EngineHandle,
    plan_ctx: &DownloadPlanCtx<'_>,
    dialog_specs: Vec<DialogSourceSpec>,
    takeout_id: Option<tdl_protocol::TakeoutSessionId>,
    summary: &mut DownloadSummary,
    cancel: &CancelToken,
) -> Result<DownloadCandidates, EngineError> {
    let opts = plan_ctx.opts;
    let preview = plan_ctx.preflight;
    let mut seen_messages: HashSet<(PeerIdKind, i64, i32)> = HashSet::new();
    let mut candidates = DownloadCandidates::default();
    let publications = Arc::new(preview::pending_publications(engine, plan_ctx).await?);
    let mut dir_index = RewriteIndex::default();
    let now_secs = tdl_core::now_unix_ms() / 1000;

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
        let pending = filter_messages(
            plan_ctx,
            &spec,
            fetched,
            summary,
            now_secs,
            preview.then_some(&mut candidates.skipped_items),
        )?;

        if pending.is_empty() {
            continue;
        }

        let base_dir = opts.dir.clone();
        let namespace = opts.namespace.clone();
        let peer = spec.peer;
        let skip_same = opts.skip_same;
        let rewrite_ext = opts.rewrite_ext;
        let publications = publications.clone();
        let token = cancel.clone();
        let skipped_existing;
        (candidates, dir_index, skipped_existing) =
            tokio::task::spawn_blocking(move || -> Result<_, EngineError> {
                let mut skipped = 0;
                for item in pending {
                    if token.is_cancelled() {
                        return Err(EngineError::Canceled);
                    }
                    let final_path = item.resolve(&base_dir, preview)?;
                    let mut candidate = item.into_candidate(&namespace, &peer, final_path);
                    candidate.select_publication(&publications, rewrite_ext);
                    if skip_same
                        && candidate.verify_task_id.is_none()
                        && let Some(existing) = existing_post_rewrite(
                            &candidate.final_path,
                            candidate.media.mime_type.as_deref(),
                            candidate.media.size,
                            rewrite_ext,
                            &mut dir_index,
                        )
                    {
                        if preview {
                            candidates.skipped_items.push(candidate.skipped(&existing)?);
                        }
                        candidates
                            .skipped
                            .insert(dest_collision_key(&existing).into_path());
                        skipped += 1;
                    } else {
                        candidates.items.push(candidate);
                    }
                }
                Ok((candidates, dir_index, skipped))
            })
            .await
            .map_err(|e| {
                EngineError::Io(format!("resolve candidate paths task panicked: {e}"))
            })??;
        summary.skipped_existing += skipped_existing;
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
    }

    // Dialogs are fetched separately. Order the combined plan before
    // resolving destination conflicts so previews and execution agree.
    if opts.desc {
        candidates
            .items
            .sort_by_key(|item| std::cmp::Reverse(item.msg_id));
    }
    Ok(candidates)
}

/// Destinations claimed by one `submit_download` batch, consulted under `--rewrite-ext` so a
/// rewritten name cannot collide with another item's final or rewritten target.
pub(crate) type BatchDestinations = Arc<std::sync::Mutex<BTreeSet<PathBuf>>>;

pub(crate) enum DownloadTarget<'a> {
    File(Option<&'a BatchDestinations>),
    CloneStage,
}

// A file reference or DC can change between attempts. Match the selected
// rendition and the original name, including an extension sniffed on disk.
fn matches_retry(
    task: &TransferTask,
    media: &MediaDescriptor,
    planned: &Path,
    rewrite: bool,
) -> bool {
    task.destination.as_deref().is_none_or(|path| {
        path == planned || (rewrite && rewrite::is_rewritten_destination(planned, path))
    }) && task.media.as_ref().is_some_and(|stored| {
        stored.origin == media.origin && stored.location.payload_id() == media.location.payload_id()
    })
}

/// A retry can reset an incomplete transfer after a size change. A
/// verification-only plan must describe the bytes already published.
pub(crate) fn matches_publication(
    task: &TransferTask,
    media: &MediaDescriptor,
    planned: &Path,
    rewrite: bool,
) -> bool {
    task.bitmap.is_complete()
        && media
            .size
            .is_none_or(|size| size == task.bitmap.total_size())
        && matches_retry(task, media, planned, rewrite)
}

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
            preflight: false,
            extensions: ExtensionFilter::All,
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
