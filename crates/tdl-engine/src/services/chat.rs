mod atomic_json;
mod users;

use std::io::Write as _;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tdl_protocol::{HistoryQuery, MessageSummary, PeerIdKind, ProtocolError};

use atomic_json::{finalize_atomic_json_file, open_atomic_json_part};
pub(crate) use users::export_users;
pub use users::{ChatUsersOptions, ChatUsersSummary};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::services::{media_display_name, resolve_peer_str, retry_on_flood, retry_on_flood_raw};
use crate::takeout::TakeoutLease;

/// Forum topic descriptor returned by `list_chats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTopicRecord {
    pub id: i32,
    pub title: String,
}

/// Dialog descriptor returned by `EngineHandle::list_chats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatDialogRecord {
    pub id: i64,
    /// An unambiguous value accepted by `--chat` and `--to`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    #[serde(rename = "type")]
    pub dialog_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub visible_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<ChatTopicRecord>,
    /// Set only when Telegram could not return this forum's topics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topics_error: Option<String>,
}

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

pub(crate) async fn list_chats(
    engine: &EngineHandle,
    cancel: &CancelToken,
) -> Result<Vec<ChatDialogRecord>, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }

    let dialogs = retry_on_flood(engine, cancel, || engine.backend().list_dialogs()).await?;
    let mut out = Vec::new();

    for d in dialogs {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        let (dialog_type, username) = match d.peer.kind {
            PeerIdKind::User => ("private".to_string(), d.username.unwrap_or_default()),
            PeerIdKind::Chat => ("group".to_string(), "-".to_string()),
            PeerIdKind::Channel => {
                let kind = if d.is_broadcast {
                    "channel"
                } else if d.is_megagroup {
                    "group"
                } else {
                    "unknown"
                };
                (kind.to_string(), d.username.unwrap_or_default())
            }
        };

        let mut topics_error = None;
        let topics = if d.is_forum {
            match retry_on_flood_raw(engine, cancel, || {
                engine.backend().list_forum_topics(&d.peer)
            })
            .await?
            {
                Ok(ts) => ts
                    .into_iter()
                    .map(|t| ChatTopicRecord {
                        id: t.id,
                        title: t.title,
                    })
                    .collect(),
                Err(ProtocolError::NotFound(msg) | ProtocolError::PermissionDenied(msg)) => {
                    let warning = tdl_core::text::sanitize_single_line(&format!(
                        "unable to list forum topics for dialog {} ('{}'): {msg}",
                        d.peer.id, d.title
                    ));
                    engine.bus().emit(EngineEvent::LogNotice {
                        level: NoticeLevel::Warn,
                        task_id: None,
                        message: warning.clone(),
                    });
                    topics_error = Some(warning);
                    Vec::new()
                }
                Err(err) => return Err(EngineError::from(err)),
            }
        } else {
            Vec::new()
        };

        let record = ChatDialogRecord {
            id: d.peer.id,
            target: match d.peer.kind {
                PeerIdKind::User => format!("user:{}", d.peer.id),
                PeerIdKind::Chat => format!("-{}", d.peer.id),
                PeerIdKind::Channel => {
                    format!("-{}", 1_000_000_000_000i128 + i128::from(d.peer.id))
                }
            },
            dialog_type,
            visible_name: d.title,
            username,
            topics,
            topics_error,
        };

        out.push(record);
    }

    Ok(out)
}

/// Formats dialogs as a fixed-width table with a copyable target column.
///
/// Columns are padded by terminal display width, so CJK and emoji titles stay aligned,
/// and untrusted titles are sanitized for single-line display.
pub fn format_chats_table(dialogs: &[ChatDialogRecord]) -> String {
    use std::fmt::Write as _;
    use tdl_core::text::{pad_to_width, sanitize_single_line};

    let or_dash = |s: &str| {
        if s.is_empty() {
            "-".to_string()
        } else {
            s.to_string()
        }
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<12} {:<8} {:<20} {:<20} {:<20} Topics",
        "ID", "Type", "VisibleName", "Username", "Target"
    );
    for d in dialogs {
        let topics_str = if d.topics.is_empty() {
            "-".to_string()
        } else {
            d.topics
                .iter()
                .map(|t| format!("{}:{}", t.id, sanitize_single_line(&t.title)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(
            out,
            "{:<12} {:<8} {} {} {:<20} {}",
            d.id,
            d.dialog_type,
            pad_to_width(&or_dash(&d.visible_name), 20),
            pad_to_width(&or_dash(&d.username), 20),
            sanitize_single_line(&or_dash(&d.target)),
            topics_str
        );
    }
    out
}

/// Formats dialogs as JSON array.
pub fn format_chats_json(dialogs: &[ChatDialogRecord]) -> Result<String, EngineError> {
    super::format_json_pretty(dialogs, "chat list")
}

/// Formats dialogs as JSONL (one JSON object per line).
pub fn format_chats_jsonl(dialogs: &[ChatDialogRecord]) -> Result<String, EngineError> {
    super::format_jsonl(dialogs, "chat")
}

pub(crate) async fn export_chat(
    engine: &EngineHandle,
    opts: ChatExportOptions,
    cancel: &CancelToken,
) -> Result<ChatExportSummary, EngineError> {
    if opts.thread.is_some_and(|t| t < 0) {
        return Err(EngineError::InvalidInput(
            "--topic must be positive".to_string(),
        ));
    }
    let export_type = normalize_export_type(opts.export_type)?;
    let output_check = opts.output.clone();
    tokio::task::spawn_blocking(move || tdl_storage::validate_file_target_path(&output_check))
        .await
        .map_err(|e| EngineError::Io(format!("validate export output task panicked: {e}")))??;

    let peer = resolve_peer_str(engine, opts.chat.as_deref().unwrap_or(""), cancel).await?;

    let thread_id = opts.thread.filter(|&t| t > 0);
    let kind_str = |kind: PeerIdKind| match kind {
        PeerIdKind::Channel => "channel",
        PeerIdKind::Chat => "chat",
        PeerIdKind::User => "user",
    };
    let mut json_chat = (peer.id, kind_str(peer.kind));

    if thread_id.is_some() && peer.kind == PeerIdKind::Channel {
        let is_broadcast = retry_on_flood(engine, cancel, || {
            engine.backend().get_channel_summary(&peer)
        })
        .await?
        .is_some_and(|s| s.is_broadcast);
        if is_broadcast {
            let linked = retry_on_flood(engine, cancel, || engine.backend().get_linked_chat(&peer))
                .await?
                .ok_or_else(|| {
                    EngineError::NotFound("channel has no linked discussion group".to_string())
                })?;
            json_chat = (linked.id, kind_str(linked.kind));
        }
    }

    let takeout_lease = engine
        .acquire_optional_takeout(opts.takeout, cancel)
        .await?;

    let mut res = stream_export_chat_to_file(
        engine,
        &peer,
        json_chat,
        export_type,
        thread_id,
        &opts,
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

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
async fn stream_export_chat_to_file(
    engine: &EngineHandle,
    peer: &tdl_protocol::PeerRefData,
    json_chat: (i64, &'static str),
    export_type: ChatExportType,
    thread_id: Option<i32>,
    opts: &ChatExportOptions,
    takeout_id: Option<tdl_protocol::TakeoutSessionId>,
    cancel: &CancelToken,
) -> Result<ChatExportSummary, EngineError> {
    let out_path = opts.output.clone();
    let (opened_file, part) = tokio::task::spawn_blocking(move || open_atomic_json_part(&out_path))
        .await
        .map_err(|e| EngineError::Io(format!("open chat export file task panicked: {e}")))??;
    // Keep `std_file` declared after `part` so early returns close the handle before `TempPath` unlinks.
    let mut std_file = opened_file;
    let out_str = opts.output.display().to_string();

    let (json_chat_id, json_chat_kind) = json_chat;
    let header = format!("{{\"id\":{json_chat_id},\"type\":\"{json_chat_kind}\",\"messages\":[");
    std_file = write_export_chunk(std_file, header.into_bytes(), &out_str).await?;

    let (mut offset_id, mut offset_date) = initial_history_offsets(&export_type);

    let mut exported_count = 0usize;

    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }

        let query = HistoryQuery {
            offset_id,
            offset_date,
            add_offset: 0,
            limit: 100,
            min_id: 0,
            takeout_id,
        };

        let batch = match thread_id {
            Some(tid) => {
                retry_on_flood(engine, cancel, || {
                    engine.backend().get_replies(peer, tid, query)
                })
                .await?
            }
            None => {
                retry_on_flood(engine, cancel, || engine.backend().get_history(peer, query)).await?
            }
        };

        // Short-batch pagination rule: break ONLY on empty batch, never on batch.len() < 100.
        let Some(next_id) = batch.last().map(|m| m.id) else {
            break;
        };
        let (page_buf, stop_pagination) =
            serialize_export_page(batch, export_type, opts, &mut exported_count)?;

        if !page_buf.is_empty() {
            std_file = write_export_chunk(std_file, page_buf, &out_str).await?;
        }

        if stop_pagination {
            break;
        }

        if next_id <= 0 || (offset_id != 0 && next_id >= offset_id) {
            return Err(EngineError::Protocol(
                "message pagination did not advance".to_string(),
            ));
        }
        // Clear offset_date after page 1 so same-timestamp messages are never skipped.
        offset_date = 0;
        offset_id = next_id;
    }

    let target_out = opts.output.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = std_file.write_all(b"]}") {
            // Close the handle explicitly before `TempPath` drops (required for Windows unlink).
            drop(std_file);
            return Err(EngineError::from_io_with_path(&out_str, e));
        }
        finalize_atomic_json_file(std_file, part, &target_out)
    })
    .await
    .map_err(|e| EngineError::Io(format!("finalize chat export task panicked: {e}")))??;

    Ok(ChatExportSummary {
        takeout_warning: None,
        chat_id: json_chat_id,
        output_path: opts.output.clone(),
        exported_count,
    })
}

fn initial_history_offsets(export_type: &ChatExportType) -> (i32, i32) {
    match export_type {
        ChatExportType::Time { end, .. } => {
            let od = end.filter(|&e| e < i32::MAX).map_or(0, |e| e + 1);
            (0i32, od)
        }
        ChatExportType::Id { max_id, .. } => {
            let oi = max_id.filter(|&m| m < i32::MAX).map_or(0, |m| m + 1);
            (oi, 0i32)
        }
        ChatExportType::Last { .. } => (0i32, 0i32),
    }
}

async fn write_export_chunk(
    mut file: std::fs::File,
    buf: Vec<u8>,
    out_str: &str,
) -> Result<std::fs::File, EngineError> {
    tokio::task::spawn_blocking(move || {
        file.write_all(&buf)?;
        Ok::<std::fs::File, std::io::Error>(file)
    })
    .await
    .map_err(|e| EngineError::Io(format!("write chat export task panicked: {e}")))?
    .map_err(|e| EngineError::from_io_with_path(out_str, e))
}

fn serialize_export_page(
    batch: Vec<MessageSummary>,
    export_type: ChatExportType,
    opts: &ChatExportOptions,
    exported_count: &mut usize,
) -> Result<(Vec<u8>, bool), EngineError> {
    let mut stop_pagination = false;
    let mut page_buf = Vec::new();

    for msg in batch {
        match export_type {
            ChatExportType::Time { start, end } => {
                if start.is_some_and(|s| msg.date < s) {
                    stop_pagination = true;
                    break;
                }
                if end.is_some_and(|e| msg.date > e) {
                    continue;
                }
            }
            ChatExportType::Id { min_id, max_id } => {
                if min_id.is_some_and(|min| msg.id < min) {
                    stop_pagination = true;
                    break;
                }
                if max_id.is_some_and(|max| msg.id > max) {
                    continue;
                }
            }
            ChatExportType::Last { .. } => {}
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

        if matches!(export_type, ChatExportType::Last { count } if *exported_count >= count) {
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

fn normalize_export_type(ty: ChatExportType) -> Result<ChatExportType, EngineError> {
    match ty {
        ChatExportType::Time {
            start: Some(a),
            end: Some(b),
        } if a > b => Ok(ChatExportType::Time {
            start: Some(b),
            end: Some(a),
        }),
        ChatExportType::Id { min_id, max_id } => {
            if min_id.is_some_and(|id| id < 0) || max_id.is_some_and(|id| id < 0) {
                return Err(EngineError::InvalidInput(
                    "chat export message IDs must be non-negative".to_string(),
                ));
            }
            match (min_id, max_id) {
                (Some(a), Some(b)) if a > b => Ok(ChatExportType::Id {
                    min_id: Some(b),
                    max_id: Some(a),
                }),
                _ => Ok(ChatExportType::Id { min_id, max_id }),
            }
        }
        ChatExportType::Last { count: 0 } => Err(EngineError::InvalidInput(
            "last export count must be at least 1".to_string(),
        )),
        other => Ok(other),
    }
}
