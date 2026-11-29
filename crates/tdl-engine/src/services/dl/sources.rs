use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::BufReader;

use tdl_core::{ExportStreamParser, LinkTarget, MessageSourceInput, parse_message_source};
use tdl_protocol::{MessageSummary, PeerIdKind, PeerRefData, TakeoutSessionId};

use crate::cancel::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::{expand_grouped_messages, peer_kind_tag, retry_on_flood};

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
                let mut peer = match retry_on_flood(engine, cancel, || {
                    engine.backend().resolve_peer(&link.target)
                })
                .await
                {
                    Ok(p) => p,
                    Err(err) => {
                        record_or_fail_source(
                            err,
                            raw,
                            partial,
                            &mut failed_sources,
                            &mut first_recoverable_err,
                        )?;
                        continue;
                    }
                };
                let msg_id = if let Some(comment_id) = link.comment_id {
                    let linked_res =
                        retry_on_flood(engine, cancel, || engine.backend().get_linked_chat(&peer))
                            .await
                            .and_then(|opt| {
                                opt.ok_or_else(|| {
                                    EngineError::NotFound(
                                        "channel has no linked discussion group".to_string(),
                                    )
                                })
                            });
                    match linked_res {
                        Ok(linked) => peer = linked,
                        Err(err) => {
                            record_or_fail_source(
                                err,
                                raw,
                                partial,
                                &mut failed_sources,
                                &mut first_recoverable_err,
                            )?;
                            continue;
                        }
                    }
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
                        export_media_only,
                    )?)
                })
                .await
                .map_err(|e| EngineError::Io(format!("export parser task panicked: {e}")))??;
                if ids.is_empty() {
                    continue;
                }
                let channel_target = LinkTarget::ChannelId(chat_id);
                let peer_res = match retry_on_flood(engine, cancel, || {
                    engine.backend().resolve_peer(&channel_target)
                })
                .await
                {
                    Ok(p) => Ok(p),
                    Err(EngineError::NotFound(_) | EngineError::PermissionDenied(_)) => {
                        let numeric_target = LinkTarget::NumericId(chat_id);
                        retry_on_flood(engine, cancel, || {
                            engine.backend().resolve_peer(&numeric_target)
                        })
                        .await
                    }
                    Err(err) => Err(err),
                };
                let peer = match peer_res {
                    Ok(p) => p,
                    Err(err) => {
                        record_or_fail_source(
                            err,
                            raw,
                            partial,
                            &mut failed_sources,
                            &mut first_recoverable_err,
                        )?;
                        continue;
                    }
                };
                let key = (peer.id, peer_kind_tag(peer.kind));
                let entry = grouped.entry(key).or_insert_with(|| (peer, Vec::new()));
                for id in ids {
                    entry.1.push((id, false));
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
            let Some(msg) = by_id.get(&req_id).cloned() else {
                deleted_ids.push(format!("{}/{}", spec.peer.id, req_id));
                continue;
            };

            let link_single = single_by_id.get(&req_id).copied().unwrap_or(false);
            let mut group_msgs = if expand_groups && !link_single && msg.grouped_id.is_some() {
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

    Ok(FetchedDialogGroups {
        groups,
        deleted_ids,
    })
}
