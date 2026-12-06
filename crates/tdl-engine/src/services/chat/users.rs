use std::io::{BufWriter, Write};
use std::path::PathBuf;

use serde::Serialize;
use tdl_protocol::{ParticipantFilter, PeerIdKind, ProtocolError, UserSummary};

use super::atomic_json::{finalize_atomic_json_file, open_atomic_json_part};
use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::services::{resolve_peer_str, retry_on_flood_raw};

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
struct ExportedUserRecord<'a> {
    id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    phone: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_name: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    bot: bool,
}

impl<'a> From<&'a UserSummary> for ExportedUserRecord<'a> {
    fn from(u: &'a UserSummary) -> Self {
        Self {
            id: u.id,
            username: u.username.as_deref(),
            phone: u.phone.as_deref(),
            first_name: u.first_name.as_deref(),
            last_name: u.last_name.as_deref(),
            bot: u.is_bot,
        }
    }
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

    // Telegram answers participant queries with empty lists (no error) when the
    // list is hidden from us, e.g. broadcast channels where we are not admin.
    // Every channel or group has at least one admin, so an empty admins bucket
    // without a permission error means the list is not visible.
    if peer.kind == PeerIdKind::Channel {
        let mut hidden = Vec::new();
        for (idx, bucket_name) in [(0usize, "users"), (1usize, "admins")] {
            if buckets[idx].2.is_empty() && !skipped_buckets.iter().any(|b| b == bucket_name) {
                hidden.push(bucket_name);
            }
        }
        if !hidden.is_empty() {
            engine.bus().emit(EngineEvent::LogNotice {
                level: NoticeLevel::Warn,
                task_id: None,
                message: format!(
                    "participant list for chat {} is not visible (empty response without error); exported buckets may be incomplete",
                    peer.id
                ),
            });
            // `users`/`admins` lead the canonical bucket order, so prepending keeps it.
            skipped_buckets.splice(0..0, hidden.iter().map(|b| (*b).to_string()));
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
        let (file, part) = open_atomic_json_part(&target_out)?;
        let mut writer = BufWriter::new(file);
        let out_str = target_out.display().to_string();
        serde_json::to_writer_pretty(&mut writer, &payload)
            .map_err(|e| EngineError::Io(format!("serialize users JSON: {e}")))?;
        writer
            .write_all(b"\n")
            .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;
        let file = writer.into_inner().map_err(|e| {
            EngineError::from_io_with_path(part.display().to_string(), e.into_error())
        })?;
        finalize_atomic_json_file(file, part, &target_out)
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

fn format_user_bucket(users: &[UserSummary], raw: bool) -> serde_json::Value {
    if raw {
        serde_json::to_value(users).unwrap_or(serde_json::Value::Array(Vec::new()))
    } else {
        let records: Vec<_> = users.iter().map(ExportedUserRecord::from).collect();
        serde_json::to_value(records).unwrap_or(serde_json::Value::Array(Vec::new()))
    }
}
