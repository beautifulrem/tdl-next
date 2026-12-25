use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use tdl_protocol::{ParticipantFilter, PeerIdKind, ProtocolError, UserSummary};

use super::atomic_json::{JsonPart, validate_output};
use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::{resolve_peer_str, retry_rpc_raw};

/// Headless options for `EngineHandle::export_users`.
#[derive(Debug, Clone)]
pub struct ChatUsersOptions {
    pub chat: String,
    /// The file to write. `-` returns the export in the summary instead.
    pub output: PathBuf,
    pub raw: bool,
}

/// Summary returned by `EngineHandle::export_users`.
#[derive(Debug, Serialize)]
pub struct ChatUsersSummary {
    /// The export itself, if the output was `-`.
    #[serde(skip)]
    pub file: Option<File>,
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
    let filters = [
        ("users", ParticipantFilter::Default),
        ("admins", ParticipantFilter::Admins),
        (
            "kicked",
            ParticipantFilter::Kicked {
                query: String::new(),
            },
        ),
        (
            "banned",
            ParticipantFilter::Banned {
                query: String::new(),
            },
        ),
        ("bots", ParticipantFilter::Bots),
    ];
    let mut buckets = std::array::from_fn(|_| Vec::new());
    let mut skipped = Vec::new();
    let mut hidden = false;
    for ((name, filter), dest) in filters.into_iter().zip(&mut buckets) {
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
        match retry_rpc_raw(engine, None, cancel, || {
            engine.backend().list_participants(peer, filter.clone())
        })
        .await?
        {
            // Channels with a hidden list can return success but no users or admins.
            Ok(users)
                if users.is_empty()
                    && peer.kind == PeerIdKind::Channel
                    && matches!(
                        filter,
                        ParticipantFilter::Default | ParticipantFilter::Admins
                    ) =>
            {
                hidden = true;
                skipped.push(name.to_owned());
            }
            Ok(users) => *dest = users,
            Err(ProtocolError::PermissionDenied(msg)) => {
                skipped.push(name.to_owned());
                engine.bus().warn(format!(
                    "skipped participant bucket '{name}' for chat {}: {msg}",
                    peer.id
                ));
            }
            Err(err) => return Err(EngineError::from(err)),
        }
    }
    if hidden {
        engine.bus().warn(format!(
            "participant list for chat {} is not visible (empty response without error); exported buckets may be incomplete",
            peer.id
        ));
    }
    Ok((buckets, skipped))
}

pub(crate) async fn export_users(
    engine: &EngineHandle,
    mut opts: ChatUsersOptions,
    cancel: &CancelToken,
) -> Result<ChatUsersSummary, EngineError> {
    if opts.chat.trim().is_empty() {
        return Err(EngineError::InvalidInput("missing chat target".to_string()));
    }
    opts.output = validate_output(engine, opts.output).await?;
    let peer = resolve_peer_str(engine, &opts.chat, cancel).await?;
    if peer.kind == PeerIdKind::User {
        return Err(EngineError::InvalidInput(
            "invalid type of chat: channels and groups are supported only".to_string(),
        ));
    }

    let (buckets, skipped_buckets) = fetch_participant_buckets(engine, &peer, cancel).await?;
    let [
        users_count,
        admins_count,
        kicked_count,
        banned_count,
        bots_count,
    ] = buckets.each_ref().map(Vec::len);
    let mut summary = ChatUsersSummary {
        file: None,
        chat_id: peer.id,
        output_path: opts.output.clone(),
        users_count,
        admins_count,
        kicked_count,
        banned_count,
        bots_count,
        skipped_buckets,
    };

    let cancel = cancel.clone();
    let data_dir = engine.config().app.data_dir.clone();
    summary.file = tokio::task::spawn_blocking(move || {
        let part = JsonPart::create(&opts.output, &data_dir)?;
        write_users_json(part, &opts.output, peer.id, opts.raw, &buckets, &cancel)
    })
    .await
    .map_err(|e| EngineError::Io(format!("export users write task panicked: {e}")))??;

    Ok(summary)
}

struct UserBucket<'a> {
    users: &'a [UserSummary],
    raw: bool,
}

impl Serialize for UserBucket<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.raw {
            self.users.serialize(serializer)
        } else {
            serializer.collect_seq(self.users.iter().map(ExportedUserRecord::from))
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
    mut part: JsonPart,
    target_out: &Path,
    peer_id: i64,
    raw: bool,
    buckets: &[Vec<UserSummary>; 5],
    cancel: &CancelToken,
) -> Result<Option<File>, EngineError> {
    let [users, admins, kicked, banned, bots] =
        buckets.each_ref().map(|users| UserBucket { users, raw });
    let payload = ExportedUsersPayload {
        id: peer_id,
        users,
        admins,
        kicked,
        banned,
        bots,
    };
    let mut writer = BufWriter::new(&mut part.file);
    let out_str = target_out.display().to_string();
    serde_json::to_writer_pretty(&mut writer, &payload)
        .map_err(|e| EngineError::Io(format!("serialize users JSON: {e}")))?;
    writer
        .write_all(b"\n")
        .map_err(|e| EngineError::from_io_with_path(&out_str, e))?;
    writer
        .flush()
        .map_err(|e| EngineError::from_io_with_path(out_str, e))?;
    drop(writer);
    part.publish(target_out, cancel)
}
