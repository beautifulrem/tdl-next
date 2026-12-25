//! Headless application service modules (`dl`, `up`, `forward`, `chat`, `auth`, `account`,
//! `backup`, `doctor`, `update`, MIME, Telegram HTML).

pub(crate) mod account;
pub(crate) mod auth;
pub(crate) mod backup;
pub(crate) mod chat;
pub(crate) mod dl;
pub(crate) mod doctor;
mod file_identity;
pub(crate) mod forward;
pub(crate) mod history;
pub(crate) mod html;
pub(crate) mod mime;
pub(crate) mod plan;
mod rpc_retry;
pub(crate) mod up;
pub(crate) mod update;

pub(crate) use rpc_retry::{retry_rpc, retry_rpc_raw};

use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use tdl_core::{LinkTarget, SafePath, TransferId, parse_peer_url};
use tdl_protocol::{MessageSummary, OriginRef, PeerIdKind, PeerRefData};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;

const MAX_GROUP_SIZE: usize = 10;

/// An accepted RPC may still leave the delivery of individual items unconfirmed.
fn verify_delivery(ids: &[i32], expected: usize) -> Result<(), EngineError> {
    if expected == 0
        || ids.len() != expected
        || ids
            .iter()
            .enumerate()
            .any(|(i, &id)| id <= 0 || ids[..i].contains(&id))
    {
        return Err(EngineError::InvalidResponse(format!(
            "incomplete delivery confirmation for {expected} messages; check the destination before retrying"
        )));
    }
    Ok(())
}

#[test]
fn delivery_requires_one_distinct_positive_id_per_message() {
    for invalid in [&[][..], &[1], &[0, 2], &[-1, 2], &[1, 1], &[1, 2, 3]] {
        assert!(verify_delivery(invalid, 2).is_err());
    }
    assert!(verify_delivery(&[3, 2], 2).is_ok());
}

/// Serializes a filesystem path via [`Path::display`] so non-UTF-8 paths never fail JSON output.
pub(crate) fn serialize_path_display<S: serde::Serializer>(
    path: &Path,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.display().to_string())
}

/// Formats a serializable value as pretty JSON, mapping errors into [`EngineError::Io`].
pub(crate) fn format_json_pretty<T: serde::Serialize + ?Sized>(
    value: &T,
    label: &str,
) -> Result<String, EngineError> {
    serde_json::to_string_pretty(value)
        .map_err(|e| EngineError::Io(format!("failed to serialize {label} JSON: {e}")))
}

/// Formats a slice of serializable items as newline-delimited JSON (JSONL).
pub(crate) fn format_jsonl<T: serde::Serialize>(
    items: &[T],
    label: &str,
) -> Result<String, EngineError> {
    let mut out = String::new();
    for item in items {
        let line = serde_json::to_string(item)
            .map_err(|e| EngineError::Io(format!("failed to serialize {label} JSONL: {e}")))?;
        out.push_str(&line);
        out.push('\n');
    }
    Ok(out)
}

/// Emits a warning notice if any messages were skipped because they were deleted.
pub(crate) fn emit_deleted_messages_notice(engine: &EngineHandle, skipped: usize, ids: &[String]) {
    if skipped == 0 {
        return;
    }
    engine.bus().warn(deleted_messages_notice(skipped, ids));
}

/// The user-facing notice for messages skipped because they were deleted, capping the id
/// list at a five-item preview (`a, b, c, d, e ... and N more`) so long deletions do not
/// flood the log.
pub(crate) fn deleted_messages_notice(skipped: usize, ids: &[String]) -> String {
    let preview = if ids.len() <= 5 {
        ids.join(", ")
    } else {
        format!("{} ... and {} more", ids[..5].join(", "), ids.len() - 5)
    };
    format!("{skipped} message(s) were skipped because they were deleted: [{preview}]")
}

/// Refuses to send anything to Telegram while `TDLN_READ_ONLY` is set.
pub(crate) fn ensure_may_send(engine: &EngineHandle) -> Result<(), EngineError> {
    if engine.config().app.read_only {
        return Err(EngineError::Policy(
            "TDLN_READ_ONLY is set, so nothing is sent to Telegram".to_string(),
        ));
    }
    Ok(())
}

/// The target that `chat ls` prints for a chat, and that `--chat` and `--to` accept.
pub(crate) fn chat_target(kind: PeerIdKind, id: i64) -> String {
    match kind {
        PeerIdKind::User => format!("user:{id}"),
        PeerIdKind::Chat => format!("-{id}"),
        PeerIdKind::Channel => format!("-{}", 1_000_000_000_000i128 + i128::from(id)),
    }
}

/// True unless `TDLN_ALLOWED_CHATS` is set and does not name the chat.
pub(crate) fn chat_allowed(engine: &EngineHandle, kind: PeerIdKind, id: i64) -> bool {
    let allowed = &engine.config().app.allowed_chats;
    allowed
        .as_ref()
        .is_none_or(|chats| chats.contains(&chat_target(kind, id)))
}

/// Refuses a chat that `TDLN_ALLOWED_CHATS` does not name.
pub(crate) fn ensure_chat_allowed(
    engine: &EngineHandle,
    peer: &PeerRefData,
) -> Result<(), EngineError> {
    if chat_allowed(engine, peer.kind, peer.id) {
        return Ok(());
    }
    Err(EngineError::Policy(format!(
        "chat {} is not in TDLN_ALLOWED_CHATS",
        chat_target(peer.kind, peer.id)
    )))
}

/// Refuses a file that comes from a chat that `TDLN_ALLOWED_CHATS` does not name, or from
/// a chat that is not known.
pub(crate) fn ensure_origin_allowed(
    engine: &EngineHandle,
    origin: &OriginRef,
) -> Result<(), EngineError> {
    if engine.config().app.allowed_chats.is_none() {
        return Ok(());
    }
    match origin {
        OriginRef::Message { peer, .. }
        | OriginRef::UserProfile { user: peer }
        | OriginRef::ChatPhoto { chat: peer } => ensure_chat_allowed(engine, peer),
        OriginRef::Unknown => Err(EngineError::Policy(
            "the chat of this file is not known, so TDLN_ALLOWED_CHATS refuses it".to_string(),
        )),
    }
}

/// The canonical form of the folders of `TDLN_ALLOWED_DIRS`. A folder that does not exist
/// yet counts from the place where it would be created, and one that cannot be resolved
/// allows nothing.
pub(crate) fn real_dirs(dirs: &[PathBuf]) -> Vec<PathBuf> {
    dirs.iter()
        .filter_map(|dir| SafePath::preview_base(dir).ok())
        .collect()
}

/// Checks a folder to write into against `TDLN_ALLOWED_DIRS` and returns the folder to use.
/// With the limit, that is the resolved folder that was checked: the path as given could
/// lead elsewhere once a symbolic link changes, and creating it could leave a folder before
/// a `..`. The folder in which a clone forward keeps its files always passes, unless it is
/// a link, which could lead anywhere.
pub(crate) async fn allowed_dir(engine: &EngineHandle, dir: &Path) -> Result<PathBuf, EngineError> {
    let app = &engine.config().app;
    let dir = dir.to_path_buf();
    let Some(allowed) = app.allowed_dirs.clone() else {
        return Ok(dir);
    };
    let data_dir = app.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        let real = SafePath::preview_base(&dir)?;
        let mut roots = real_dirs(&allowed);
        roots.extend(
            real_dirs(&[data_dir])
                .iter()
                .map(|dir| forward::staging_root(dir)),
        );
        if roots.iter().any(|root| real.starts_with(root)) {
            return Ok(real);
        }
        Err(EngineError::Policy(format!(
            "'{}' is not inside TDLN_ALLOWED_DIRS",
            dir.display()
        )))
    })
    .await
    .map_err(|e| EngineError::Io(format!("allowed folder task panicked: {e}")))?
}

/// Like [`allowed_dir`], for a file to write.
pub(crate) async fn allowed_file(
    engine: &EngineHandle,
    file: &Path,
) -> Result<PathBuf, EngineError> {
    if engine.config().app.allowed_dirs.is_none() {
        return Ok(file.to_path_buf());
    }
    let dir = file.parent().filter(|dir| !dir.as_os_str().is_empty());
    let dir = allowed_dir(engine, dir.unwrap_or(Path::new("."))).await?;
    Ok(dir.join(file.file_name().unwrap_or_default()))
}

pub(crate) async fn resolve_peer_str(
    engine: &EngineHandle,
    raw: &str,
    cancel: &CancelToken,
) -> Result<PeerRefData, EngineError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("me")
        || trimmed.eq_ignore_ascii_case("self")
    {
        let self_user = retry_rpc(engine, None, cancel, || engine.backend().get_self_user())
            .await?
            .ok_or_else(|| EngineError::NotFound("current self user not found".to_string()))?;
        let peer = PeerRefData {
            id: self_user.id,
            kind: PeerIdKind::User,
            access_hash: self_user.access_hash,
        };
        ensure_chat_allowed(engine, &peer)?;
        return Ok(peer);
    }
    let target = if let Some(raw_id) = trimmed.strip_prefix("user:") {
        let id = raw_id
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| EngineError::InvalidInput("expected user:<positive ID>".into()))?;
        LinkTarget::UserId(id)
    } else if let Ok(num) = trimmed.parse::<i64>() {
        LinkTarget::NumericId(num)
    } else if trimmed.contains("://") || tdl_protocol::has_telegram_host_prefix(trimmed) {
        parse_peer_url(trimmed)?
    } else {
        let clean = trimmed.trim_start_matches('@');
        if clean.is_empty() {
            return Err(EngineError::InvalidInput("empty peer target".to_string()));
        }
        if !clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(EngineError::InvalidInput(format!(
                "invalid peer target '{trimmed}'"
            )));
        }
        LinkTarget::Username(clean.to_string())
    };
    resolve_target(engine, &target, cancel).await
}

async fn resolve_target(
    engine: &EngineHandle,
    target: &LinkTarget,
    cancel: &CancelToken,
) -> Result<PeerRefData, EngineError> {
    let peer = retry_rpc(engine, None, cancel, || {
        engine.backend().resolve_peer(target)
    })
    .await?;
    ensure_chat_allowed(engine, &peer)?;
    Ok(peer)
}

async fn linked_discussion(
    engine: &EngineHandle,
    peer: &PeerRefData,
    cancel: &CancelToken,
) -> Result<PeerRefData, EngineError> {
    retry_rpc(engine, None, cancel, || {
        engine.backend().get_linked_chat(peer)
    })
    .await?
    .ok_or_else(|| EngineError::NotFound("channel has no linked discussion group".into()))
}

enum ExtensionFilter {
    All,
    Include(Vec<String>),
    Exclude(Vec<String>),
}

impl ExtensionFilter {
    fn new(include: &[String], exclude: &[String]) -> Result<Self, EngineError> {
        let normalize = |values: &[String]| {
            values
                .iter()
                .map(|raw| raw.trim())
                .filter(|ext| !ext.is_empty())
                .map(|ext| ext.strip_prefix('.').unwrap_or(ext).to_ascii_lowercase())
                .collect::<Vec<_>>()
        };
        let include = normalize(include);
        let exclude = normalize(exclude);
        match (include.is_empty(), exclude.is_empty()) {
            (true, true) => Ok(Self::All),
            (false, true) => Ok(Self::Include(include)),
            (true, false) => Ok(Self::Exclude(exclude)),
            (false, false) => Err(EngineError::InvalidInput(
                "conflicting flags: --include and --exclude cannot be used together".to_string(),
            )),
        }
    }

    fn matches(&self, name: &str) -> bool {
        let listed = |exts: &[String]| {
            Path::new(name)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| exts.iter().any(|v| ext.eq_ignore_ascii_case(v)))
        };
        match self {
            Self::All => true,
            Self::Include(exts) => listed(exts),
            Self::Exclude(exts) => !listed(exts),
        }
    }
}

pub(crate) fn deterministic_transfer_id(seed_bytes: &[u8]) -> TransferId {
    let digest: [u8; 32] = Sha256::digest(seed_bytes).into();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    TransferId::from_bytes(bytes)
}

pub(crate) fn peer_kind_tag(kind: PeerIdKind) -> u8 {
    match kind {
        PeerIdKind::User => 1,
        PeerIdKind::Chat => 2,
        PeerIdKind::Channel => 3,
    }
}

pub(crate) fn media_display_name(msg: &MessageSummary) -> String {
    let Some(media) = &msg.media else {
        return format!("msg_{}", msg.id);
    };
    if let Some(name) = &media.file_name
        && !name.is_empty()
    {
        return name.clone();
    }
    mime::fallback_media_name(media, ".unknown")
}

#[cfg(test)]
mod tests {
    use super::{ExtensionFilter, deleted_messages_notice};
    use crate::error::EngineError;

    #[test]
    fn ext_filters_normalise_and_reject_include_with_exclude() {
        let exts = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let include = ExtensionFilter::new(&exts(&["MP4", " .Jpg ", ""]), &[]).expect("include");
        let exclude = ExtensionFilter::new(&exts(&["  "]), &exts(&["zip"])).expect("exclude");
        for (name, included, allowed) in [
            ("movie.Mp4", true, true),
            ("photo.jpg", true, true),
            ("archive.ZIP", false, false),
            ("README", false, true),
            (".jpg", false, true),
            ("file.", false, true),
        ] {
            assert_eq!(include.matches(name), included, "{name}");
            assert_eq!(exclude.matches(name), allowed, "{name}");
            assert!(ExtensionFilter::All.matches(name));
        }
        assert!(matches!(
            ExtensionFilter::new(&exts(&["mp4"]), &exts(&["zip"])),
            Err(EngineError::InvalidInput(msg)) if msg.contains("--include and --exclude")
        ));
    }

    #[test]
    fn notice_lists_all_ids_when_five_or_fewer() {
        let ids: Vec<String> = (1..=5).map(|i| i.to_string()).collect();
        assert_eq!(
            deleted_messages_notice(5, &ids),
            "5 message(s) were skipped because they were deleted: [1, 2, 3, 4, 5]"
        );
        let one = vec!["42".to_string()];
        assert_eq!(
            deleted_messages_notice(1, &one),
            "1 message(s) were skipped because they were deleted: [42]"
        );
    }

    #[test]
    fn notice_truncates_to_a_five_item_preview_beyond_five() {
        let ids: Vec<String> = (1..=8).map(|i| i.to_string()).collect();
        assert_eq!(
            deleted_messages_notice(8, &ids),
            "8 message(s) were skipped because they were deleted: [1, 2, 3, 4, 5 ... and 3 more]"
        );
    }
}
