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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ChatUsersSummary {
    pub chat_id: i64,
    #[serde(serialize_with = "crate::services::serialize_path_display")]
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

async fn fetch_participant_buckets(
    engine: &EngineHandle,
    peer: &tdl_protocol::PeerRefData,
    cancel: &CancelToken,
) -> Result<([Vec<UserSummary>; 5], Vec<String>), EngineError> {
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

    let mut skipped = [false; 5];
    for (idx, (bucket_name, filter, dest)) in buckets.iter_mut().enumerate() {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        if peer.kind == PeerIdKind::Chat
            && matches!(
                filter,
                ParticipantFilter::Kicked { .. } | ParticipantFilter::Banned { .. }
            )
        {
            continue;
        }
        match retry_on_flood_raw(engine, cancel, || {
            engine.backend().list_participants(peer, filter.clone())
        })
        .await?
        {
            Ok(users) => *dest = users,
            Err(ProtocolError::PermissionDenied(msg)) => {
                skipped[idx] = true;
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
        let mut any_hidden = false;
        for idx in [0usize, 1usize] {
            if buckets[idx].2.is_empty() && !skipped[idx] {
                skipped[idx] = true;
                any_hidden = true;
            }
        }
        if any_hidden {
            engine.bus().emit(EngineEvent::LogNotice {
                level: NoticeLevel::Warn,
                task_id: None,
                message: format!(
                    "participant list for chat {} is not visible (empty response without error); exported buckets may be incomplete",
                    peer.id
                ),
            });
        }
    }

    let skipped_buckets = buckets
        .iter()
        .zip(skipped)
        .filter(|&(_, is_skipped)| is_skipped)
        .map(|((name, _, _), _)| (*name).to_string())
        .collect();
    let [(_, _, u), (_, _, a), (_, _, k), (_, _, b), (_, _, bots)] = buckets;
    Ok(([u, a, k, b, bots], skipped_buckets))
}

pub(crate) async fn export_users(
    engine: &EngineHandle,
    opts: ChatUsersOptions,
    cancel: &CancelToken,
) -> Result<ChatUsersSummary, EngineError> {
    if opts.chat.trim().is_empty() {
        return Err(EngineError::InvalidInput("missing chat target".to_string()));
    }
    let output_check = opts.output.clone();
    tokio::task::spawn_blocking(move || tdl_storage::validate_file_target_path(&output_check))
        .await
        .map_err(|e| EngineError::Io(format!("validate users output task panicked: {e}")))??;
    let peer = resolve_peer_str(engine, &opts.chat, cancel).await?;
    if peer.kind == PeerIdKind::User {
        return Err(EngineError::InvalidInput(
            "invalid type of chat: channels and groups are supported only".to_string(),
        ));
    }

    let ([users, admins, kicked, banned, bots], skipped_buckets) =
        fetch_participant_buckets(engine, &peer, cancel).await?;
    let summary = ChatUsersSummary {
        chat_id: peer.id,
        output_path: opts.output.clone(),
        users_count: users.len(),
        admins_count: admins.len(),
        kicked_count: kicked.len(),
        banned_count: banned.len(),
        bots_count: bots.len(),
        skipped_buckets,
    };

    let target_out = opts.output;
    let raw = opts.raw;
    let peer_id = peer.id;
    tokio::task::spawn_blocking(move || {
        write_users_json(
            &target_out,
            peer_id,
            raw,
            [&users, &admins, &kicked, &banned, &bots],
        )
    })
    .await
    .map_err(|e| EngineError::Io(format!("export users write task panicked: {e}")))??;

    Ok(summary)
}

#[derive(Serialize)]
#[serde(untagged)]
enum UserBucket<'a> {
    Raw(&'a [UserSummary]),
    Compact(Vec<ExportedUserRecord<'a>>),
}

impl<'a> UserBucket<'a> {
    fn new(users: &'a [UserSummary], raw: bool) -> Self {
        if raw {
            Self::Raw(users)
        } else {
            Self::Compact(users.iter().map(ExportedUserRecord::from).collect())
        }
    }
}

#[derive(Serialize)]
struct ExportedUsersPayload<'a> {
    id: i64,
    users: UserBucket<'a>,
    admins: UserBucket<'a>,
    kicked: UserBucket<'a>,
    banned: UserBucket<'a>,
    bots: UserBucket<'a>,
}

fn write_users_json(
    target_out: &std::path::Path,
    peer_id: i64,
    raw: bool,
    buckets: [&[UserSummary]; 5],
) -> Result<(), EngineError> {
    let payload = ExportedUsersPayload {
        id: peer_id,
        users: UserBucket::new(buckets[0], raw),
        admins: UserBucket::new(buckets[1], raw),
        kicked: UserBucket::new(buckets[2], raw),
        banned: UserBucket::new(buckets[3], raw),
        bots: UserBucket::new(buckets[4], raw),
    };
    let (file, part) = open_atomic_json_part(target_out)?;
    let mut writer = BufWriter::new(file);
    let out_str = target_out.display().to_string();
    serde_json::to_writer_pretty(&mut writer, &payload)
        .map_err(|e| EngineError::Io(format!("serialize users JSON: {e}")))?;
    writer
        .write_all(b"\n")
        .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;
    let file = writer
        .into_inner()
        .map_err(|e| EngineError::from_io_with_path(part.display().to_string(), e.into_error()))?;
    finalize_atomic_json_file(file, part, target_out)
}
