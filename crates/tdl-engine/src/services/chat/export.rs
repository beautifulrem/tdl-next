use serde::Serialize;
use std::io::Write as _;
use std::path::PathBuf;
use tdl_protocol::{HistoryQuery, MessageSummary, PeerIdKind};

use super::atomic_json::{JsonPart, validate_output};
use crate::services::{linked_discussion, media_display_name, resolve_peer_str, retry_rpc};
use crate::takeout::TakeoutLease;
use crate::{CancelToken, EngineError, EngineHandle};

/// Export range mode for `EngineHandle::export_chat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatExportType {
    Time {
        start: Option<i32>,
        end: Option<i32>,
    },
    Id {
        min_id: Option<i32>,
        max_id: Option<i32>,
    },
    Last {
        count: usize,
    },
}

/// Headless options for `EngineHandle::export_chat`.
#[derive(Debug, Clone)]
pub struct ChatExportOptions {
    pub chat: Option<String>,
    pub export_type: ChatExportType,
    pub thread: Option<i32>,
    pub output: PathBuf,
    pub with_content: bool,
    pub raw: bool,
    pub all: bool,
    pub takeout: bool,
}

impl Default for ChatExportOptions {
    fn default() -> Self {
        Self {
            chat: None,
            export_type: ChatExportType::Time {
                start: None,
                end: None,
            },
            thread: None,
            output: PathBuf::from("tdln-export.json"),
            with_content: false,
            raw: false,
            all: false,
            takeout: false,
        }
    }
}

/// Summary returned by `EngineHandle::export_chat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChatExportSummary {
    #[serde(skip)]
    pub takeout_warning: Option<&'static str>,
    pub chat_id: i64,
    #[serde(serialize_with = "crate::services::serialize_path_display")]
    pub output_path: PathBuf,
    pub exported_count: usize,
}

#[derive(Debug, Serialize)]
struct ExportedChatMessage {
    id: i32,
    #[serde(rename = "type")]
    msg_type: &'static str,
    file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw: Option<serde_json::Value>,
}

pub(crate) async fn export_chat(
    engine: &EngineHandle,
    mut opts: ChatExportOptions,
    cancel: &CancelToken,
) -> Result<ChatExportSummary, EngineError> {
    if opts.thread.is_some_and(|t| t < 0) {
        return Err(EngineError::InvalidInput(
            "--topic must be positive".to_string(),
        ));
    }
    opts.export_type = normalize_export_type(opts.export_type)?;
    opts.thread = opts.thread.filter(|&t| t > 0);
    validate_output(&opts.output).await?;
    let peer = resolve_peer_str(engine, opts.chat.as_deref().unwrap_or(""), cancel).await?;
    let mut json_chat = (peer.id, peer.kind.as_str());
    if opts.thread.is_some() && peer.kind == PeerIdKind::Channel {
        let is_broadcast = retry_rpc(engine, None, cancel, || {
            engine.backend().get_channel_summary(&peer)
        })
        .await?
        .is_some_and(|s| s.is_broadcast);
        if is_broadcast {
            let linked = linked_discussion(engine, &peer, cancel).await?;
            json_chat = (linked.id, linked.kind.as_str());
        }
    }

    let takeout_lease = engine
        .acquire_optional_takeout(opts.takeout, cancel)
        .await?;

    let mut res = stream_export_chat_to_file(
        engine,
        &peer,
        json_chat,
        opts,
        takeout_lease.as_ref().map(TakeoutLease::id),
        cancel,
    )
    .await;

    if let Some(lease) = takeout_lease {
        let warning = lease.finish_with_notice(res.is_ok(), engine.bus()).await;
        if let Ok(summary) = &mut res {
            summary.takeout_warning = warning;
        }
    }

    res
}

async fn stream_export_chat_to_file(
    engine: &EngineHandle,
    peer: &tdl_protocol::PeerRefData,
    json_chat: (i64, &'static str),
    opts: ChatExportOptions,
    takeout_id: Option<tdl_protocol::TakeoutSessionId>,
    cancel: &CancelToken,
) -> Result<ChatExportSummary, EngineError> {
    let out_path = opts.output.clone();
    let mut part = tokio::task::spawn_blocking(move || JsonPart::open(&out_path))
        .await
        .map_err(|e| EngineError::Io(format!("open chat export file task panicked: {e}")))??;
    let out_str = opts.output.display().to_string();

    let (json_chat_id, json_chat_kind) = json_chat;
    let header = format!("{{\"id\":{json_chat_id},\"type\":\"{json_chat_kind}\",\"messages\":[");
    part = write_export_chunk(part, header.into_bytes(), &out_str).await?;

    let (offset_id, offset_date) = initial_history_offsets(&opts.export_type);
    let mut query = HistoryQuery {
        offset_id,
        offset_date,
        add_offset: 0,
        limit: 100,
        min_id: 0,
        takeout_id,
    };
    let mut exported_count = 0usize;

    loop {
        let batch = retry_rpc(engine, None, cancel, || match opts.thread {
            Some(tid) => engine.backend().get_replies(peer, tid, query),
            None => engine.backend().get_history(peer, query),
        })
        .await?;

        // A short page can still have a successor.
        let Some(next_id) = batch.last().map(|m| m.id) else {
            break;
        };
        let (page_buf, stop_pagination) = serialize_export_page(batch, &opts, &mut exported_count)?;
        part = write_export_chunk(part, page_buf, &out_str).await?;
        if stop_pagination {
            break;
        }

        if next_id <= 0 || (query.offset_id != 0 && next_id >= query.offset_id) {
            return Err(EngineError::Protocol(
                "message pagination did not advance".to_string(),
            ));
        }
        // Clear offset_date after page 1 so same-timestamp messages are never skipped.
        query.offset_date = 0;
        query.offset_id = next_id;
    }

    let output_path = opts.output;
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        part.file
            .write_all(b"]}")
            .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;
        part.publish(&output_path, &cancel)?;
        Ok(ChatExportSummary {
            takeout_warning: None,
            chat_id: json_chat_id,
            output_path,
            exported_count,
        })
    })
    .await
    .map_err(|e| EngineError::Io(format!("finalize chat export task panicked: {e}")))?
}

fn initial_history_offsets(export_type: &ChatExportType) -> (i32, i32) {
    // Telegram's offsets are exclusive. At i32::MAX start from the latest item.
    let after = |end: Option<i32>| end.and_then(|v| v.checked_add(1)).unwrap_or(0);
    match *export_type {
        ChatExportType::Time { end, .. } => (0, after(end)),
        ChatExportType::Id { max_id, .. } => (after(max_id), 0),
        ChatExportType::Last { .. } => (0, 0),
    }
}

async fn write_export_chunk(
    mut part: JsonPart,
    buf: Vec<u8>,
    out_str: &str,
) -> Result<JsonPart, EngineError> {
    if buf.is_empty() {
        return Ok(part);
    }
    tokio::task::spawn_blocking(move || {
        part.file.write_all(&buf)?;
        Ok::<_, std::io::Error>(part)
    })
    .await
    .map_err(|e| EngineError::Io(format!("write chat export task panicked: {e}")))?
    .map_err(|e| EngineError::from_io_with_path(out_str, e))
}

fn serialize_export_page(
    batch: Vec<MessageSummary>,
    opts: &ChatExportOptions,
    exported_count: &mut usize,
) -> Result<(Vec<u8>, bool), EngineError> {
    let mut stop_pagination = false;
    let mut page_buf = Vec::new();

    for msg in batch {
        let bounds = match opts.export_type {
            ChatExportType::Time { start, end } => Some((start, end, msg.date)),
            ChatExportType::Id { min_id, max_id } => Some((min_id, max_id, msg.id)),
            ChatExportType::Last { .. } => None,
        };
        if let Some((start, end, value)) = bounds {
            if start.is_some_and(|s| value < s) {
                stop_pagination = true;
                break;
            }
            if end.is_some_and(|e| value > e) {
                continue;
            }
        }

        if !opts.all && msg.media.is_none() {
            continue;
        }

        let file_str = if msg.media.is_some() {
            media_display_name(&msg)
        } else {
            String::new()
        };
        let raw = opts.raw.then(|| synthesize_raw_message_json(&msg));
        let item = ExportedChatMessage {
            id: msg.id,
            msg_type: "message",
            file: file_str,
            date: opts.with_content.then_some(msg.date),
            text: opts.with_content.then_some(msg.text),
            raw,
        };

        if *exported_count > 0 {
            page_buf.push(b',');
        }
        serde_json::to_writer(&mut page_buf, &item)
            .map_err(|e| EngineError::Io(format!("serialize export message: {e}")))?;
        *exported_count += 1;

        if matches!(opts.export_type, ChatExportType::Last { count } if *exported_count >= count) {
            stop_pagination = true;
            break;
        }
    }

    Ok((page_buf, stop_pagination))
}

fn synthesize_raw_message_json(msg: &MessageSummary) -> serde_json::Value {
    serde_json::json!({
        "id": msg.id,
        "peer_id": msg.peer.id,
        "from_id": msg.from_id,
        "date": msg.date,
        "message": msg.text,
        "grouped_id": msg.grouped_id,
        "reply_to_msg_id": msg.reply_to_msg_id,
        "reply_to_top_id": msg.reply_to_top_id,
        "views": msg.views,
        "forwards": msg.forwards,
        "mentioned": msg.mentioned,
        "silent": msg.silent,
        "from_scheduled": msg.from_scheduled,
        "pinned": msg.pinned,
        "noforwards": msg.noforwards,
    })
}

fn normalize_export_type(mut ty: ChatExportType) -> Result<ChatExportType, EngineError> {
    match &mut ty {
        ChatExportType::Id { min_id, max_id }
            if min_id.is_some_and(|id| id < 0) || max_id.is_some_and(|id| id < 0) =>
        {
            return Err(EngineError::InvalidInput(
                "chat export message IDs must be non-negative".to_string(),
            ));
        }
        ChatExportType::Last { count: 0 } => {
            return Err(EngineError::InvalidInput(
                "last export count must be at least 1".to_string(),
            ));
        }
        ChatExportType::Id {
            min_id: Some(a),
            max_id: Some(b),
        }
        | ChatExportType::Time {
            start: Some(a),
            end: Some(b),
        } if *a > *b => std::mem::swap(a, b),
        _ => {}
    }
    Ok(ty)
}
