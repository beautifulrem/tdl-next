use std::collections::{BTreeMap, HashSet};
use std::io::BufReader;

use tdl_core::{ExportStreamParser, LinkTarget, MessageSourceInput, parse_message_source};
use tdl_protocol::{MessageSummary, PeerIdKind, PeerRefData, TakeoutSessionId};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::{peer_kind_tag, retry_on_flood};

#[derive(Debug, Clone)]
pub(crate) struct DialogSourceSpec {
    pub(crate) peer: PeerRefData,
    pub(crate) items: Vec<(i32, bool)>,
}

pub(crate) struct FetchedDialogGroups {
    pub(crate) groups: Vec<Vec<MessageSummary>>,
    pub(crate) deleted_ids: Vec<String>,
}

type GroupedDialogSources = BTreeMap<(i64, u8), (PeerRefData, Vec<(i32, bool)>)>;

fn record_or_fail_source(
    err: EngineError,
    raw: &str,
    partial: bool,
    failed_sources: &mut Vec<(String, String)>,
    first_recoverable_err: &mut Option<EngineError>,
) -> Result<(), EngineError> {
    if partial
        && matches!(
            err,
            EngineError::NotFound(_) | EngineError::PermissionDenied(_)
        )
    {
        failed_sources.push((raw.to_string(), err.to_string()));
        if first_recoverable_err.is_none() {
            *first_recoverable_err = Some(err);
        }
        Ok(())
    } else {
        Err(err)
    }
}

async fn resolve_link_source(
    engine: &EngineHandle,
    target: &LinkTarget,
    message_id: i32,
    comment_id: Option<i32>,
    cancel: &CancelToken,
) -> Result<(PeerRefData, i32), EngineError> {
    let mut peer = retry_on_flood(engine, cancel, || engine.backend().resolve_peer(target)).await?;
    let msg_id = if let Some(comment_id) = comment_id {
        let linked = retry_on_flood(engine, cancel, || engine.backend().get_linked_chat(&peer))
            .await?
            .ok_or_else(|| {
                EngineError::NotFound("channel has no linked discussion group".to_string())
            })?;
        peer = linked;
        comment_id
    } else {
        message_id
    };
    Ok((peer, msg_id))
}

async fn resolve_export_source(
    engine: &EngineHandle,
    path: std::path::PathBuf,
    export_media_only: bool,
    cancel: &CancelToken,
) -> Result<Option<(PeerRefData, Vec<i32>)>, EngineError> {
    let (chat_id, kind, ids) = tokio::task::spawn_blocking(move || {
        let file = crate::disk::open_regular_file(&path, "export file")?;
        Ok::<_, EngineError>(ExportStreamParser::collect_typed_message_ids(
            BufReader::new(file),
            export_media_only,
        )?)
    })
    .await
    .map_err(|e| EngineError::Io(format!("export parser task panicked: {e}")))??;
    if ids.is_empty() {
        return Ok(None);
    }
    if let Some(kind) = kind {
        // Typed exports declare the chat kind: peer-id sequences overlap between
        // kinds, so a same-numbered peer of another kind must never match.
        let id = match kind {
            PeerIdKind::Channel if chat_id < -1_000_000_000_000 => {
                chat_id.checked_neg().map(|id| id - 1_000_000_000_000)
            }
            PeerIdKind::Chat => chat_id.checked_abs(),
            _ => Some(chat_id),
        }
        .filter(|id| *id > 0)
        .ok_or_else(|| EngineError::InvalidInput("invalid typed export chat id".into()))?;
        let target = match kind {
            PeerIdKind::Channel => LinkTarget::ChannelId(id),
            PeerIdKind::Chat => LinkTarget::NumericId(-id),
            PeerIdKind::User => LinkTarget::UserId(id),
        };
        let mut peer =
            retry_on_flood(engine, cancel, || engine.backend().resolve_peer(&target)).await?;
        if peer.id != id || peer.kind != kind {
            peer = retry_on_flood(engine, cancel, || engine.backend().list_dialogs())
                .await?
                .into_iter()
                .map(|d| d.peer)
                .find(|p| p.id == id && p.kind == kind)
                .ok_or_else(|| {
                    EngineError::NotFound(format!(
                        "no matching {kind:?} dialog for export {chat_id}"
                    ))
                })?;
        }
        return Ok(Some((peer, ids)));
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
    Ok(Some((peer, ids)))
}

pub(crate) async fn collect_message_sources(
    engine: &EngineHandle,
    sources: &[String],
    allow_partial: bool,
    export_media_only: bool,
    bare_peer_verb: &str,
    cancel: &CancelToken,
) -> Result<(Vec<DialogSourceSpec>, Vec<(String, String)>), EngineError> {
    let mut grouped: GroupedDialogSources = BTreeMap::new();
    let mut failed_sources: Vec<(String, String)> = Vec::new();
    let mut first_recoverable_err: Option<EngineError> = None;
    let partial = allow_partial && sources.len() > 1;

    for raw in sources {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        match parse_message_source(raw)? {
            MessageSourceInput::Link(link) => {
                match resolve_link_source(
                    engine,
                    &link.target,
                    link.message_id,
                    link.comment_id,
                    cancel,
                )
                .await
                {
                    Ok((peer, msg_id)) => {
                        let key = (peer.id, peer_kind_tag(peer.kind));
                        grouped
                            .entry(key)
                            .or_insert_with(|| (peer, Vec::new()))
                            .1
                            .push((msg_id, link.single));
                    }
                    Err(err) => record_or_fail_source(
                        err,
                        raw,
                        partial,
                        &mut failed_sources,
                        &mut first_recoverable_err,
                    )?,
                }
            }
            MessageSourceInput::ExportFile(path) => {
                match resolve_export_source(engine, path, export_media_only, cancel).await {
                    Ok(Some((peer, ids))) => {
                        let key = (peer.id, peer_kind_tag(peer.kind));
                        let entry = grouped.entry(key).or_insert_with(|| (peer, Vec::new()));
                        entry.1.extend(ids.into_iter().map(|id| (id, false)));
                    }
                    Ok(None) => {}
                    Err(err) => record_or_fail_source(
                        err,
                        raw,
                        partial,
                        &mut failed_sources,
                        &mut first_recoverable_err,
                    )?,
                }
            }
            MessageSourceInput::Peer(p) => {
                return Err(EngineError::InvalidInput(format!(
                    "bare peer '@{p}' without a message ID cannot be {bare_peer_verb} directly"
                )));
            }
        }
    }

    if grouped.is_empty()
        && let Some(err) = first_recoverable_err
    {
        return Err(err);
    }

    Ok((
        grouped
            .into_values()
            .map(|(peer, items)| DialogSourceSpec { peer, items })
            .collect(),
        failed_sources,
    ))
}

pub(crate) async fn fetch_dialog_message_groups(
    engine: &EngineHandle,
    spec: &DialogSourceSpec,
    desc: bool,
    expand_groups: bool,
    takeout_id: Option<TakeoutSessionId>,
    seen_messages: &mut HashSet<(PeerIdKind, i64, i32)>,
    cancel: &CancelToken,
) -> Result<FetchedDialogGroups, EngineError> {
    let mut single_by_id: BTreeMap<i32, bool> = BTreeMap::new();
    for &(id, single) in &spec.items {
        single_by_id
            .entry(id)
            .and_modify(|s| *s = *s && single)
            .or_insert(single);
    }
    let mut req_ids: Vec<i32> = single_by_id.keys().copied().collect();
    if desc {
        req_ids.reverse();
    }

    let mut groups = Vec::new();
    let mut single_links = Vec::new();
    let mut deleted_ids = Vec::new();

    for chunk in req_ids.chunks(100) {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let fetched = retry_on_flood(engine, cancel, || {
            engine.backend().get_messages(&spec.peer, chunk)
        })
        .await?;
        let by_id: BTreeMap<i32, MessageSummary> = fetched.into_iter().map(|m| (m.id, m)).collect();

        for &req_id in chunk {
            if seen_messages.contains(&(spec.peer.kind, spec.peer.id, req_id)) {
                continue;
            }
            let Some(msg) = by_id.get(&req_id).cloned() else {
                deleted_ids.push(format!("{}/{}", spec.peer.id, req_id));
                continue;
            };

            let link_single = single_by_id.get(&req_id).copied().unwrap_or(false);
            // A normal link can still select this item as part of its album,
            // even if the anchor appears in a later page of requested IDs.
            if expand_groups && link_single && msg.grouped_id.is_some() {
                single_links.push(msg);
                continue;
            }
            let mut group_msgs = if expand_groups && msg.grouped_id.is_some() {
                let mut expanded =
                    expand_grouped_messages(engine, &spec.peer, &msg, takeout_id, cancel).await?;
                if desc {
                    expanded.reverse();
                }
                expanded
            } else {
                vec![msg]
            };

            group_msgs.retain(|m| seen_messages.insert((spec.peer.kind, spec.peer.id, m.id)));
            if !group_msgs.is_empty() {
                groups.push(group_msgs);
            }
        }
    }

    if !single_links.is_empty() {
        for msg in single_links {
            if seen_messages.insert((spec.peer.kind, spec.peer.id, msg.id)) {
                groups.push(vec![msg]);
            }
        }
        groups.sort_by_key(|group| group[0].id);
        if desc {
            groups.reverse();
        }
    }

    Ok(FetchedDialogGroups {
        groups,
        deleted_ids,
    })
}

async fn expand_grouped_messages(
    engine: &EngineHandle,
    peer: &PeerRefData,
    anchor: &MessageSummary,
    takeout_id: Option<TakeoutSessionId>,
    cancel: &CancelToken,
) -> Result<Vec<MessageSummary>, EngineError> {
    let Some(gid) = anchor.grouped_id else {
        return Ok(vec![anchor.clone()]);
    };

    let mut by_id: BTreeMap<i32, MessageSummary> = BTreeMap::new();
    by_id.insert(anchor.id, anchor.clone());

    const STEP: i32 = 30;
    for upward in [true, false] {
        let mut cursor = anchor.id;
        for _ in 0..16 {
            if (upward && cursor == i32::MAX) || (!upward && cursor <= 1) {
                break;
            }
            // Adjacent messages can be far apart in ID space. A negative
            // offset includes the anchor, which the exclusive min_id removes.
            let query = tdl_protocol::HistoryQuery {
                offset_id: cursor,
                offset_date: 0,
                add_offset: if upward { -STEP } else { 0 },
                limit: STEP,
                min_id: if upward { cursor } else { 0 },
                takeout_id,
            };
            let batch = album_history_window(engine, peer, query, cancel).await?;
            let edge = if upward {
                batch.iter().map(|m| m.id).max()
            } else {
                batch.iter().map(|m| m.id).min()
            };
            let Some(edge) = edge else { break };
            for msg in batch {
                if msg.grouped_id == Some(gid) {
                    by_id.insert(msg.id, msg);
                }
            }
            if !by_id.contains_key(&edge) {
                break;
            }
            cursor = edge;
        }
    }

    Ok(by_id.into_values().collect())
}

/// History is returned newest first. A short first page can contain only
/// unrelated messages above the album, so finish the window before deciding
/// whether its far edge belongs to the group.
async fn album_history_window(
    engine: &EngineHandle,
    peer: &PeerRefData,
    mut query: tdl_protocol::HistoryQuery,
    cancel: &CancelToken,
) -> Result<Vec<MessageSummary>, EngineError> {
    let mut window = Vec::new();
    while query.limit > 0 {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let mut page =
            retry_on_flood(engine, cancel, || engine.backend().get_history(peer, query)).await?;
        page.retain(|m| m.id > query.min_id && (query.add_offset < 0 || m.id < query.offset_id));
        let Some(oldest) = page.iter().map(|m| m.id).min() else {
            break;
        };
        query.limit -= page.len() as i32;
        window.extend(page);
        if oldest <= query.min_id + 1 {
            break;
        }
        // Continue a short first page in descending order toward the anchor.
        query.add_offset = 0;
        query.offset_id = oldest;
    }
    Ok(window)
}
