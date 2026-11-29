use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tdl_core::TransferId;
use tdl_protocol::{HistoryQuery, ParticipantFilter, PeerIdKind, ProtocolError, UserSummary};
use tokio::io::AsyncWriteExt;

use crate::cancel::CancelToken;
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
                    engine.bus().emit(EngineEvent::LogNotice {
                        level: NoticeLevel::Warn,
                        task_id: None,
                        message: format!(
                            "unable to list forum topics for dialog {} ('{}'): {msg}",
                            d.peer.id, d.title
                        ),
                    });
                    Vec::new()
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
    if opts.thread.is_some_and(|t| t < 0) {
        return Err(EngineError::InvalidInput(
            "--topic must be positive".to_string(),
        ));
    }
    let export_type = normalize_export_type(opts.export_type)?;

    let peer = resolve_peer_str(engine, opts.chat.as_deref().unwrap_or(""), cancel).await?;

    let thread_id = opts.thread.filter(|&t| t > 0);
    let mut json_chat_id = peer.id;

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
            json_chat_id = linked.id;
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
    opts: &ChatExportOptions,
    takeout_id: Option<tdl_protocol::TakeoutSessionId>,
    cancel: &CancelToken,
) -> Result<ChatExportSummary, EngineError> {
    let out_path = opts.output.clone();
    let (part_path, std_file, guard) =
        tokio::task::spawn_blocking(move || open_atomic_json_part_raw(&out_path))
            .await
            .map_err(|e| EngineError::Io(format!("open chat export file task panicked: {e}")))??;
    let out_str = opts.output.display().to_string();
    let mut async_file = tokio::fs::File::from_std(std_file);

    let header = format!("{{\"id\":{json_chat_id},\"messages\":[");
    async_file
        .write_all(header.as_bytes())
        .await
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
                raw: opts.raw.then(|| {
                    msg.raw_json
                        .clone()
                        .unwrap_or_else(|| synthesize_raw_message_json(&msg))
                }),
            };

            if exported_count > 0 {
                page_buf.push(b',');
            }
            serde_json::to_writer(&mut page_buf, &item)
                .map_err(|e| EngineError::Io(format!("serialize export message: {e}")))?;
            exported_count += 1;

            if matches!(export_type, ChatExportType::Last { count } if exported_count >= count) {
                stop_pagination = true;
                break;
            }
        }

        if !page_buf.is_empty() {
            async_file
                .write_all(&page_buf)
                .await
                .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;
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

    async_file
        .write_all(b"]}")
        .await
        .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;
    async_file
        .flush()
        .await
        .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;
    let std_file = async_file.into_std().await;
    let target_out = opts.output.clone();
    tokio::task::spawn_blocking(move || {
        let mut guard = guard;
        finalize_atomic_json_file(std_file, &part_path, &target_out, &mut guard)
    })
    .await
    .map_err(|e| EngineError::Io(format!("finalize chat export task panicked: {e}")))??;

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

    let payload = serde_json::json!({
        "id": peer.id,
        "users": format_user_bucket(&buckets[0].2, opts.raw),
        "admins": format_user_bucket(&buckets[1].2, opts.raw),
        "kicked": format_user_bucket(&buckets[2].2, opts.raw),
        "banned": format_user_bucket(&buckets[3].2, opts.raw),
        "bots": format_user_bucket(&buckets[4].2, opts.raw),
    });

    let target_out = opts.output.clone();
    tokio::task::spawn_blocking(move || -> Result<(), EngineError> {
        let (part_path, mut writer, mut guard) = open_atomic_json_part(&target_out)?;
        let out_str = target_out.display().to_string();
        serde_json::to_writer_pretty(&mut writer, &payload)
            .map_err(|e| EngineError::Io(format!("serialize users JSON: {e}")))?;
        writer
            .write_all(b"\n")
            .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;
        finalize_atomic_json_part(writer, &part_path, &target_out, &mut guard)
    })
    .await
    .map_err(|e| EngineError::Io(format!("export users write task panicked: {e}")))??;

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

fn synthesize_raw_message_json(msg: &tdl_protocol::MessageSummary) -> serde_json::Value {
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
    let (part_path, file, guard) = open_atomic_json_part_raw(output)?;
    Ok((part_path, BufWriter::new(file), guard))
}

fn open_atomic_json_part_raw(output: &Path) -> Result<(PathBuf, File, PartFileGuard), EngineError> {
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
    let suffix = format!(".{}.part", TransferId::new().as_uuid().simple());
    let max_prefix_bytes = 255usize.saturating_sub(1 + suffix.len());
    let bounded_prefix = truncate_utf8_boundary(file_name, max_prefix_bytes);
    let part_name = if bounded_prefix.is_empty() {
        format!(".export{suffix}")
    } else {
        format!(".{bounded_prefix}{suffix}")
    };
    let part_path = match output.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(part_name),
        _ => PathBuf::from(part_name),
    };
    let part_str = part_path.display().to_string();
    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts.mode(0o600);
    }
    let file = open_opts
        .open(&part_path)
        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;

    Ok((
        part_path.clone(),
        file,
        PartFileGuard {
            path: part_path,
            active: true,
        },
    ))
}

fn truncate_utf8_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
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
    finalize_atomic_json_file(file, part_path, target_path, guard)
}

fn finalize_atomic_json_file(
    file: File,
    part_path: &Path,
    target_path: &Path,
    guard: &mut PartFileGuard,
) -> Result<(), EngineError> {
    let part_str = part_path.display().to_string();
    file.sync_all()
        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    drop(file);

    std::fs::rename(part_path, target_path)
        .map_err(|e| EngineError::from_io_with_path(target_path.display().to_string(), e))?;
    guard.active = false;
    Ok(())
}
