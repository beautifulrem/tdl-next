use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tdl_core::{ChatDialog, ChatTopic, CompiledExpr, ExprEvaluator, TransferId};
use tdl_protocol::{HistoryQuery, ParticipantFilter, PeerIdKind, ProtocolError, UserSummary};

use crate::cancel::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::services::{
    media_display_name, message_to_env_message, resolve_peer_str, retry_on_flood,
    retry_on_flood_raw,
};
use crate::takeout::TakeoutLease;

/// Forum topic descriptor returned by `list_chats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTopicRecord {
    pub id: i32,
    pub title: String,
}

/// Dialog descriptor returned by `EngineHandle::list_chats` (matching Go `app/chat/ls.go` JSON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatDialogRecord {
    pub id: i64,
    #[serde(rename = "type")]
    pub dialog_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub visible_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<ChatTopicRecord>,
}

impl ChatDialogRecord {
    /// Converts to `tdl_core::ChatDialog` for `expr` filter evaluation.
    pub fn to_expr_dialog(&self) -> ChatDialog {
        ChatDialog {
            id: self.id,
            dialog_type: self.dialog_type.clone(),
            visible_name: self.visible_name.clone(),
            username: self.username.clone(),
            topics: self
                .topics
                .iter()
                .map(|t| ChatTopic {
                    id: t.id,
                    title: t.title.clone(),
                })
                .collect(),
        }
    }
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
    pub filter_expr: Option<String>,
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
            filter_expr: None,
            output: PathBuf::from("tdl-export.json"),
            with_content: false,
            raw: false,
            all: false,
            takeout: false,
        }
    }
}

/// Summary returned by `EngineHandle::export_chat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatExportSummary {
    pub chat_id: i64,
    pub output_path: PathBuf,
    pub exported_count: usize,
}

/// Headless options for `EngineHandle::export_users`.
#[derive(Debug, Clone)]
pub struct ChatUsersOptions {
    pub chat: String,
    pub output: PathBuf,
    pub raw: bool,
}

/// Summary returned by `EngineHandle::export_users`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatUsersSummary {
    pub chat_id: i64,
    pub output_path: PathBuf,
    pub users_count: usize,
    pub admins_count: usize,
    pub kicked_count: usize,
    pub banned_count: usize,
    pub bots_count: usize,
    pub skipped_buckets: Vec<String>,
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

#[derive(Debug, Serialize)]
struct ExportedUserRecord {
    id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_name: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    bot: bool,
}

impl From<UserSummary> for ExportedUserRecord {
    fn from(u: UserSummary) -> Self {
        Self {
            id: u.id,
            username: u.username,
            phone: u.phone,
            first_name: u.first_name,
            last_name: u.last_name,
            bot: u.is_bot,
        }
    }
}

struct PartFileGuard {
    path: PathBuf,
    active: bool,
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub(crate) async fn list_chats(
    engine: &EngineHandle,
    filter_expr: Option<&str>,
    cancel: &CancelToken,
) -> Result<Vec<ChatDialogRecord>, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let compiled_filter: Option<CompiledExpr> = match filter_expr {
        Some(expr) if !expr.trim().is_empty() => Some(ExprEvaluator::compile(expr)?),
        _ => None,
    };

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
                Err(ProtocolError::NotFound(_) | ProtocolError::PermissionDenied(_)) => {
                    continue;
                }
                Err(err) => return Err(EngineError::from(err)),
            }
        } else {
            Vec::new()
        };

        let record = ChatDialogRecord {
            id: d.peer.id,
            dialog_type,
            visible_name: d.title,
            username,
            topics,
        };

        if let Some(ref expr) = compiled_filter {
            let env = record.to_expr_dialog();
            if !expr.eval_bool_env(&env)? {
                continue;
            }
        }
        out.push(record);
    }

    Ok(out)
}

/// Formats dialogs as a fixed-width table matching Go `app/chat/ls.go`.
pub fn format_chats_table(dialogs: &[ChatDialogRecord]) -> String {
    let mut out = String::new();
    use std::fmt::Write as _;
    let _ = writeln!(
        out,
        "{:<12} {:<8} {:<20} {:<20} Topics",
        "ID", "Type", "VisibleName", "Username"
    );
    for d in dialogs {
        let name = if d.visible_name.is_empty() {
            "-"
        } else {
            d.visible_name.as_str()
        };
        let uname = if d.username.is_empty() {
            "-"
        } else {
            d.username.as_str()
        };
        let topics_str = if d.topics.is_empty() {
            "-".to_string()
        } else {
            d.topics
                .iter()
                .map(|t| format!("{}:{}", t.id, t.title))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(
            out,
            "{:<12} {:<8} {:<20} {:<20} {}",
            d.id, d.dialog_type, name, uname, topics_str
        );
    }
    out
}

/// Formats dialogs as JSON array.
pub fn format_chats_json(dialogs: &[ChatDialogRecord]) -> Result<String, EngineError> {
    serde_json::to_string_pretty(dialogs)
        .map_err(|e| EngineError::Io(format!("failed to serialize chat list JSON: {e}")))
}

/// Formats dialogs as JSONL (one JSON object per line).
pub fn format_chats_jsonl(dialogs: &[ChatDialogRecord]) -> Result<String, EngineError> {
    let mut out = String::new();
    for d in dialogs {
        let line = serde_json::to_string(d)
            .map_err(|e| EngineError::Io(format!("failed to serialize chat JSONL: {e}")))?;
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

pub(crate) async fn export_chat(
    engine: &EngineHandle,
    opts: ChatExportOptions,
    cancel: &CancelToken,
) -> Result<ChatExportSummary, EngineError> {
    let export_type = normalize_export_type(opts.export_type)?;
    let compiled_filter: Option<CompiledExpr> = match opts.filter_expr.as_deref() {
        Some(expr) if !expr.trim().is_empty() => Some(ExprEvaluator::compile(expr)?),
        _ => None,
    };

    let peer = resolve_peer_str(engine, opts.chat.as_deref().unwrap_or(""), cancel).await?;

    let thread_id = opts.thread.filter(|&t| t > 0);
    let mut json_chat_id = peer.id;

    if thread_id.is_some() && peer.kind == PeerIdKind::Channel {
        let dialog_opt = retry_on_flood_raw(engine, cancel, || engine.backend().list_dialogs())
            .await?
            .ok()
            .and_then(|ds| {
                ds.into_iter()
                    .find(|d| d.peer.kind == PeerIdKind::Channel && d.peer.id == peer.id)
            });

        match dialog_opt {
            Some(d) if d.is_broadcast => {
                let linked =
                    retry_on_flood(engine, cancel, || engine.backend().get_linked_chat(&peer))
                        .await?
                        .ok_or_else(|| {
                            EngineError::NotFound(
                                "channel has no linked discussion group".to_string(),
                            )
                        })?;
                json_chat_id = linked.id;
            }
            Some(_) => {
                // Known non-broadcast megagroup/forum in dialogs: keep peer.id
            }
            None => {
                // Not in user's dialogs (e.g., unjoined public broadcast channel or unjoined megagroup):
                // check `is_broadcast` first so megagroup back-links never overwrite `json_chat_id`.
                let is_broadcast = retry_on_flood(engine, cancel, || {
                    engine.backend().get_channel_summary(&peer)
                })
                .await?
                .is_some_and(|s| s.is_broadcast);
                if is_broadcast {
                    let linked =
                        retry_on_flood(engine, cancel, || engine.backend().get_linked_chat(&peer))
                            .await?
                            .ok_or_else(|| {
                                EngineError::NotFound(
                                    "channel has no linked discussion group".to_string(),
                                )
                            })?;
                    json_chat_id = linked.id;
                }
            }
        }
    }

    let takeout_lease: Option<TakeoutLease> = if opts.takeout {
        let cfg = engine.config().takeout.clone().unwrap_or_default();
        Some(engine.acquire_takeout(cfg, cancel).await?)
    } else {
        None
    };

    let res = stream_export_chat_to_file(
        engine,
        &peer,
        json_chat_id,
        export_type,
        thread_id,
        compiled_filter.as_ref(),
        &opts,
        takeout_lease.as_ref().map(TakeoutLease::id),
        cancel,
    )
    .await;

    if let Some(lease) = takeout_lease {
        let _ = lease.finish(res.is_ok()).await;
    }

    res
}

#[allow(clippy::too_many_arguments)]
async fn stream_export_chat_to_file(
    engine: &EngineHandle,
    peer: &tdl_protocol::PeerRefData,
    json_chat_id: i64,
    export_type: ChatExportType,
    thread_id: Option<i32>,
    compiled_filter: Option<&CompiledExpr>,
    opts: &ChatExportOptions,
    takeout_id: Option<tdl_protocol::TakeoutSessionId>,
    cancel: &CancelToken,
) -> Result<ChatExportSummary, EngineError> {
    let (part_path, mut writer, mut guard) = open_atomic_json_part(&opts.output)?;
    let out_str = opts.output.display().to_string();

    write!(writer, "{{\"id\":{json_chat_id},\"messages\":[")
        .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;

    let (mut offset_id, mut offset_date) = match export_type {
        ChatExportType::Time { end, .. } => {
            let od = end.filter(|&e| e < i32::MAX).map_or(0, |e| e + 1);
            (0i32, od)
        }
        ChatExportType::Id { max_id, .. } => {
            let oi = max_id.filter(|&m| m < i32::MAX).map_or(0, |m| m + 1);
            (oi, 0i32)
        }
        ChatExportType::Last { .. } => (0i32, 0i32),
    };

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
            max_id: 0,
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
        if batch.is_empty() {
            break;
        }

        let last_msg_id = batch.last().map(|m| m.id);
        let mut stop_pagination = false;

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
                ChatExportType::Last { count } => {
                    if exported_count >= count {
                        stop_pagination = true;
                        break;
                    }
                }
            }

            if !opts.all && msg.media.is_none() {
                continue;
            }

            if let Some(expr) = compiled_filter {
                let env = message_to_env_message(&msg);
                if !expr.eval_bool_env(&env)? {
                    continue;
                }
            }

            let file_str = if msg.media.is_some() {
                media_display_name(&msg)
            } else {
                String::new()
            };
            let item = ExportedChatMessage {
                id: msg.id,
                msg_type: "message",
                file: file_str,
                date: opts.with_content.then_some(msg.date),
                text: opts.with_content.then(|| msg.text.clone()),
                raw: opts.raw.then(|| msg.raw_json.clone()).flatten(),
            };

            if exported_count > 0 {
                writer
                    .write_all(b",")
                    .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;
            }
            serde_json::to_writer(&mut writer, &item)
                .map_err(|e| EngineError::Io(format!("serialize export message: {e}")))?;
            exported_count += 1;

            if matches!(export_type, ChatExportType::Last { count } if exported_count >= count) {
                stop_pagination = true;
                break;
            }
        }

        if stop_pagination {
            break;
        }

        let Some(next_id) = last_msg_id else {
            break;
        };
        if next_id <= 0 || (offset_id != 0 && next_id >= offset_id) {
            return Err(EngineError::Protocol(
                "message pagination did not advance".to_string(),
            ));
        }
        // Clear offset_date after page 1 so same-timestamp messages are never skipped.
        offset_date = 0;
        offset_id = next_id;
    }

    writer
        .write_all(b"]}")
        .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;
    finalize_atomic_json_part(writer, &part_path, &opts.output, &mut guard)?;

    Ok(ChatExportSummary {
        chat_id: json_chat_id,
        output_path: opts.output.clone(),
        exported_count,
    })
}

pub(crate) async fn export_users(
    engine: &EngineHandle,
    opts: ChatUsersOptions,
    cancel: &CancelToken,
) -> Result<ChatUsersSummary, EngineError> {
    if opts.chat.trim().is_empty() {
        return Err(EngineError::InvalidInput("missing chat target".to_string()));
    }
    let peer = resolve_peer_str(engine, &opts.chat, cancel).await?;
    if peer.kind == PeerIdKind::User {
        return Err(EngineError::InvalidInput(
            "invalid type of chat: channels and groups are supported only".to_string(),
        ));
    }

    let mut buckets: [(&'static str, ParticipantFilter, Vec<UserSummary>); 5] = [
        ("users", ParticipantFilter::Default, Vec::new()),
        ("admins", ParticipantFilter::Admins, Vec::new()),
        (
            "kicked",
            ParticipantFilter::Kicked {
                query: String::new(),
            },
            Vec::new(),
        ),
        (
            "banned",
            ParticipantFilter::Banned {
                query: String::new(),
            },
            Vec::new(),
        ),
        ("bots", ParticipantFilter::Bots, Vec::new()),
    ];

    let mut skipped_buckets = Vec::new();
    for (bucket_name, filter, dest) in &mut buckets {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        if peer.kind == PeerIdKind::Chat && *bucket_name != "users" {
            continue;
        }
        match retry_on_flood_raw(engine, cancel, || {
            engine.backend().list_participants(&peer, filter.clone())
        })
        .await?
        {
            Ok(users) => *dest = users,
            Err(ProtocolError::PermissionDenied(msg)) => {
                skipped_buckets.push((*bucket_name).to_string());
                engine.bus().emit(EngineEvent::LogNotice {
                    level: NoticeLevel::Warn,
                    task_id: None,
                    message: format!(
                        "skipped participant bucket '{bucket_name}' for chat {}: {msg}",
                        peer.id
                    ),
                });
            }
            Err(err) => return Err(EngineError::from(err)),
        }
    }

    let (part_path, mut writer, mut guard) = open_atomic_json_part(&opts.output)?;
    let out_str = opts.output.display().to_string();

    let payload = serde_json::json!({
        "id": peer.id,
        "users": format_user_bucket(&buckets[0].2, opts.raw),
        "admins": format_user_bucket(&buckets[1].2, opts.raw),
        "kicked": format_user_bucket(&buckets[2].2, opts.raw),
        "banned": format_user_bucket(&buckets[3].2, opts.raw),
        "bots": format_user_bucket(&buckets[4].2, opts.raw),
    });

    serde_json::to_writer_pretty(&mut writer, &payload)
        .map_err(|e| EngineError::Io(format!("serialize users JSON: {e}")))?;
    writer
        .write_all(b"\n")
        .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;
    finalize_atomic_json_part(writer, &part_path, &opts.output, &mut guard)?;

    Ok(ChatUsersSummary {
        chat_id: peer.id,
        output_path: opts.output,
        users_count: buckets[0].2.len(),
        admins_count: buckets[1].2.len(),
        kicked_count: buckets[2].2.len(),
        banned_count: buckets[3].2.len(),
        bots_count: buckets[4].2.len(),
        skipped_buckets,
    })
}

fn format_user_bucket(users: &[UserSummary], raw: bool) -> serde_json::Value {
    if raw {
        serde_json::to_value(users).unwrap_or(serde_json::Value::Array(Vec::new()))
    } else {
        let records: Vec<ExportedUserRecord> = users
            .iter()
            .cloned()
            .map(ExportedUserRecord::from)
            .collect();
        serde_json::to_value(records).unwrap_or(serde_json::Value::Array(Vec::new()))
    }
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
        ChatExportType::Id {
            min_id: Some(a),
            max_id: Some(b),
        } if a > b => Ok(ChatExportType::Id {
            min_id: Some(b),
            max_id: Some(a),
        }),
        ChatExportType::Last { count: 0 } => Err(EngineError::InvalidInput(
            "last export count must be at least 1".to_string(),
        )),
        other => Ok(other),
    }
}

fn open_atomic_json_part(
    output: &Path,
) -> Result<(PathBuf, BufWriter<File>, PartFileGuard), EngineError> {
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| EngineError::from_io_with_path(parent.display().to_string(), e))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(output)
        && meta.file_type().is_symlink()
    {
        return Err(EngineError::UnsafePath(format!(
            "output path '{}' must not be a symlink",
            output.display()
        )));
    }

    let file_name = output
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| EngineError::UnsafePath("output path missing file name".to_string()))?;
    let part_name = format!(".{file_name}.{}.part", TransferId::new().as_uuid().simple());
    let part_path = match output.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(part_name),
        _ => PathBuf::from(part_name),
    };
    let part_str = part_path.display().to_string();
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;

    Ok((
        part_path.clone(),
        BufWriter::new(file),
        PartFileGuard {
            path: part_path,
            active: true,
        },
    ))
}

fn finalize_atomic_json_part(
    mut writer: BufWriter<File>,
    part_path: &Path,
    target_path: &Path,
    guard: &mut PartFileGuard,
) -> Result<(), EngineError> {
    let part_str = part_path.display().to_string();
    writer
        .flush()
        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    let file = writer
        .into_inner()
        .map_err(|e| EngineError::Io(e.to_string()))?;
    file.sync_all()
        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    drop(file);

    std::fs::rename(part_path, target_path)
        .map_err(|e| EngineError::from_io_with_path(target_path.display().to_string(), e))?;
    guard.active = false;
    Ok(())
}
