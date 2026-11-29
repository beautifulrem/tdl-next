use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;

use tdl_core::{
    ExportStreamParser, LinkTarget, MediaDescriptor, MessageSourceInput, Namespace, SafePath,
    TransferId, parse_message_source, sanitize_filename_component,
};
use tdl_protocol::{
    DialogSummary, ForwardRequest, MessageEntityData, MessageSummary, PeerIdKind, PeerRefData,
    ProtocolError, SendExistingMediaItem, SendExistingMediaRequest, SendMediaRequest,
    SendTextRequest,
};

use crate::cancel::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::scheduler::{KernelDownloadRequest, KernelUploadRequest};
use crate::services::{
    expand_grouped_messages, html, media_display_name, peer_kind_tag, resolve_peer_str,
    retry_on_flood, retry_on_flood_raw,
};

const MAX_GROUP_SIZE: usize = 10;

/// Forwarding strategy (`direct` vs `clone`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForwardMode {
    #[default]
    Direct,
    Clone,
}

/// Headless options for `EngineHandle::submit_forward`.
#[derive(Debug, Clone)]
pub struct ForwardOptions {
    pub namespace: Namespace,
    pub from: Vec<String>,
    pub to: Option<String>,
    pub topic_id: Option<i32>,
    pub edit: Option<String>,
    pub mode: ForwardMode,
    pub silent: bool,
    pub dry_run: bool,
    pub single: bool,
    pub desc: bool,
    pub drop_author: bool,
    pub drop_captions: bool,
}

impl Default for ForwardOptions {
    fn default() -> Self {
        Self {
            namespace: Namespace::default(),
            from: Vec::new(),
            to: None,
            topic_id: None,
            edit: None,
            mode: ForwardMode::Direct,
            silent: false,
            dry_run: false,
            single: false,
            desc: false,
            drop_author: false,
            drop_captions: false,
        }
    }
}

/// Planned dry-run forward/clone unit recorded when `ForwardOptions::dry_run` is enabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardDryRunItem {
    pub from_peer_id: i64,
    pub message_ids: Vec<i32>,
    pub to_peer_id: i64,
    pub to_peer_label: String,
    pub topic_id: Option<i32>,
    pub mode: ForwardMode,
    pub silent: bool,
}

/// Summary returned by `EngineHandle::submit_forward`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForwardSummary {
    pub forwarded_count: usize,
    pub cloned_count: usize,
    pub dry_run_count: usize,
    pub skipped_deleted: usize,
    pub deleted_ids: Vec<String>,
    pub sent_message_ids: Vec<i32>,
    pub dry_run_items: Vec<ForwardDryRunItem>,
}

struct StagingCleanupGuard {
    dir: PathBuf,
}

impl Drop for StagingCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Debug, Clone)]
struct ForwardSourceSpec {
    peer: PeerRefData,
    items: Vec<(i32, bool)>,
}

#[derive(Debug, Clone)]
struct ForwardUnit {
    from_peer: PeerRefData,
    from_noforwards: bool,
    msgs: Vec<MessageSummary>,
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
        Some(raw) if !raw.trim().is_empty() => Some(html::parse_telegram_html(raw)?),
        _ => None,
    };

    let source_specs = collect_forward_sources(engine, &opts.from, &cancel).await?;
    if source_specs.is_empty() {
        return Err(EngineError::InvalidInput(
            "no messages resolved from --from sources".to_string(),
        ));
    }

    let to_peer_label = if !raw_to.is_empty() {
        raw_to.to_string()
    } else if opts.dry_run && target_peer.kind == PeerIdKind::Channel {
        retry_on_flood(engine, &cancel, || {
            engine.backend().get_channel_summary(&target_peer)
        })
        .await?
        .and_then(|d| d.username.filter(|u| !u.is_empty()).or(Some(d.title)))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "self".to_string())
    } else {
        "self".to_string()
    };

    let mut channel_summaries: HashMap<i64, Option<DialogSummary>> = HashMap::new();
    let mut summary = ForwardSummary::default();
    let mut seen_msgs: HashSet<(PeerIdKind, i64, i32)> = HashSet::new();
    let mut units: Vec<ForwardUnit> = Vec::new();

    for spec in source_specs {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        let from_noforwards = if spec.peer.kind == PeerIdKind::Channel {
            if let Some(cached) = channel_summaries.get(&spec.peer.id) {
                cached.as_ref().is_some_and(|d| d.noforwards)
            } else {
                let fetched = retry_on_flood(engine, &cancel, || {
                    engine.backend().get_channel_summary(&spec.peer)
                })
                .await?;
                let nf = fetched.as_ref().is_some_and(|d| d.noforwards);
                channel_summaries.insert(spec.peer.id, fetched);
                nf
            }
        } else {
            false
        };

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
            let fetched = retry_on_flood(engine, &cancel, || {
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

                let link_single = single_by_id.get(&req_id).copied().unwrap_or(false);
                let mut group_msgs = if !opts.single && !link_single && msg.grouped_id.is_some() {
                    let mut expanded =
                        expand_grouped_messages(engine, &spec.peer, &msg, None, &cancel).await?;
                    if opts.desc {
                        expanded.reverse();
                    }
                    expanded
                } else {
                    vec![msg]
                };

                group_msgs.retain(|m| seen_msgs.insert((spec.peer.kind, spec.peer.id, m.id)));
                if !group_msgs.is_empty() {
                    units.push(ForwardUnit {
                        from_peer: spec.peer.clone(),
                        from_noforwards,
                        msgs: group_msgs,
                    });
                }
            }
        }
    }

    if summary.skipped_deleted > 0 {
        engine.bus().emit(EngineEvent::LogNotice {
            level: NoticeLevel::Warn,
            task_id: None,
            message: format!(
                "{} message(s) were skipped because they were deleted: [{}]",
                summary.skipped_deleted,
                summary.deleted_ids.join(", ")
            ),
        });
    }

    let base_mode = if edited_caption.is_some() {
        ForwardMode::Clone
    } else {
        opts.mode
    };

    for unit in units {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        let has_protected = unit.from_noforwards || unit.msgs.iter().any(|m| m.noforwards);

        if base_mode == ForwardMode::Direct && !has_protected {
            if opts.dry_run {
                summary.dry_run_count += unit.msgs.len();
                summary.dry_run_items.push(ForwardDryRunItem {
                    from_peer_id: unit.from_peer.id,
                    message_ids: unit.msgs.iter().map(|m| m.id).collect(),
                    to_peer_id: target_peer.id,
                    to_peer_label: to_peer_label.clone(),
                    topic_id,
                    mode: ForwardMode::Direct,
                    silent: opts.silent,
                });
                continue;
            }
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
            match retry_on_flood_raw(engine, &cancel, || {
                engine.backend().forward_messages(req.clone())
            })
            .await?
            {
                Ok(ids) => {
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

        if opts.dry_run {
            summary.dry_run_count += unit.msgs.len();
            summary.dry_run_items.push(ForwardDryRunItem {
                from_peer_id: unit.from_peer.id,
                message_ids: unit.msgs.iter().map(|m| m.id).collect(),
                to_peer_id: target_peer.id,
                to_peer_label: to_peer_label.clone(),
                topic_id,
                mode: ForwardMode::Clone,
                silent: opts.silent,
            });
            continue;
        }

        let (cloned_ids, cloned_count) = clone_unit(
            engine,
            &opts,
            &unit,
            &target_peer,
            topic_id,
            edited_caption.as_ref(),
            has_protected,
            &cancel,
        )
        .await?;
        summary.cloned_count += cloned_count;
        summary.sent_message_ids.extend(cloned_ids);
    }

    Ok(summary)
}

type EditedCaption = Option<(String, Vec<MessageEntityData>)>;
type GroupedForwardSources = BTreeMap<(i64, u8), (PeerRefData, Vec<(i32, bool)>)>;

#[allow(clippy::too_many_arguments)]
async fn clone_unit(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    unit: &ForwardUnit,
    target_peer: &PeerRefData,
    topic_id: Option<i32>,
    edited_caption: Option<&(String, Vec<MessageEntityData>)>,
    has_protected: bool,
    cancel: &CancelToken,
) -> Result<(Vec<i32>, usize), EngineError> {
    let all_text_only = unit.msgs.iter().all(|m| m.media.is_none());
    if all_text_only {
        let mut sent = Vec::new();
        let mut cloned_msgs = 0usize;
        for m in &unit.msgs {
            let (text, entities) = resolve_cloned_text(m, edited_caption, opts.drop_captions);
            if text.is_empty() {
                engine.bus().emit(EngineEvent::LogNotice {
                    level: NoticeLevel::Warn,
                    task_id: None,
                    message: format!(
                        "skipping unsupported empty/service message {}/{} during clone",
                        unit.from_peer.id, m.id
                    ),
                });
                continue;
            }
            let req = SendTextRequest {
                target: target_peer.clone(),
                text,
                entities,
                reply_to_msg_id: None,
                reply_to_topic_id: topic_id,
                silent: opts.silent,
                no_webpage: false,
            };
            let ids = retry_on_flood(engine, cancel, || {
                engine.backend().send_text_message(req.clone())
            })
            .await?;
            cloned_msgs += 1;
            sent.extend(ids);
        }
        return Ok((sent, cloned_msgs));
    }

    let mut text_sent_ids = Vec::new();
    let mut text_cloned_count = 0usize;
    for m in unit.msgs.iter().filter(|m| m.media.is_none()) {
        let (text, entities) = resolve_cloned_text(m, edited_caption, opts.drop_captions);
        if text.is_empty() {
            engine.bus().emit(EngineEvent::LogNotice {
                level: NoticeLevel::Warn,
                task_id: None,
                message: format!(
                    "skipping unsupported empty/service message {}/{} during clone",
                    unit.from_peer.id, m.id
                ),
            });
            continue;
        }
        let req = SendTextRequest {
            target: target_peer.clone(),
            text,
            entities,
            reply_to_msg_id: None,
            reply_to_topic_id: topic_id,
            silent: opts.silent,
            no_webpage: false,
        };
        let ids = retry_on_flood(engine, cancel, || {
            engine.backend().send_text_message(req.clone())
        })
        .await?;
        text_cloned_count += 1;
        text_sent_ids.extend(ids);
    }

    // Separate or check if all items have media suitable for existing-media copy
    let media_msgs: Vec<&MessageSummary> = unit.msgs.iter().filter(|m| m.media.is_some()).collect();

    let mut existing_sent_ids = text_sent_ids;
    let mut remaining_start_idx = 0usize;

    if !has_protected
        && !media_msgs.is_empty()
        && media_msgs.iter().all(|m| {
            m.media.as_ref().is_some_and(|med| {
                matches!(
                    med.location,
                    tdl_protocol::FileLocation::Photo { .. }
                        | tdl_protocol::FileLocation::Document { .. }
                )
            })
        })
    {
        let mut fallback_to_stage = false;
        for (chunk_idx, chunk) in media_msgs.chunks(MAX_GROUP_SIZE).enumerate() {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let mut items: Vec<SendExistingMediaItem> = chunk
                .iter()
                .filter_map(|m| {
                    let med = m.media.as_ref()?;
                    let (caption, caption_entities) =
                        resolve_cloned_text(m, edited_caption, opts.drop_captions);
                    Some(SendExistingMediaItem {
                        location: med.location.clone(),
                        caption,
                        caption_entities,
                        spoiler: false,
                    })
                })
                .collect();
            if items.len() > 1 {
                for item in items.iter_mut().skip(1) {
                    item.caption.clear();
                    item.caption_entities.clear();
                }
            }

            let req = SendExistingMediaRequest {
                target: target_peer.clone(),
                reply_to_msg_id: None,
                reply_to_topic_id: topic_id,
                silent: opts.silent,
                items,
            };
            match retry_on_flood_raw(engine, cancel, || {
                engine.backend().send_existing_media(req.clone())
            })
            .await?
            {
                Ok(ids) => {
                    existing_sent_ids.extend(ids);
                    remaining_start_idx = (chunk_idx + 1) * MAX_GROUP_SIZE;
                }
                Err(ProtocolError::ForwardsRestricted) => {
                    fallback_to_stage = true;
                    break;
                }
                Err(err) => return Err(EngineError::from(err)),
            }
        }
        if !fallback_to_stage {
            return Ok((existing_sent_ids, text_cloned_count + media_msgs.len()));
        }
    }

    // Protected or re-upload fallback: stage inside `config.app.data_dir/staging` with RAII Drop cleanup.
    let staging_root = engine.config().app.data_dir.join("staging");
    let clone_run_id = TransferId::new();
    let run_dir = staging_root.join(format!("clone_{}", clone_run_id.as_uuid().simple()));
    std::fs::create_dir_all(&run_dir)
        .map_err(|e| EngineError::from_io_with_path(run_dir.display().to_string(), e))?;
    let _cleanup = StagingCleanupGuard {
        dir: run_dir.clone(),
    };

    let mut sent_ids = existing_sent_ids;
    for (chunk_offset, chunk) in media_msgs[remaining_start_idx..]
        .chunks(MAX_GROUP_SIZE)
        .enumerate()
    {
        let mut descriptors = Vec::with_capacity(chunk.len());
        let in_album = chunk.len() > 1;
        for (local_idx, m) in chunk.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let idx = remaining_start_idx + chunk_offset * MAX_GROUP_SIZE + local_idx;
            let media_desc = MediaDescriptor::try_from((*m).clone())?;
            let raw_name = media_display_name(m);
            let safe_name = sanitize_filename_component(&raw_name, 200)
                .unwrap_or_else(|_| format!("clone_{}_{}.bin", m.id, idx));
            let rel_name = PathBuf::from(format!("{idx}_{safe_name}"));
            let _contained = SafePath::resolve_contained(&run_dir, &rel_name)?;

            let dl_res = engine
                .run_download(
                    KernelDownloadRequest {
                        task_id: Some(TransferId::new()),
                        namespace: opts.namespace.clone(),
                        media: media_desc.clone(),
                        base_dir: run_dir.clone(),
                        relative_path: rel_name,
                        create_base_dir: false,
                        overwrite: true,
                        restart: false,
                        pause_on_cancel: false,
                        takeout: None,
                    },
                    cancel.child_token(),
                )
                .await?;

            let mime_type = media_desc
                .mime_type
                .clone()
                .unwrap_or_else(|| "application/octet-stream".to_string());
            let is_photo = matches!(
                media_desc.location,
                tdl_protocol::FileLocation::Photo { .. }
            );
            let (mut caption, mut caption_entities) =
                resolve_cloned_text(m, edited_caption, opts.drop_captions);
            if in_album && local_idx > 0 {
                caption.clear();
                caption_entities.clear();
            }

            let mut up_handle = engine
                .run_upload(
                    KernelUploadRequest {
                        task_id: Some(TransferId::new()),
                        namespace: opts.namespace.clone(),
                        source_path: dl_res.destination,
                        upload_name: raw_name,
                        mime_type,
                        is_photo,
                        caption: caption.clone(),
                        restart: false,
                    },
                    cancel.child_token(),
                )
                .await?;

            up_handle.descriptor.caption = caption;
            up_handle.descriptor.caption_entities = caption_entities;
            if let Some(ref med) = m.media {
                up_handle.descriptor.video_meta = med.video_meta;
                up_handle.descriptor.audio_meta = med.audio_meta.clone();
                up_handle.descriptor.nosound_video = false;
            }
            descriptors.push(up_handle.descriptor);
        }

        let req = SendMediaRequest {
            target: target_peer.clone(),
            reply_to_msg_id: None,
            reply_to_topic_id: topic_id,
            silent: opts.silent,
            items: descriptors,
        };
        let batch_ids =
            retry_on_flood(engine, cancel, || engine.backend().send_media(req.clone())).await?;
        sent_ids.extend(batch_ids);
    }

    Ok((sent_ids, text_cloned_count + media_msgs.len()))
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

async fn collect_forward_sources(
    engine: &EngineHandle,
    sources: &[String],
    cancel: &CancelToken,
) -> Result<Vec<ForwardSourceSpec>, EngineError> {
    let mut grouped: GroupedForwardSources = BTreeMap::new();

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
                let (chat_id, ids) = tokio::task::spawn_blocking(move || {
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
                    Ok(ExportStreamParser::collect_message_ids(
                        BufReader::new(file),
                        false,
                    )?)
                })
                .await
                .map_err(|e| EngineError::Io(format!("export parser task panicked: {e}")))??;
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
                    "bare peer '@{p}' without a message ID cannot be forwarded directly"
                )));
            }
        }
    }

    Ok(grouped
        .into_values()
        .map(|(peer, items)| ForwardSourceSpec { peer, items })
        .collect())
}
