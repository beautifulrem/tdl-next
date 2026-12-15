//! Headless application service modules (`dl`, `up`, `forward`, `chat`, `auth`, `account`,
//! `backup`, `doctor`, `update`, MIME, Telegram HTML).

pub(crate) mod account;
pub(crate) mod auth;
pub(crate) mod backup;
pub(crate) mod chat;
pub(crate) mod dl;
pub(crate) mod doctor;
pub(crate) mod forward;
pub(crate) mod html;
pub(crate) mod mime;
mod rpc_retry;
mod transfer_retry;
pub(crate) mod up;
pub(crate) mod update;

pub(crate) use rpc_retry::{
    retry_on_flood, retry_on_flood_and_slowmode, retry_on_flood_and_slowmode_raw,
    retry_on_flood_raw,
};
use transfer_retry::{prepare_restart_for_det_id, resolve_tracked_retry_id};

use std::path::Path;

use sha2::{Digest as _, Sha256};
use tdl_core::{LinkTarget, TransferId, parse_peer_url};
use tdl_protocol::{MessageSummary, PeerIdKind, PeerRefData};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;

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
    engine.bus().emit(crate::events::EngineEvent::LogNotice {
        level: crate::events::NoticeLevel::Warn,
        task_id: None,
        message: deleted_messages_notice(skipped, ids),
    });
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
        let self_user = retry_on_flood(engine, cancel, || engine.backend().get_self_user())
            .await?
            .ok_or_else(|| EngineError::NotFound("current self user not found".to_string()))?;
        return Ok(PeerRefData {
            id: self_user.id,
            kind: PeerIdKind::User,
            access_hash: self_user.access_hash,
        });
    }
    if let Some(raw_id) = trimmed.strip_prefix("user:") {
        let id = raw_id
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| EngineError::InvalidInput("expected user:<positive ID>".into()))?;
        let target = LinkTarget::UserId(id);
        return retry_on_flood(engine, cancel, || engine.backend().resolve_peer(&target)).await;
    }
    if let Ok(num) = trimmed.parse::<i64>() {
        let target = LinkTarget::NumericId(num);
        return retry_on_flood(engine, cancel, || engine.backend().resolve_peer(&target)).await;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("://")
        || lower.starts_with("t.me/")
        || lower.starts_with("telegram.me/")
        || lower.starts_with("telegram.dog/")
    {
        let target = parse_peer_url(trimmed)?;
        return retry_on_flood(engine, cancel, || engine.backend().resolve_peer(&target)).await;
    }
    let clean = trimmed.trim_start_matches('@');
    if clean.is_empty() {
        return Err(EngineError::InvalidInput("empty peer target".to_string()));
    }
    if !clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(EngineError::InvalidInput(format!(
            "invalid peer target '{trimmed}'"
        )));
    }
    let target = LinkTarget::Username(clean.to_string());
    retry_on_flood(engine, cancel, || engine.backend().resolve_peer(&target)).await
}

/// Normalises the `--include` and `--exclude` extensions (lowercase, leading dot) and rejects
/// a request that sets both.
pub(crate) fn ext_filters(
    include: &[String],
    exclude: &[String],
) -> Result<(Vec<String>, Vec<String>), EngineError> {
    let include = normalize_ext_filters(include);
    let exclude = normalize_ext_filters(exclude);
    if !include.is_empty() && !exclude.is_empty() {
        return Err(EngineError::InvalidInput(
            "conflicting flags: --include and --exclude cannot be used together".to_string(),
        ));
    }
    Ok((include, exclude))
}

fn normalize_ext_filters(exts: &[String]) -> Vec<String> {
    exts.iter()
        .filter_map(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with('.') {
                Some(lower)
            } else {
                Some(format!(".{lower}"))
            }
        })
        .collect()
}

pub(crate) fn matches_ext_filters(name: &str, include: &[String], exclude: &[String]) -> bool {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()));

    if !include.is_empty() {
        return ext
            .as_deref()
            .is_some_and(|e| include.iter().any(|inc| inc == e));
    }
    if !exclude.is_empty() {
        return !ext
            .as_deref()
            .is_some_and(|e| exclude.iter().any(|exc| exc == e));
    }
    true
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
    match &media.location {
        tdl_protocol::FileLocation::Photo { id, .. } => format!("photo_{id}.jpg"),
        tdl_protocol::FileLocation::Document { id, .. } => {
            let ext = media
                .mime_type
                .as_deref()
                .map(mime::ext_for_mime)
                .filter(|e| !e.is_empty())
                .unwrap_or(".unknown");
            format!("{id}{ext}")
        }
        tdl_protocol::FileLocation::PeerPhoto { photo_id, .. } => {
            format!("peer_photo_{photo_id}.jpg")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{deleted_messages_notice, ext_filters};
    use crate::error::EngineError;

    #[test]
    fn ext_filters_normalise_and_reject_include_with_exclude() {
        let exts = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert_eq!(
            ext_filters(&exts(&["MP4", " .Jpg ", ""]), &[]).expect("include only"),
            (exts(&[".mp4", ".jpg"]), Vec::new())
        );
        assert_eq!(
            ext_filters(&exts(&["  "]), &exts(&["zip"])).expect("blank include is unset"),
            (Vec::new(), exts(&[".zip"]))
        );
        assert!(matches!(
            ext_filters(&exts(&["mp4"]), &exts(&["zip"])),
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
