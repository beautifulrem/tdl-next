mod batch;
mod position;
mod preview;
mod quality;
pub(crate) mod rewrite;
mod serve;
pub(super) mod sources;

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use batch::run_download_batch;
use position::ChatPosition;
use preview::DestinationState;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use tdl_core::{
    CompiledTemplate, FileTemplateContext, MediaDescriptor, Namespace, SafePath, TemplateRenderer,
    TransferId,
};
use tdl_protocol::{DialogSummary, PeerIdKind, PeerRefData};

use crate::CancelToken;
use crate::engine::{EngineHandle, dest_collision_key};
use crate::error::EngineError;
use crate::services::plan::TransferPlan;
use crate::services::{ExtensionFilter, allowed_dir, media_display_name, retry_rpc};
use crate::takeout::TakeoutLease;

use rewrite::{RewriteIndex, compute_dl_task_id, existing_post_rewrite};
pub use serve::ServeSession;
pub(crate) use serve::prepare_serve_session;
use sources::{
    DialogSourceSpec, collect_message_sources, fetch_dialog_message_groups, resolve_chat_source,
};

/// Headless options for `EngineHandle::submit_download`.
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub namespace: Namespace,
    pub dir: PathBuf,
    pub template: String,
    pub sources: Vec<String>,
    /// Download all media of this chat instead of `sources`.
    pub chat: Option<String>,
    /// Only a forum topic of `chat`, or the comments on a channel post.
    pub topic: Option<i32>,
    /// Continue after the messages an earlier run of `chat` has seen, and retry the ones it
    /// did not finish. Implies `skip_same`.
    pub incremental: bool,
    pub include_exts: Vec<String>,
    pub exclude_exts: Vec<String>,
    pub mime_filters: Vec<String>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Prefer this version of videos that Telegram converted to several qualities, such as
    /// 720 for 720p. `None` downloads the original.
    pub video_quality: Option<u32>,
    pub rewrite_ext: bool,
    pub skip_same: bool,
    pub desc: bool,
    pub takeout: bool,
    pub group: bool,
    pub continue_resume: bool,
    pub restart: bool,
    pub overwrite: bool,
    /// Stop before transferring anything unless a fresh preview matches this plan.
    pub expected_plan: Option<TransferPlan>,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            namespace: Namespace::default(),
            dir: PathBuf::from("downloads"),
            template: String::new(),
            sources: Vec::new(),
            chat: None,
            topic: None,
            incremental: false,
            include_exts: Vec::new(),
            exclude_exts: Vec::new(),
            mime_filters: Vec::new(),
            min_size: None,
            max_size: None,
            video_quality: None,
            rewrite_ext: false,
            skip_same: false,
            desc: false,
            takeout: false,
            group: false,
            continue_resume: false,
            restart: false,
            overwrite: false,
            expected_plan: None,
        }
    }
}

pub use preview::DownloadPreviewItem;

/// A finished download and the message it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct DownloadedItem {
    #[schemars(with = "String")]
    pub task_id: TransferId,
    #[serde(serialize_with = "crate::services::serialize_path_display")]
    #[schemars(with = "String")]
    pub destination: PathBuf,
    pub total_bytes: u64,
    pub resumed_bytes: u64,
    pub peer_kind: &'static str,
    pub peer_id: i64,
    pub message_id: i32,
}

/// Summary returned by `EngineHandle::submit_download`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloadSummary {
    /// Problems that did not stop the run. They are sent to the event bus as well.
    pub warnings: Vec<&'static str>,
    pub completed: Vec<DownloadedItem>,
    /// Downloads started but stopped before every item was tried.
    pub incomplete: bool,
    pub skipped_existing: usize,
    pub skipped_filtered: usize,
    pub skipped_deleted: usize,
    pub deleted_ids: Vec<String>,
    pub failed: Vec<(String, EngineError)>,
    /// The plan a dry run produced.
    pub plan: Option<TransferPlan>,
}

#[derive(Debug)]
struct CandidateItem {
    peer_kind: &'static str,
    peer_id: i64,
    msg_id: i32,
    media: MediaDescriptor,
    rel_path: PathBuf,
    final_path: PathBuf,
    det_id: TransferId,
    /// Set by dry runs and checked runs.
    destination_state: Option<DestinationState>,
}

pub(crate) async fn submit_download(
    engine: &EngineHandle,
    mut opts: DownloadOptions,
    cancel: CancelToken,
    preview: Option<&mut Vec<DownloadPreviewItem>>,
    summary: &mut DownloadSummary,
) -> Result<(), EngineError> {
    if opts.sources.is_empty() == opts.chat.is_none() {
        return Err(EngineError::InvalidInput(
            "provide message links and export files, or one chat".to_string(),
        ));
    }
    if opts.topic.is_some() && opts.chat.is_none() {
        return Err(EngineError::InvalidInput(
            "a topic needs a chat".to_string(),
        ));
    }
    if opts.incremental && opts.chat.is_none() {
        return Err(EngineError::InvalidInput(
            "an incremental download needs a chat".to_string(),
        ));
    }
    opts.skip_same |= opts.incremental;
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

    opts.dir = allowed_dir(engine, &opts.dir).await?;

    let template_str = if opts.template.trim().is_empty() {
        &engine.config().app.dl_template
    } else {
        &opts.template
    };
    let compiled_template = TemplateRenderer::compile(template_str)?;
    if opts.expected_plan.is_some() {
        // Repointing a link given as the output directory must not move later items.
        opts.dir = tokio::task::spawn_blocking(move || SafePath::preview_base(&opts.dir))
            .await
            .map_err(|e| EngineError::Io(format!("output directory task panicked: {e}")))??;
    }

    let video_quality = match opts.video_quality {
        Some(quality) if quality::can_choose(engine, summary, &cancel).await? => Some(quality),
        _ => None,
    };
    let mut position = None;
    let (dialog_specs, failed) = match &opts.chat {
        Some(chat) => {
            let (peer, mut history) =
                resolve_chat_source(engine, chat, opts.topic, &cancel).await?;
            let mut items = Vec::new();
            if opts.incremental {
                let saved =
                    ChatPosition::load(engine, &opts, &history, preview.is_some(), &cancel).await?;
                history.min_id = saved.last_id;
                items.extend(saved.pending.iter().map(|&id| (id, true)));
                position = Some(saved);
            }
            let history = Some(history);
            let spec = DialogSourceSpec {
                peer,
                items,
                history,
            };
            (vec![spec], Vec::new())
        }
        None => {
            let verb = "downloaded directly; use --chat for the whole chat";
            collect_message_sources(engine, &opts.sources, true, true, verb, &cancel).await?
        }
    };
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
        video_quality,
        extensions,
        mime_filters: opts
            .mime_filters
            .iter()
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect(),
        compiled_template: &compiled_template,
    };

    summary.failed = failed;
    let res = execute_download_plan(
        engine,
        &plan_ctx,
        (dialog_specs, position),
        takeout_lease.clone(),
        &cancel,
        preview,
        summary,
    )
    .await;

    if let Some(arc_lease) = takeout_lease
        && let Ok(lease) = Arc::try_unwrap(arc_lease)
    {
        let success = res.is_ok() && summary.failed.is_empty();
        let warning = lease.finish_with_notice(success, engine.bus()).await;
        summary.warnings.extend(warning);
    }

    res
}

struct DownloadPlanCtx<'a> {
    opts: &'a DownloadOptions,
    /// Resolve destinations read-only and report every item, for dry runs and checked runs.
    preflight: bool,
    video_quality: Option<u32>,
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
    first_err.get_or_insert_with(|| err.clone());
    summary.failed.push((key, err));
}

async fn execute_download_plan(
    engine: &EngineHandle,
    plan_ctx: &DownloadPlanCtx<'_>,
    (dialog_specs, position): (Vec<DialogSourceSpec>, Option<ChatPosition>),
    takeout_lease: Option<Arc<TakeoutLease>>,
    cancel: &CancelToken,
    preview: Option<&mut Vec<DownloadPreviewItem>>,
    result: &mut DownloadSummary,
) -> Result<(), EngineError> {
    // Filled in again once the downloads start.
    let mut summary = std::mem::take(result);

    let mut candidates = collect_download_candidates(
        engine,
        plan_ctx,
        dialog_specs,
        takeout_lease.as_deref().map(TakeoutLease::id),
        &mut summary,
        cancel,
    )
    .await?;

    // A sniffed rewrite must also respect the files kept by --skip-same.
    let rewrite = plan_ctx
        .opts
        .rewrite_ext
        .then(|| Arc::new(std::sync::Mutex::new(candidates.skipped.clone())));
    let skipped_items = std::mem::take(&mut candidates.skipped_items);
    let newest_id = candidates.newest_id;
    let progress = position.map(|position| {
        let ids = candidates.items.iter().map(|item| item.msg_id).collect();
        (position, ids)
    });
    let (preflight, overwrite, token) =
        (plan_ctx.preflight, plan_ctx.opts.overwrite, cancel.clone());
    let (planned, mut first_err, mut summary) = tokio::task::spawn_blocking(move || {
        let (planned, err) = candidates.plan(preflight, overwrite, &mut summary, &token)?;
        Ok::<_, EngineError>((planned, err, summary))
    })
    .await
    .map_err(|e| EngineError::Io(format!("download planning task panicked: {e}")))??;

    if plan_ctx.preflight {
        let items: Vec<_> = planned.iter().map(CandidateItem::preview).collect();
        let current = summary.plan(engine, plan_ctx.opts, &items, skipped_items);
        // A dry run stops here: no retry keys, task rows, restart bookkeeping, or downloads.
        if let Some(preview) = preview {
            *preview = items;
            summary.plan = Some(current);
            *result = summary;
            return Ok(());
        }
        if let Some(expected) = &plan_ctx.opts.expected_plan {
            expected.approve(&current)?;
        }
    }

    super::emit_deleted_messages_notice(engine, summary.skipped_deleted, &summary.deleted_ids);

    summary.incomplete = true;
    *result = summary;
    let outcome = run_download_batch(
        engine,
        plan_ctx.opts,
        (planned, rewrite),
        takeout_lease,
        result,
        &mut first_err,
        cancel,
    )
    .await;
    let saved = match progress {
        Some((position, planned_ids))
            if newest_id != 0 || !position.pending.is_empty() || plan_ctx.opts.restart =>
        {
            position
                .advance(engine, newest_id, planned_ids, &result.completed)
                .await
        }
        _ => Ok(()),
    };
    outcome?;
    saved?;
    result.incomplete = false;

    if result.completed.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }

    Ok(())
}

/// Batch candidates plus every existing file counted as skipped by `--skip-same`, so a
/// later item in the same batch can never plan or rewrite onto an already-skipped target.
#[derive(Default)]
struct DownloadCandidates {
    items: Vec<CandidateItem>,
    skipped: BTreeSet<PathBuf>,
    /// The newest message of a listed chat.
    newest_id: i32,
    /// Skip decisions reported by a preflight.
    skipped_items: Vec<Value>,
}

impl DownloadCandidates {
    /// Both preview and execution reserve destinations in the same order.
    /// Only a preflight checks existence here. Execution checks again under the item lock.
    fn plan(
        self,
        preflight: bool,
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
        for mut item in self.items {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let path = &item.final_path;
            let state = if preflight {
                DestinationState::read(path)?
            } else {
                None
            };
            let err = match check_unique_destination(&mut seen, path) {
                Err(err) => err,
                Ok(()) if state.is_some() && !overwrite => destination_exists_error(path),
                Ok(()) => {
                    item.destination_state = state;
                    planned.push(item);
                    continue;
                }
            };
            record_failure(
                summary,
                &mut first_err,
                format!("{}/{}", item.peer_id, item.msg_id),
                err,
            );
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
        peer: &PeerRefData,
        final_path: PathBuf,
    ) -> CandidateItem {
        CandidateItem {
            peer_kind: peer.kind.as_str(),
            peer_id: peer.id,
            msg_id: self.msg_id,
            media: self.media_desc,
            rel_path: self.rel_path,
            det_id: compute_dl_task_id(ns, peer, self.msg_id, &final_path),
            final_path,
            destination_state: None,
        }
    }
}

fn skipped_item(decision: &str, peer: &PeerRefData, message_id: i32) -> Value {
    json!({
        "decision": decision, "peer_kind": peer.kind.as_str(),
        "peer_id": peer.id, "message_id": message_id
    })
}

/// Title of a chat for file names, or its ID when Telegram returns none. `dialogs` keeps the
/// account's chat list for the next call.
async fn dialog_title(
    engine: &EngineHandle,
    peer: &PeerRefData,
    dialogs: &mut Vec<DialogSummary>,
    cancel: &CancelToken,
) -> Result<String, EngineError> {
    let dialog = if peer.kind == PeerIdKind::Channel {
        retry_rpc(engine, None, cancel, || {
            engine.backend().get_channel_summary(peer)
        })
        .await?
    } else {
        if dialogs.is_empty() {
            *dialogs = retry_rpc(engine, None, cancel, || engine.backend().list_dialogs()).await?;
        }
        dialogs
            .iter()
            .find(|d| (d.peer.kind, d.peer.id) == (peer.kind, peer.id))
            .cloned()
    };
    Ok(dialog
        .map(|d| d.title)
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| peer.id.to_string()))
}

fn filter_messages(
    plan_ctx: &DownloadPlanCtx<'_>,
    spec: &DialogSourceSpec,
    dialog_title: &str,
    fetched: sources::FetchedDialogGroups,
    summary: &mut DownloadSummary,
    skipped: &mut Vec<Value>,
    now_secs: i64,
) -> Result<Vec<PendingDownload>, EngineError> {
    let peer = &spec.peer;
    if plan_ctx.preflight {
        skipped.extend(fetched.deleted_ids.iter().map(
            |source| json!({"decision": "deleted", "peer_kind": peer.kind.as_str(), "source": source}),
        ));
    }
    summary.skipped_deleted += fetched.deleted_ids.len();
    summary.deleted_ids.extend(fetched.deleted_ids);
    let mut filtered = |id: i32| {
        summary.skipped_filtered += 1;
        if plan_ctx.preflight {
            skipped.push(skipped_item("filtered", peer, id));
        }
    };

    let mut pending = Vec::new();
    for mut m in fetched.groups.into_iter().flatten() {
        if let Some(quality) = plan_ctx.video_quality {
            quality::choose(&mut m, quality);
        }
        let Some(media) = m.media.as_ref() else {
            filtered(m.id);
            continue;
        };
        let display_name = media_display_name(&m);
        let mime_str = media
            .mime_type
            .as_deref()
            .unwrap_or("application/octet-stream");
        let size_opt = media.size;
        if !plan_ctx.matches_media(&display_name, mime_str, size_opt) {
            filtered(m.id);
            continue;
        }

        let mut ctx = FileTemplateContext::from_raw(
            peer.id,
            m.id,
            i64::from(m.date),
            &display_name,
            &m.text,
            size_opt.unwrap_or(0),
            now_secs,
        );
        dialog_title.clone_into(&mut ctx.dialog_title);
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
    let preflight = plan_ctx.preflight;
    let mut seen_messages: HashSet<(PeerIdKind, i64, i32)> = HashSet::new();
    let mut candidates = DownloadCandidates::default();
    let mut dir_index = RewriteIndex::default();
    let mut dialogs = Vec::new();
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
        candidates.newest_id = fetched.newest_id;
        let uses_title = plan_ctx.compiled_template.uses_dialog_title();
        let title = if uses_title && !fetched.groups.is_empty() {
            dialog_title(engine, &spec.peer, &mut dialogs, cancel).await?
        } else {
            String::new()
        };
        let pending = filter_messages(
            plan_ctx,
            &spec,
            &title,
            fetched,
            summary,
            &mut candidates.skipped_items,
            now_secs,
        )?;

        if pending.is_empty() {
            continue;
        }

        let base_dir = opts.dir.clone();
        let namespace = opts.namespace.clone();
        let peer = spec.peer;
        let skip_same = opts.skip_same;
        let rewrite_ext = opts.rewrite_ext;
        let token = cancel.clone();
        let skipped_existing;
        (candidates, dir_index, skipped_existing) =
            tokio::task::spawn_blocking(move || -> Result<_, EngineError> {
                let mut skipped = 0;
                for item in pending {
                    if token.is_cancelled() {
                        return Err(EngineError::Canceled);
                    }
                    let final_path = item.resolve(&base_dir, preflight)?;
                    if skip_same
                        && let Some(existing) = existing_post_rewrite(
                            &final_path,
                            item.media_desc.mime_type.as_deref(),
                            item.media_desc.size,
                            rewrite_ext,
                            &mut dir_index,
                        )
                    {
                        if preflight {
                            let mut skip = skipped_item("existing", &peer, item.msg_id);
                            skip["destination"] = existing.display().to_string().into();
                            candidates.skipped_items.push(skip);
                        }
                        candidates
                            .skipped
                            .insert(dest_collision_key(&existing).into_path());
                        skipped += 1;
                    } else {
                        candidates
                            .items
                            .push(item.into_candidate(&namespace, &peer, final_path));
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
            video_quality: None,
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
