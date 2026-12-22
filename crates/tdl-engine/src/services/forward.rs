use std::collections::{HashMap, HashSet};

mod staging;
pub(crate) use staging::recover_interrupted_clones;

use serde::Serialize;
use serde_json::json;
use tdl_core::Namespace;
use tdl_protocol::{
    ForwardRequest, MessageEntityData, MessageSummary, PeerIdKind, PeerRefData, ProtocolError,
    SendExistingMediaItem, SendExistingMediaRequest, SendTextRequest,
};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::dl::sources::{collect_message_sources, fetch_dialog_message_groups};
use crate::services::plan::{PlanReceipt, TransferPlan, fingerprint};
use crate::services::{MAX_GROUP_SIZE, html, resolve_peer_str, retry_rpc, retry_rpc_raw};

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
    pub expected_plan: Option<TransferPlan>,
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
    pub content_id: String,
    pub protected: bool,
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
    #[serde(skip)]
    pub plan: Option<TransferPlan>,
    #[serde(flatten)]
    pub receipt: Option<PlanReceipt>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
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

    fn mode(&self, requested: ForwardMode) -> ForwardMode {
        if self.has_protected_content() {
            ForwardMode::Clone
        } else {
            requested
        }
    }

    fn content_id(&self) -> String {
        // Exclude access hashes, expiring references and changing view counters.
        let mut attributes = Vec::new();
        let mut locations = Vec::new();
        let content: Vec<_> = self
            .msgs
            .iter()
            .map(|m| {
                if let Some(geo_id) = m.geo_id {
                    locations.push((m.id, geo_id));
                }
                let media = m.media.as_ref().map(|media| {
                    // Staged clones copy these attributes. Keep the existing
                    // fingerprint for messages without audio or video metadata.
                    if media.video_meta.is_some() || media.audio_meta.is_some() {
                        attributes.push((m.id, media.video_meta, &media.audio_meta));
                    }
                    (
                        media.location.payload_id(),
                        media.size,
                        &media.file_name,
                        &media.mime_type,
                    )
                });
                (m.id, &m.text, &m.entities, media)
            })
            .collect();
        if !locations.is_empty() {
            fingerprint((content, attributes, locations))
        } else if attributes.is_empty() {
            fingerprint(content)
        } else {
            fingerprint((content, attributes))
        }
    }
}

fn preview_forward(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    units: &[ForwardUnit],
    target: ForwardTarget<'_>,
    summary: &mut ForwardSummary,
    cancel: &CancelToken,
) -> Result<TransferPlan, EngineError> {
    for unit in units {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        record_dry_run_unit(engine, summary, unit, target, opts.silent);
    }
    let mut doc = json!(summary);
    if summary.dry_run_items.is_empty() {
        doc["dry_run_items"] = json!([]);
    }
    doc["drop_author"] = opts.drop_author.into();
    doc["drop_captions"] = opts.drop_captions.into();
    doc["edit_id"] = fingerprint(target.edited_caption).into();
    Ok(TransferPlan::new(engine, "forward", doc))
}

fn record_dry_run_unit(
    engine: &EngineHandle,
    summary: &mut ForwardSummary,
    unit: &ForwardUnit,
    target: ForwardTarget<'_>,
    silent: bool,
) {
    let mode = unit.mode(target.mode);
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
        content_id: unit.content_id(),
        protected: unit.has_protected_content(),
        from_peer_id: unit.from_peer.id,
        from_peer_kind: unit.from_peer.kind.as_str(),
        message_ids,
        to_peer_id: target.peer.id,
        to_peer_kind: target.peer.kind.as_str(),
        to_peer_label: target.label.to_string(),
        topic_id: target.topic_id,
        mode,
        silent,
    });
}

// Only unguarded forwards can switch from direct delivery to cloning.
async fn try_direct_forward(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    unit: &ForwardUnit,
    target: ForwardTarget<'_>,
    cancel: &CancelToken,
) -> Result<Option<Vec<i32>>, EngineError> {
    let message_ids: Vec<i32> = unit.msgs.iter().map(|m| m.id).collect();
    let req = ForwardRequest {
        from: unit.from_peer.clone(),
        to: target.peer.clone(),
        message_ids,
        drop_author: opts.drop_author,
        drop_captions: opts.drop_captions,
        silent: opts.silent,
        reply_to_topic_id: target.topic_id,
    };
    match retry_rpc_raw(engine, Some(target.peer), cancel, || {
        engine.backend().forward_messages(req.clone())
    })
    .await?
    {
        Ok(ids) => {
            super::verify_delivery(&ids, unit.msgs.len())?;
            Ok(Some(ids))
        }
        Err(ProtocolError::ForwardsRestricted | ProtocolError::DropAuthorForbidden) => {
            if opts.expected_plan.is_some() {
                return Err(EngineError::execution_change(json!({
                    "field": "mode", "expected": "direct", "actual": "clone",
                    "from_peer_id": unit.from_peer.id, "from_peer_kind": unit.from_peer.kind.as_str(),
                    "message_ids": req.message_ids
                })));
            }
            Ok(None)
        }
        Err(err) => Err(EngineError::from(err)),
    }
}

fn forward_mode(
    opts: &ForwardOptions,
    units: &[ForwardUnit],
    edited: bool,
) -> Result<ForwardMode, EngineError> {
    let base_mode = if edited {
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
    Ok(base_mode)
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

    let mut summary = ForwardSummary::default();
    let units = collect_forward_units(engine, &opts, source_specs, &mut summary, &cancel).await?;

    super::emit_deleted_messages_notice(engine, summary.skipped_deleted, &summary.deleted_ids);

    let target = ForwardTarget {
        peer: &target_peer,
        label: if raw_to.is_empty() { "self" } else { raw_to },
        mode: forward_mode(&opts, &units, edited_caption.is_some())?,
        topic_id,
        edited_caption: edited_caption.as_ref(),
    };

    let _checked_locks;
    if opts.dry_run || opts.expected_plan.is_some() {
        let current = preview_forward(engine, &opts, &units, target, &mut summary, &cancel)?;
        if opts.dry_run {
            summary.plan = Some(current);
            return Ok(summary);
        }
        let (receipt, locks) = opts
            .expected_plan
            .as_ref()
            .expect("checked run")
            .begin(current, engine, &cancel)
            .await?;
        _checked_locks = locks;
        summary.receipt = Some(receipt);
        summary.dry_run_items.clear();
        summary.dry_run_count = 0;
    }

    match deliver_units(engine, &opts, units, target, &mut summary, &cancel).await {
        Ok(()) => Ok(summary),
        Err(source) if summary.receipt.is_some() && !summary.sent_message_ids.is_empty() => {
            summary.partial = true;
            Err(EngineError::PartialForward {
                source: Box::new(source),
                summary: Box::new(summary),
            })
        }
        Err(err) => Err(err),
    }
}

#[derive(Default)]
struct Delivery {
    sent: Vec<i32>,
    sources: Vec<i32>,
    staged: Vec<serde_json::Value>,
}

impl Delivery {
    // Text and media can travel in separate requests within one plan item.
    fn confirm_clone(
        &mut self,
        messages: &[&MessageSummary],
        ids: Vec<i32>,
    ) -> Result<(), EngineError> {
        super::verify_delivery(&ids, messages.len())?;
        self.sources.extend(messages.iter().map(|m| m.id));
        self.sent.extend(ids);
        Ok(())
    }
}

async fn deliver_units(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    units: Vec<ForwardUnit>,
    target: ForwardTarget<'_>,
    summary: &mut ForwardSummary,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    for unit in units {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        let mut delivery = Delivery::default();
        let result = if unit.mode(target.mode) == ForwardMode::Direct
            && let Some(sent) = try_direct_forward(engine, opts, &unit, target, cancel).await?
        {
            summary.forwarded_count += sent.len();
            delivery.sent = sent;
            Ok(())
        } else {
            let result = clone_unit(engine, opts, &unit, target, &mut delivery, cancel).await;
            summary.cloned_count += delivery.sent.len();
            result
        };
        if let Some(receipt) = &mut summary.receipt
            && !delivery.sent.is_empty()
        {
            let mut outcome = json!({
                "plan_index": receipt.outcomes.len(),
                "sent_message_ids": delivery.sent,
                "staged": delivery.staged,
            });
            if result.is_err() {
                outcome["source_message_ids"] = json!(delivery.sources);
            }
            receipt.outcomes.push(outcome);
        }
        summary.sent_message_ids.extend(delivery.sent);
        result?;
    }

    Ok(())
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
                let fetched = retry_rpc(engine, None, cancel, || {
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
    label: &'a str,
    mode: ForwardMode,
    topic_id: Option<i32>,
    edited_caption: Option<&'a (String, Vec<MessageEntityData>)>,
}

async fn clone_unit(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    unit: &ForwardUnit,
    target: ForwardTarget<'_>,
    delivery: &mut Delivery,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    clone_text_messages(engine, opts, unit, target, delivery, cancel).await?;

    let media_msgs: Vec<&MessageSummary> = unit.msgs.iter().filter(|m| m.media.is_some()).collect();
    if media_msgs.is_empty() {
        return Ok(());
    }

    let remaining_start_idx = if !unit.has_protected_content()
        && media_msgs.iter().all(|m| {
            m.media.as_ref().is_some_and(|med| {
                matches!(
                    med.location,
                    tdl_protocol::FileLocation::Photo { .. }
                        | tdl_protocol::FileLocation::Document { .. }
                )
            })
        }) {
        match try_clone_existing_media(engine, opts, &media_msgs, target, delivery, cancel).await? {
            None => return Ok(()),
            Some(resume_idx) => resume_idx,
        }
    } else {
        0
    };

    staging::clone_media_via_staging(
        engine,
        opts,
        &media_msgs[remaining_start_idx..],
        remaining_start_idx,
        target,
        delivery,
        cancel,
    )
    .await
}

fn emit_skip_empty_clone_notice(engine: &EngineHandle, from_peer_id: i64, msg_id: i32) {
    engine.bus().warn(format!(
        "skipping unsupported empty/service message {from_peer_id}/{msg_id} during clone"
    ));
}

async fn clone_text_messages(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    unit: &ForwardUnit,
    target: ForwardTarget<'_>,
    delivery: &mut Delivery,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    for m in unit.msgs.iter().filter(|m| m.media.is_none()) {
        if m.text.is_empty() {
            emit_skip_empty_clone_notice(engine, unit.from_peer.id, m.id);
            continue;
        }
        // `--drop-captions` only strips media captions, matching MTProto `drop_media_captions`.
        let (text, entities) = resolve_cloned_text(m, target.edited_caption, false, 0);
        let req = SendTextRequest {
            target: target.peer.clone(),
            text,
            entities,
            reply_to_topic_id: target.topic_id,
            silent: opts.silent,
        };
        let ids = retry_rpc(engine, Some(target.peer), cancel, || {
            engine.backend().send_text_message(req.clone())
        })
        .await?;
        delivery.confirm_clone(&[m], ids)?;
    }
    Ok(())
}

/// Attempts server-side copy of existing photo/document media. Returns `Ok(None)` when all
/// chunks succeeded, or `Ok(Some(resume_idx))` when `ForwardsRestricted` triggers staging fallback.
async fn try_clone_existing_media(
    engine: &EngineHandle,
    opts: &ForwardOptions,
    media_msgs: &[&MessageSummary],
    target: ForwardTarget<'_>,
    delivery: &mut Delivery,
    cancel: &CancelToken,
) -> Result<Option<usize>, EngineError> {
    for (chunk_idx, chunk) in media_msgs.chunks(MAX_GROUP_SIZE).enumerate() {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let items: Vec<SendExistingMediaItem> = chunk
            .iter()
            .enumerate()
            .filter_map(|(position, m)| {
                let med = m.media.as_ref()?;
                let (caption, caption_entities) =
                    resolve_cloned_text(m, target.edited_caption, opts.drop_captions, position);
                Some(SendExistingMediaItem {
                    location: med.location.clone(),
                    caption,
                    caption_entities,
                })
            })
            .collect();

        let req = SendExistingMediaRequest {
            target: target.peer.clone(),
            reply_to_topic_id: target.topic_id,
            silent: opts.silent,
            items,
        };
        match retry_rpc_raw(engine, Some(target.peer), cancel, || {
            engine.backend().send_existing_media(req.clone())
        })
        .await?
        {
            Ok(ids) => delivery.confirm_clone(chunk, ids)?,
            Err(ProtocolError::ForwardsRestricted) => {
                if opts.expected_plan.is_some() {
                    return Err(EngineError::execution_change(json!({
                        "field": "clone_route", "expected": "existing_media", "actual": "staging"
                    })));
                }
                return Ok(Some(chunk_idx * MAX_GROUP_SIZE));
            }
            Err(err) => return Err(EngineError::from(err)),
        }
    }
    Ok(None)
}

fn resolve_cloned_text(
    msg: &MessageSummary,
    edited: Option<&(String, Vec<MessageEntityData>)>,
    drop_captions: bool,
    position: usize,
) -> (String, Vec<MessageEntityData>) {
    // Only an explicit replacement caption is shared by the whole batch.
    // Original captions and their formatting belong to individual messages.
    if let Some(replacement) = edited {
        return if position == 0 {
            replacement.clone()
        } else {
            Default::default()
        };
    }
    if drop_captions {
        return (String::new(), Vec::new());
    }
    (msg.text.clone(), msg.entities.clone())
}

#[tokio::test]
async fn forward_content_tracks_media_attributes_but_ignores_refreshed_references() {
    use tdl_protocol::{AudioMeta, ChatBackend};
    let mut backend = tdl_testkit::InMemBackend::new(1);
    let from_peer = PeerRefData {
        id: 42,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    backend.seed_message(from_peer.clone(), 7, 1, 4096, "track.mp3");
    let msgs = backend
        .get_messages(&from_peer, &[7])
        .await
        .expect("message");
    let mut unit = ForwardUnit {
        from_peer,
        from_noforwards: true,
        msgs,
    };
    let original = unit.content_id();
    let media = unit.msgs[0].media.as_mut().expect("audio");
    media.location = media.location.with_file_reference(vec![9]);
    assert_eq!(unit.content_id(), original);
    unit.msgs[0].media.as_mut().expect("audio").audio_meta = Some(AudioMeta {
        duration_secs: 5,
        title: Some("updated".into()),
        performer: None,
        voice: false,
    });
    assert_ne!(unit.content_id(), original);

    unit.msgs[0].media = None;
    unit.msgs[0].geo_id = Some([1; 32]);
    let original = unit.content_id();
    unit.msgs[0].geo_id = Some([2; 32]);
    assert_ne!(unit.content_id(), original);
}
