use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufReader;

use tdl_core::{ExportStreamParser, LinkTarget, MessageSourceInput, parse_message_source};
use tdl_protocol::PeerRefData;

use crate::cancel::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::{peer_kind_tag, retry_on_flood};

#[derive(Debug, Clone)]
pub(super) struct DialogSourceSpec {
    pub(super) peer: PeerRefData,
    pub(super) items: Vec<(i32, bool)>,
}

type GroupedDialogSources = BTreeMap<(i64, u8), (PeerRefData, Vec<(i32, bool)>)>;

pub(super) async fn collect_download_sources(
    engine: &EngineHandle,
    sources: &[String],
    allow_partial: bool,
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
                    Err(err @ (EngineError::NotFound(_) | EngineError::PermissionDenied(_)))
                        if partial =>
                    {
                        failed_sources.push((raw.clone(), err.to_string()));
                        if first_recoverable_err.is_none() {
                            first_recoverable_err = Some(err);
                        }
                        continue;
                    }
                    Err(err) => return Err(err),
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
                        Err(
                            err @ (EngineError::NotFound(_) | EngineError::PermissionDenied(_)),
                        ) if partial => {
                            failed_sources.push((raw.clone(), err.to_string()));
                            if first_recoverable_err.is_none() {
                                first_recoverable_err = Some(err);
                            }
                            continue;
                        }
                        Err(err) => return Err(err),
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
                        true,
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
                    Err(err @ (EngineError::NotFound(_) | EngineError::PermissionDenied(_)))
                        if partial =>
                    {
                        failed_sources.push((raw.clone(), err.to_string()));
                        if first_recoverable_err.is_none() {
                            first_recoverable_err = Some(err);
                        }
                        continue;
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
