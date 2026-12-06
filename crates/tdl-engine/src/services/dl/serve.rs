use std::collections::{HashMap, HashSet};

use tdl_core::MediaDescriptor;
use tdl_protocol::PeerIdKind;

use super::sources::collect_message_sources;
use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::serve_stream::{ServeAllowlist, ServeMediaEntry};
use crate::services::{media_display_name, retry_on_flood};
use crate::takeout::TakeoutLease;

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

    let (dialog_specs, _) =
        collect_message_sources(engine, sources, false, true, "downloaded", cancel).await?;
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

    let entries_res = collect_serve_entries(engine, &dialog_specs, cancel).await;
    let mut entries = match entries_res {
        Ok(entries) => entries,
        Err(err) => {
            if let Some(lease) = takeout_lease {
                let _ = lease.finish(false).await;
            }
            return Err(err);
        }
    };

    entries.sort_by_key(|e| (e.dialog_id, e.message_id));
    let allowlist = ServeAllowlist::new(entries.clone());
    Ok(ServeSession {
        allowlist,
        entries,
        takeout_lease,
    })
}

async fn collect_serve_entries(
    engine: &EngineHandle,
    dialog_specs: &[super::sources::DialogSourceSpec],
    cancel: &CancelToken,
) -> Result<Vec<ServeMediaEntry>, EngineError> {
    let mut entries = Vec::new();
    let mut seen: HashSet<(PeerIdKind, i64, i32)> = HashSet::new();
    let mut route_kinds: HashMap<(i64, i32), PeerIdKind> = HashMap::new();
    let mut skipped_unknown_size = 0usize;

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
                if msg.media.is_none() || !seen.insert((spec.peer.kind, spec.peer.id, msg.id)) {
                    continue;
                }
                if let Some(&prev_kind) = route_kinds.get(&(spec.peer.id, msg.id))
                    && prev_kind != spec.peer.kind
                {
                    return Err(EngineError::InvalidInput(format!(
                        "serve route /{}/{} collides across different peer kinds",
                        spec.peer.id, msg.id
                    )));
                }
                route_kinds.insert((spec.peer.id, msg.id), spec.peer.kind);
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

    if entries.is_empty() {
        let msg = if skipped_unknown_size > 0 {
            "no streamable media with known byte size found for serve"
        } else {
            "no downloadable media found for serve"
        };
        return Err(EngineError::InvalidInput(msg.to_string()));
    }
    Ok(entries)
}
