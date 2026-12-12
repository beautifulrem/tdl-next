use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

mod staging;
pub(crate) use staging::recover_interrupted_clones;

use serde::Serialize;
use tdl_core::{
    MediaDescriptor, Namespace, TransferId, TransferState, sanitize_filename_component,
};
use tdl_protocol::{
    ForwardRequest, MessageEntityData, MessageSummary, PeerIdKind, PeerRefData, ProtocolError,
    SendExistingMediaItem, SendExistingMediaRequest, SendMediaRequest, SendTextRequest,
};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::scheduler::{KernelDownloadRequest, KernelUploadRequest};
use crate::services::dl::sources::{collect_message_sources, fetch_dialog_message_groups};
use crate::services::{
    html, media_display_name, resolve_peer_str, retry_on_flood, retry_on_flood_and_slowmode,
    retry_on_flood_and_slowmode_raw,
};

const MAX_GROUP_SIZE: usize = 10;

/// Forwarding strategy (`direct` vs `clone`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ForwardMode {
    #[default]
    Direct,
    Clone,
}

impl ForwardMode {
    /// Lowercase wire/display name (`"direct"` or `"clone"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Clone => "clone",
        }
    }
}

/// Headless options for `EngineHandle::submit_forward`.
#[derive(Debug, Clone, Default)]
pub struct ForwardOptions {
    pub namespace: Namespace,
    pub from: Vec<String>,
    pub to: Option<String>,
    pub topic_id: Option<i32>,
    pub edit: Option<String>,
    pub mode: ForwardMode,
    pub silent: bool,
    pub dry_run: bool,
    /// Send each requested message separately without fetching its album siblings.
    pub single: bool,
    pub desc: bool,
    pub drop_author: bool,
    pub drop_captions: bool,
}

/// Planned dry-run forward/clone unit recorded when `ForwardOptions::dry_run` is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ForwardDryRunItem {
    pub from_peer_id: i64,
    pub from_peer_kind: &'static str,
    pub message_ids: Vec<i32>,
    pub to_peer_id: i64,
    pub to_peer_kind: &'static str,
    pub to_peer_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<i32>,
    pub mode: ForwardMode,
    pub silent: bool,
}

/// Summary returned by `EngineHandle::submit_forward`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ForwardSummary {
    pub forwarded_count: usize,
    pub cloned_count: usize,
    pub dry_run_count: usize,
    pub skipped_deleted: usize,
    pub deleted_ids: Vec<String>,
    pub sent_message_ids: Vec<i32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dry_run_items: Vec<ForwardDryRunItem>,
}

#[derive(Debug, Clone)]
struct ForwardUnit {
    from_peer: PeerRefData,
    from_noforwards: bool,
    msgs: Vec<MessageSummary>,
}

impl ForwardUnit {
    fn has_protected_content(&self) -> bool {
        self.from_noforwards || self.msgs.iter().any(|m| m.noforwards)
    }
}

fn record_dry_run_unit(
    engine: &EngineHandle,
    summary: &mut ForwardSummary,
    unit: &ForwardUnit,
    target: ForwardTarget<'_>,
    to_peer_label: &str,
    mode: ForwardMode,
    silent: bool,
) {
    let message_ids: Vec<i32> = if mode == ForwardMode::Clone {
        unit.msgs
            .iter()
            .filter_map(|m| {
                if m.media.is_none() && m.text.is_empty() {
                    emit_skip_empty_clone_notice(engine, unit.from_peer.id, m.id);
                    None
                } else {
                    Some(m.id)
                }
            })
            .collect()
    } else {
        unit.msgs.iter().map(|m| m.id).collect()
    };
    if message_ids.is_empty() {
        return;
    }
    summary.dry_run_count += message_ids.len();
    summary.dry_run_items.push(ForwardDryRunItem {
        from_peer_id: unit.from_peer.id,
        from_peer_kind: unit.from_peer.kind.as_str(),
        message_ids,
        to_peer_id: target.peer.id,
        to_peer_kind: target.peer.kind.as_str(),
        to_peer_label: to_peer_label.to_string(),
        topic_id: target.topic_id,
        mode,
        silent,
    });
}

pub(crate) async fn submit_forward(
    engine: &EngineHandle,
    opts: ForwardOptions,
    cancel: CancelToken,
) -> Result<ForwardSummary, EngineError> {
    if opts.from.is_empty() {
        return Err(EngineError::InvalidInput(
            "no --from sources provided".to_string(),
        ));
    }
    if opts.topic_id.is_some_and(|t| t < 0) {
        return Err(EngineError::InvalidInput(
            "--topic must be positive".to_string(),
        ));
    }

    let raw_to = opts.to.as_deref().unwrap_or("").trim();
    let target_peer = resolve_peer_str(engine, raw_to, &cancel).await?;
    let topic_id = opts.topic_id.filter(|&t| t > 0);
    let edited_caption: EditedCaption = match opts.edit.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let parsed = html::parse_telegram_html(raw)?;
            (!parsed.0.trim().is_empty()).then_some(parsed)
        }
        _ => None,
    };

    let (source_specs, _) =
        collect_message_sources(engine, &opts.from, false, false, "forwarded", &cancel).await?;
    if source_specs.is_empty() {
        return Err(EngineError::InvalidInput(
            "no messages resolved from --from sources".to_string(),
        ));
    }

    // An empty `--to` resolves to Saved Messages.
    let to_peer_label = if raw_to.is_empty() { "self" } else { raw_to };

    let mut summary = ForwardSummary::default();
    let units = collect_forward_units(engine, &opts, source_specs, &mut summary, &cancel).await?;

    super::emit_deleted_messages_notice(engine, summary.skipped_deleted, &summary.deleted_ids);

    let base_mode = if edited_caption.is_some() {
        ForwardMode::Clone
    } else {
        opts.mode
    };
    // Check the whole batch before sending any earlier clone. Direct caption
    // removal requires a copy, which also removes the original attribution.
    if opts.drop_captions
        && !opts.drop_author
        && base_mode == ForwardMode::Direct
        && units.iter().any(|unit| !unit.has_protected_content())
    {
        return Err(EngineError::InvalidInput(
            "--drop-captions requires --drop-author for direct forwards or --mode clone".into(),
        ));
    }
    let target = ForwardTarget {
        peer: &target_peer,
        topic_id,
        edited_caption: edited_caption.as_ref(),
    };

    for unit in units {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        let has_protected = unit.has_protected_content();
        let can_direct = base_mode == ForwardMode::Direct && !has_protected;

        if opts.dry_run {
            let mode = if can_direct {
                ForwardMode::Direct
            } else {
                ForwardMode::Clone
            };
            record_dry_run_unit(
                engine,
                &mut summary,
                &unit,
                target,
                to_peer_label,
                mode,
                opts.silent,
            );
            continue;
        }

        if can_direct {
            let message_ids: Vec<i32> = unit.msgs.iter().map(|m| m.id).collect();
            let req = ForwardRequest {
                from: unit.from_peer.clone(),
                to: target_peer.clone(),
                message_ids,
                drop_author: opts.drop_author,
                drop_captions: opts.drop_captions,
                silent: opts.silent,
                reply_to_topic_id: topic_id,
            };
            match retry_on_flood_and_slowmode_raw(engine, &target_peer, &cancel, || {
                engine.backend().forward_messages(req.clone())
            })
            .await?
            {
                Ok(ids) => {
                    super::verify_delivery(&ids, unit.msgs.len())?;
                    summary.forwarded_count += unit.msgs.len();
                    summary.sent_message_ids.extend(ids);
                    continue;
                }
                Err(ProtocolError::ForwardsRestricted | ProtocolError::DropAuthorForbidden) => {
                    // Auto-fallback to clone mode
                }
                Err(err) => return Err(EngineError::from(err)),
            }
        }

        let (cloned_ids, cloned_count) =
            clone_unit(engine, &opts, &unit, target, has_protected, &cancel).await?;
        summary.cloned_count += cloned_count;
        summary.sent_message_ids.extend(cloned_ids);
    }

    Ok(summary)
}

async fn collect_forward_units(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    source_specs: Vec<crate::services::dl::sources::DialogSourceSpec>,
    summary: &mut ForwardSummary,
    cancel: &CancelToken,
) -> Result<Vec<ForwardUnit>, EngineError> {
    let mut channel_noforwards: HashMap<i64, bool> = HashMap::new();
    let mut seen_msgs: HashSet<(PeerIdKind, i64, i32)> = HashSet::new();
    let mut units = Vec::new();

    for spec in source_specs {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        let from_noforwards = if spec.peer.kind == PeerIdKind::Channel {
            if let Some(&nf) = channel_noforwards.get(&spec.peer.id) {
                nf
            } else {
                let fetched = retry_on_flood(engine, cancel, || {
                    engine.backend().get_channel_summary(&spec.peer)
                })
                .await?;
                let nf = fetched.is_some_and(|d| d.noforwards);
                channel_noforwards.insert(spec.peer.id, nf);
                nf
            }
        } else {
            false
        };

        let fetched = fetch_dialog_message_groups(
            engine,
            &spec,
            opts.desc,
            !opts.single,
            None,
            &mut seen_msgs,
            cancel,
        )
        .await?;
        summary.skipped_deleted += fetched.deleted_ids.len();
        summary.deleted_ids.extend(fetched.deleted_ids);

        for group_msgs in fetched.groups {
            units.push(ForwardUnit {
                from_peer: spec.peer.clone(),
                from_noforwards,
                msgs: group_msgs,
            });
        }
    }

    if opts.desc {
        // Album members already descend by ID. Use the highest remaining
        // member to order the unit across dialogs without splitting it.
        units.sort_by_key(|unit| std::cmp::Reverse(unit.msgs.first().map(|m| m.id)));
    }
    Ok(units)
}

type EditedCaption = Option<(String, Vec<MessageEntityData>)>;

#[derive(Clone, Copy)]
struct ForwardTarget<'a> {
    peer: &'a PeerRefData,
    topic_id: Option<i32>,
    edited_caption: Option<&'a (String, Vec<MessageEntityData>)>,
}

/// Consolidates album captions onto item 0 (Telegram displays only the first item's caption
/// for multi-item media groups) and clears captions on trailing items.
fn consolidate_album_captions<T>(
    items: &mut [T],
    mut caption_parts: impl FnMut(&mut T) -> (&mut String, &mut Vec<MessageEntityData>),
) {
    if items.len() <= 1 {
        return;
    }
    if caption_parts(&mut items[0]).0.is_empty()
        && let Some(src_idx) = items
            .iter_mut()
            .enumerate()
            .skip(1)
            .find_map(|(idx, item)| (!caption_parts(item).0.is_empty()).then_some(idx))
    {
        let (cap, ents) = {
            let (c, e) = caption_parts(&mut items[src_idx]);
            (std::mem::take(c), std::mem::take(e))
        };
        let (first_cap, first_ents) = caption_parts(&mut items[0]);
        *first_cap = cap;
        *first_ents = ents;
    }
    for item in items.iter_mut().skip(1) {
        let (c, e) = caption_parts(item);
        c.clear();
        e.clear();
    }
}

async fn clone_unit(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    unit: &ForwardUnit,
    target: ForwardTarget<'_>,
    has_protected: bool,
    cancel: &CancelToken,
) -> Result<(Vec<i32>, usize), EngineError> {
    let (mut sent_ids, text_cloned_count) =
        clone_text_messages(engine, opts, unit, target, cancel).await?;

    let media_msgs: Vec<&MessageSummary> = unit.msgs.iter().filter(|m| m.media.is_some()).collect();
    if media_msgs.is_empty() {
        return Ok((sent_ids, text_cloned_count));
    }

    let remaining_start_idx = if !has_protected
        && media_msgs.iter().all(|m| {
            m.media.as_ref().is_some_and(|med| {
                matches!(
                    med.location,
                    tdl_protocol::FileLocation::Photo { .. }
                        | tdl_protocol::FileLocation::Document { .. }
                )
            })
        }) {
        match try_clone_existing_media(engine, opts, &media_msgs, target, &mut sent_ids, cancel)
            .await?
        {
            None => return Ok((sent_ids, text_cloned_count + media_msgs.len())),
            Some(resume_idx) => resume_idx,
        }
    } else {
        0
    };

    clone_media_via_staging(
        engine,
        opts,
        &media_msgs[remaining_start_idx..],
        remaining_start_idx,
        target,
        &mut sent_ids,
        cancel,
    )
    .await?;

    Ok((sent_ids, text_cloned_count + media_msgs.len()))
}

fn emit_skip_empty_clone_notice(engine: &EngineHandle, from_peer_id: i64, msg_id: i32) {
    engine.bus().emit(EngineEvent::LogNotice {
        level: NoticeLevel::Warn,
        task_id: None,
        message: format!(
            "skipping unsupported empty/service message {from_peer_id}/{msg_id} during clone"
        ),
    });
}

async fn clone_text_messages(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    unit: &ForwardUnit,
    target: ForwardTarget<'_>,
    cancel: &CancelToken,
) -> Result<(Vec<i32>, usize), EngineError> {
    let mut sent_ids = Vec::new();
    let mut cloned_count = 0usize;
    for m in unit.msgs.iter().filter(|m| m.media.is_none()) {
        if m.text.is_empty() {
            emit_skip_empty_clone_notice(engine, unit.from_peer.id, m.id);
            continue;
        }
        // `--drop-captions` only strips media captions, matching MTProto `drop_media_captions`.
        let (text, entities) = resolve_cloned_text(m, target.edited_caption, false);
        let req = SendTextRequest {
            target: target.peer.clone(),
            text,
            entities,
            reply_to_topic_id: target.topic_id,
            silent: opts.silent,
        };
        let ids = retry_on_flood_and_slowmode(engine, target.peer, cancel, || {
            engine.backend().send_text_message(req.clone())
        })
        .await?;
        super::verify_delivery(&ids, 1)?;
        cloned_count += 1;
        sent_ids.extend(ids);
    }
    Ok((sent_ids, cloned_count))
}

/// Attempts server-side copy of existing photo/document media. Returns `Ok(None)` when all
/// chunks succeeded, or `Ok(Some(resume_idx))` when `ForwardsRestricted` triggers staging fallback.
async fn try_clone_existing_media(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    media_msgs: &[&MessageSummary],
    target: ForwardTarget<'_>,
    sent_ids: &mut Vec<i32>,
    cancel: &CancelToken,
) -> Result<Option<usize>, EngineError> {
    for (chunk_idx, chunk) in media_msgs.chunks(MAX_GROUP_SIZE).enumerate() {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let mut items: Vec<SendExistingMediaItem> = chunk
            .iter()
            .filter_map(|m| {
                let med = m.media.as_ref()?;
                let (caption, caption_entities) =
                    resolve_cloned_text(m, target.edited_caption, opts.drop_captions);
                Some(SendExistingMediaItem {
                    location: med.location.clone(),
                    caption,
                    caption_entities,
                })
            })
            .collect();
        consolidate_album_captions(&mut items, |it| (&mut it.caption, &mut it.caption_entities));

        let req = SendExistingMediaRequest {
            target: target.peer.clone(),
            reply_to_topic_id: target.topic_id,
            silent: opts.silent,
            items,
        };
        match retry_on_flood_and_slowmode_raw(engine, target.peer, cancel, || {
            engine.backend().send_existing_media(req.clone())
        })
        .await?
        {
            Ok(ids) => {
                super::verify_delivery(&ids, req.items.len())?;
                sent_ids.extend(ids);
            }
            Err(ProtocolError::ForwardsRestricted) => {
                return Ok(Some(chunk_idx * MAX_GROUP_SIZE));
            }
            Err(err) => return Err(EngineError::from(err)),
        }
    }
    Ok(None)
}

/// A failed or paused staging task must not linger as resumable — its temp inputs are gone,
/// so cancel the idle row to make it terminal while the failure stays in history.
async fn cancel_failed_staging(engine: &EngineHandle, id: TransferId) {
    if let Ok(Some(task)) = engine.get_task(id).await
        && matches!(task.state, TransferState::Failed | TransferState::Paused)
    {
        let _ = engine.cancel_idle_task(id).await;
    }
}

async fn stage_and_upload_item(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    msg: &MessageSummary,
    idx: usize,
    run_dir: &std::path::Path,
    edited_caption: Option<&(String, Vec<MessageEntityData>)>,
    cancel: &CancelToken,
) -> Result<tdl_protocol::UploadedFileDescriptor, EngineError> {
    let media_desc = MediaDescriptor::try_from(msg.clone())?;
    let raw_name = media_display_name(msg);
    let safe_name = sanitize_filename_component(&raw_name, 200)
        .unwrap_or_else(|_| format!("clone_{}_{}.bin", msg.id, idx));
    let mime_type = media_desc
        .mime_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let is_photo = matches!(
        &media_desc.location,
        tdl_protocol::FileLocation::Photo { .. }
    );

    let dl_id = TransferId::new();
    let up_id = TransferId::new();
    let name = format!("{idx}_{safe_name}");
    let mut stage = staging::CloneStage::new(engine, run_dir, &name, dl_id, up_id).await?;
    let dl_res = match engine
        .run_download(
            KernelDownloadRequest {
                task_id: Some(dl_id),
                namespace: opts.namespace.clone(),
                media: media_desc,
                base_dir: run_dir.to_path_buf(),
                relative_path: PathBuf::from(name),
                create_base_dir: false,
                overwrite: true,
                restart: false,
                pause_on_cancel: false,
                takeout: None,
            },
            cancel.child_token(),
        )
        .await
    {
        Ok(result) => result,
        Err(err) => {
            // A staged clone download that fails or pauses must not linger as a resumable
            // task (the TUI could resurrect a temp file).
            cancel_failed_staging(engine, dl_id).await;
            return Err(err);
        }
    };

    let (caption, caption_entities) = resolve_cloned_text(msg, edited_caption, opts.drop_captions);
    let staged_path = dl_res.destination;
    stage.record_file(engine, &staged_path).await?;
    let up_res = engine
        .run_upload(
            KernelUploadRequest {
                task_id: Some(up_id),
                namespace: opts.namespace.clone(),
                source_path: staged_path.clone(),
                upload_name: raw_name,
                mime_type,
                is_photo,
                caption,
                restart: false,
                pause_on_cancel: false,
            },
            cancel.child_token(),
        )
        .await;
    if up_res.is_err() {
        cancel_failed_staging(engine, up_id).await;
    }
    // Release each staging file immediately after its upload completes so multi-item
    // albums do not retain up to 10x file size in the staging directory.
    if matches!(
        tokio::task::spawn_blocking(move || std::fs::remove_file(staged_path)).await,
        Ok(Ok(()))
    ) {
        stage.forget(engine).await?;
    }
    let mut up_handle = up_res?;

    up_handle.descriptor.caption_entities = caption_entities;
    if let Some(ref med) = msg.media {
        up_handle.descriptor.video_meta = med.video_meta;
        up_handle.descriptor.audio_meta = med.audio_meta.clone();
    }
    Ok(up_handle.descriptor)
}

async fn clone_media_via_staging(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    media_msgs: &[&MessageSummary],
    start_index: usize,
    target: ForwardTarget<'_>,
    sent_ids: &mut Vec<i32>,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    // Protected or re-upload fallback: stage inside `config.app.data_dir/staging` with RAII Drop cleanup.
    let data_dir = engine.config().app.data_dir.clone();
    let staging_root = data_dir.join("staging");
    let staging = tokio::task::spawn_blocking(move || -> Result<tempfile::TempDir, EngineError> {
        tdl_storage::ensure_secure_dir(&data_dir)?;
        tdl_storage::ensure_secure_dir(&staging_root)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("clone_");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        builder
            .tempdir_in(&staging_root)
            .map_err(|e| EngineError::from_io_with_path(staging_root.display().to_string(), e))
    })
    .await
    .map_err(|e| EngineError::Io(format!("create clone staging dir task panicked: {e}")))??;

    let res: Result<(), EngineError> = async {
        for (chunk_offset, chunk) in media_msgs.chunks(MAX_GROUP_SIZE).enumerate() {
            let in_album = chunk.len() > 1;
            let mut descriptors = Vec::with_capacity(chunk.len());
            for (local_idx, m) in chunk.iter().enumerate() {
                if cancel.is_cancelled() {
                    return Err(EngineError::Canceled);
                }
                let idx = start_index + chunk_offset * MAX_GROUP_SIZE + local_idx;
                let mut desc = stage_and_upload_item(
                    engine,
                    opts,
                    m,
                    idx,
                    staging.path(),
                    target.edited_caption,
                    cancel,
                )
                .await?;
                if in_album
                    && !desc.is_photo
                    && desc.video_meta.is_none()
                    && desc.audio_meta.is_none()
                {
                    desc.force_file = true;
                }
                descriptors.push(desc);
            }
            consolidate_album_captions(&mut descriptors, |d| {
                (&mut d.caption, &mut d.caption_entities)
            });

            let req = SendMediaRequest {
                target: target.peer.clone(),
                reply_to_topic_id: target.topic_id,
                silent: opts.silent,
                items: descriptors,
            };
            let batch_ids = retry_on_flood_and_slowmode(engine, target.peer, cancel, || {
                engine.backend().send_media(req.clone())
            })
            .await?;
            super::verify_delivery(&batch_ids, req.items.len())?;
            sent_ids.extend(batch_ids);
        }
        Ok(())
    }
    .await;

    let _ = tokio::task::spawn_blocking(move || drop(staging)).await;
    res
}

fn resolve_cloned_text(
    msg: &MessageSummary,
    edited: Option<&(String, Vec<MessageEntityData>)>,
    drop_captions: bool,
) -> (String, Vec<MessageEntityData>) {
    if let Some((txt, ents)) = edited {
        return (txt.clone(), ents.clone());
    }
    if drop_captions {
        return (String::new(), Vec::new());
    }
    (msg.text.clone(), msg.entities.clone())
}
