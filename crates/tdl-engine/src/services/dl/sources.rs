use std::collections::{BTreeMap, HashSet};
use std::io::BufReader;

use tdl_core::{ExportStreamParser, LinkTarget, MessageSourceInput, parse_message_source};
use tdl_protocol::{HistoryQuery, MessageSummary, PeerIdKind, PeerRefData, TakeoutSessionId};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::history::{HistoryPages, thread_chat};
use crate::services::{
    ensure_chat_allowed, linked_discussion, peer_kind_tag, resolve_peer_str, resolve_target,
    retry_rpc,
};

pub(super) const MESSAGE_BATCH_SIZE: usize = 100;

#[derive(Debug, Clone)]
pub(crate) struct DialogSourceSpec {
    pub(crate) peer: PeerRefData,
    pub(crate) items: Vec<(i32, bool)>,
    /// Also take every media message found here.
    pub(crate) history: Option<ChatHistory>,
}

/// A whole chat, or one of its threads. For comments on a channel post, `peer` is the channel
/// while the messages belong to its discussion group.
#[derive(Debug, Clone)]
pub(crate) struct ChatHistory {
    pub(super) peer: PeerRefData,
    pub(super) thread: Option<i32>,
    /// Only messages after this one.
    pub(super) min_id: i32,
}

pub(crate) struct FetchedDialogGroups {
    pub(crate) groups: Vec<Vec<MessageSummary>>,
    pub(crate) deleted_ids: Vec<String>,
    /// The newest message found in the listed history, with or without media.
    pub(crate) newest_id: i32,
}

async fn resolve_link_source(
    engine: &EngineHandle,
    link: &tdl_protocol::ParsedLink,
    cancel: &CancelToken,
) -> Result<(PeerRefData, i32), EngineError> {
    let peer = resolve_target(engine, &link.target, cancel).await?;
    match link.comment_id {
        Some(id) => {
            // The link names a message of the discussion group by its ID, whichever post
            // it is under, so the group needs its own place in `TDLN_ALLOWED_CHATS`.
            let group = linked_discussion(engine, &peer, cancel).await?;
            ensure_chat_allowed(engine, &group)?;
            Ok((group, id))
        }
        None => Ok((peer, link.message_id)),
    }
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
        let mut peer = resolve_target(engine, &target, cancel).await?;
        if peer.id != id || peer.kind != kind {
            peer = retry_rpc(engine, None, cancel, || engine.backend().list_dialogs())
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
    let peer = match resolve_target(engine, &LinkTarget::ChannelId(chat_id), cancel).await {
        Ok(p) => p,
        Err(EngineError::NotFound(_) | EngineError::PermissionDenied(_)) => {
            resolve_target(engine, &LinkTarget::NumericId(chat_id), cancel).await?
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
) -> Result<(Vec<DialogSourceSpec>, Vec<(String, EngineError)>), EngineError> {
    let mut grouped = BTreeMap::new();
    let mut add = |peer: PeerRefData, ids: &[i32], single| {
        let key = (peer.id, peer_kind_tag(peer.kind));
        let dialog = grouped.entry(key).or_insert_with(|| DialogSourceSpec {
            peer,
            items: Vec::new(),
            history: None,
        });
        dialog.items.extend(ids.iter().map(|&id| (id, single)));
    };
    let mut failed_sources = Vec::new();
    let partial = allow_partial && sources.len() > 1;

    for raw in sources {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let result = match parse_message_source(raw)? {
            MessageSourceInput::Link(link) => resolve_link_source(engine, &link, cancel)
                .await
                .map(|(peer, id)| add(peer, &[id], link.single)),
            MessageSourceInput::ExportFile(path) => {
                resolve_export_source(engine, path, export_media_only, cancel)
                    .await
                    .map(|source| {
                        if let Some((peer, ids)) = source {
                            add(peer, &ids, false);
                        }
                    })
            }
            MessageSourceInput::Peer(p) => {
                return Err(EngineError::InvalidInput(format!(
                    "bare peer '@{p}' without a message ID cannot be {bare_peer_verb}"
                )));
            }
        };
        match result {
            Err(err @ (EngineError::NotFound(_) | EngineError::PermissionDenied(_))) if partial => {
                failed_sources.push((raw.clone(), err));
            }
            other => other?,
        }
    }

    if grouped.is_empty()
        && let Some((_, err)) = failed_sources.first()
    {
        return Err(err.clone());
    }
    Ok((grouped.into_values().collect(), failed_sources))
}

/// Finds a chat or thread, and the chat that holds its messages.
pub(crate) async fn resolve_chat_source(
    engine: &EngineHandle,
    chat: &str,
    thread: Option<i32>,
    cancel: &CancelToken,
) -> Result<(PeerRefData, ChatHistory), EngineError> {
    let peer = resolve_peer_str(engine, chat, cancel).await?;
    let history = ChatHistory {
        peer,
        thread,
        min_id: 0,
    };
    Ok((
        thread_chat(engine, &history.peer, thread, cancel).await?,
        history,
    ))
}

/// Lists the media messages of a chat or thread, newest first, and the ID of the newest message.
async fn list_chat_media(
    engine: &EngineHandle,
    history: &ChatHistory,
    takeout_id: Option<TakeoutSessionId>,
    cancel: &CancelToken,
) -> Result<(Vec<MessageSummary>, i32), EngineError> {
    let mut pages = HistoryPages {
        engine,
        peer: &history.peer,
        thread: history.thread,
        query: HistoryQuery {
            limit: 100,
            min_id: history.min_id,
            takeout_id,
            ..HistoryQuery::default()
        },
        cancel,
    };
    let mut found = Vec::new();
    let mut newest_id = 0;
    loop {
        let page = pages.next().await?;
        let Some(first) = page.first() else {
            return Ok((found, newest_id));
        };
        newest_id = newest_id.max(first.id);
        found.extend(page.into_iter().filter(|m| m.media.is_some()));
        // Both bounds are exclusive. No older ID can fit between them now.
        if pages.query.offset_id <= history.min_id.saturating_add(1) {
            return Ok((found, newest_id));
        }
    }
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
            .and_modify(|s| *s &= single)
            .or_insert(single);
    }
    let mut req_ids: Vec<i32> = single_by_id.keys().copied().collect();
    if desc {
        req_ids.reverse();
    }

    let mut groups = Vec::new();
    let mut single_links = Vec::new();
    let mut deleted_ids = Vec::new();

    for chunk in req_ids.chunks(MESSAGE_BATCH_SIZE) {
        let fetched = retry_rpc(engine, None, cancel, || {
            engine.backend().get_messages(&spec.peer, chunk)
        })
        .await?;
        let mut by_id: BTreeMap<_, _> = fetched.into_iter().map(|m| (m.id, m)).collect();

        for &req_id in chunk {
            if seen_messages.contains(&(spec.peer.kind, spec.peer.id, req_id)) {
                continue;
            }
            let Some(msg) = by_id.remove(&req_id) else {
                deleted_ids.push(format!("{}/{}", spec.peer.id, req_id));
                continue;
            };

            let mut group_msgs = if expand_groups && let Some(gid) = msg.grouped_id {
                // A normal link on a later page can still select this album.
                if single_by_id.get(&req_id) == Some(&true) {
                    single_links.push(msg);
                    continue;
                }
                let mut expanded =
                    expand_grouped_messages(engine, &spec.peer, msg, gid, takeout_id, cancel)
                        .await?;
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

    let mut newest_id = 0;
    if let Some(history) = &spec.history {
        let mut found;
        (found, newest_id) = list_chat_media(engine, history, takeout_id, cancel).await?;
        if !desc {
            found.reverse();
        }
        if !found.is_empty() {
            groups.push(found);
        }
    }

    Ok(FetchedDialogGroups {
        groups,
        deleted_ids,
        newest_id,
    })
}

async fn expand_grouped_messages(
    engine: &EngineHandle,
    peer: &PeerRefData,
    anchor: MessageSummary,
    gid: i64,
    takeout_id: Option<TakeoutSessionId>,
    cancel: &CancelToken,
) -> Result<Vec<MessageSummary>, EngineError> {
    let anchor_id = anchor.id;
    let mut by_id = BTreeMap::from([(anchor_id, anchor)]);

    const STEP: i32 = 30;
    for upward in [true, false] {
        let mut cursor = anchor_id;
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
        let mut page = retry_rpc(engine, None, cancel, || {
            engine.backend().get_history(peer, query)
        })
        .await?;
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
