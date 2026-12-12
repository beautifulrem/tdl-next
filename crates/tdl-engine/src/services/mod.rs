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
pub(crate) mod up;
pub(crate) mod update;

use std::path::Path;

use sha2::{Digest as _, Sha256};
use tdl_core::{LinkTarget, Namespace, TransferId, TransferKind, TransferTask, parse_peer_url};
use tdl_protocol::{MessageSummary, PeerIdKind, PeerRefData, ProtocolError};

use crate::CancelToken;
use crate::engine::{EngineHandle, RetryKeyGuard};
use crate::error::EngineError;
use crate::rate_limit::flood_retry_budget_exhausted;
use crate::scheduler::download_common::{extract_flood_wait, wait_out_flood};
use crate::scheduler::now_unix_ms;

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

async fn cancel_superseded_idle_retry(
    engine: &EngineHandle,
    retry_id: TransferId,
) -> Result<(), EngineError> {
    match engine.cancel_idle_task(retry_id).await {
        Ok(()) | Err(EngineError::NotFound(_)) => Ok(()),
        Err(EngineError::InvalidState(_, state)) if state.is_terminal() => Ok(()),
        Err(EngineError::InvalidState(_, _)) => Err(EngineError::InvalidInput(format!(
            "task {retry_id} already has an active transfer in progress"
        ))),
        Err(err) => Err(err),
    }
}

/// Validates a tracked retry metadata value: rejects any active retry task and returns
/// `Ok(Some(task))` when an idle non-terminal retry task exists for `(namespace, kind)`.
async fn load_idle_tracked_retry(
    engine: &EngineHandle,
    raw: &str,
    namespace: &Namespace,
    kind: TransferKind,
) -> Result<Option<TransferTask>, EngineError> {
    let Ok(retry_id) = raw.parse::<TransferId>() else {
        return Ok(None);
    };
    if engine.is_task_active_in_process(retry_id) {
        return Err(EngineError::InvalidInput(format!(
            "task {retry_id} already has an active transfer in progress"
        )));
    }
    let Some(task) = engine.storage().get_task(retry_id).await? else {
        return Ok(None);
    };
    if task.kind != kind || task.namespace != *namespace || task.state.is_terminal() {
        return Ok(None);
    }
    if task.state.is_active() {
        return Err(EngineError::InvalidInput(format!(
            "task {retry_id} already has an active transfer in progress"
        )));
    }
    Ok(Some(task))
}

/// Resolves or allocates the persistent retry [`TransferId`] tracked under `meta_key` when
/// a deterministic task ID is already terminal.
///
/// Caller must hold the [`RetryKeyGuard`] for `meta_key`. Reuses an existing idle
/// non-terminal retry task only if `matches_task` accepts it (canceling superseded idle
/// retries atomically), rejects active retries to prevent concurrent races, and persists a
/// fresh `TransferId` otherwise.
pub(super) async fn resolve_tracked_retry_id(
    engine: &EngineHandle,
    meta_key: &str,
    namespace: &Namespace,
    kind: TransferKind,
    matches_task: impl Fn(&TransferTask) -> bool,
    _guard: &RetryKeyGuard,
) -> Result<TransferId, EngineError> {
    if let Some(raw) = engine.storage().get_app_metadata(meta_key).await?
        && let Some(task) = load_idle_tracked_retry(engine, &raw, namespace, kind).await?
    {
        if matches_task(&task) {
            return Ok(task.id);
        }
        cancel_superseded_idle_retry(engine, task.id).await?;
    }

    let fresh = TransferId::new();
    engine
        .storage()
        .save_app_metadata(meta_key, &fresh.to_string(), now_unix_ms())
        .await?;
    Ok(fresh)
}

/// Validates that neither `det_id` nor its tracked retry task is currently active, atomically
/// cancels any superseded idle retry task so its staging/resume state is discarded cleanly,
/// and deletes `meta_key`. Caller must hold the [`RetryKeyGuard`] for `meta_key`.
pub(super) async fn prepare_restart_for_det_id(
    engine: &EngineHandle,
    meta_key: &str,
    det_id: TransferId,
    namespace: &Namespace,
    kind: TransferKind,
    download_dest: Option<&Path>,
    _guard: &RetryKeyGuard,
) -> Result<(), EngineError> {
    if let Some(dest) = download_dest
        && engine.is_download_path_active(dest)
    {
        return Err(EngineError::InvalidInput(format!(
            "destination '{}' already has an active download in progress",
            dest.display()
        )));
    }
    if engine.is_task_active_in_process(det_id)
        || engine
            .storage()
            .get_task(det_id)
            .await?
            .is_some_and(|t| t.state.is_active())
    {
        return Err(EngineError::InvalidInput(format!(
            "task {det_id} already has an active transfer in progress"
        )));
    }
    if let Some(raw) = engine.storage().get_app_metadata(meta_key).await? {
        if let Some(task) = load_idle_tracked_retry(engine, &raw, namespace, kind).await? {
            cancel_superseded_idle_retry(engine, task.id).await?;
        }
        engine.storage().delete_app_metadata(meta_key).await?;
    }
    Ok(())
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

async fn retry_rpc_raw<F, Fut, T>(
    engine: &EngineHandle,
    slowmode_peer_id: Option<i64>,
    cancel: &CancelToken,
    mut op: F,
) -> Result<Result<T, ProtocolError>, EngineError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    let max_retries = engine.config().max_chunk_retries.max(3);
    let mut flood_attempts: u32 = 0;
    let mut slowmode_attempts: u32 = 0;
    let home_dc = engine.backend().home_dc();

    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        engine
            .pool()
            .cooldowns()
            .wait_dc_ready(home_dc, None, cancel, engine.pool().bus())
            .await?;
        if let Some(peer_id) = slowmode_peer_id {
            engine
                .pool()
                .cooldowns()
                .wait_slowmode_ready(peer_id, None, cancel, engine.pool().bus())
                .await?;
        }
        let outcome = tokio::select! {
            res = op() => res,
            () = cancel.cancelled() => return Err(EngineError::Canceled),
        };
        let err = match outcome {
            Ok(val) => return Ok(Ok(val)),
            Err(err) => err,
        };
        if let (Some(peer_id), ProtocolError::SlowmodeWait { seconds }) = (slowmode_peer_id, &err) {
            slowmode_attempts += 1;
            if slowmode_attempts > max_retries {
                return Ok(Err(err));
            }
            engine.pool().cooldowns().record_slowmode(peer_id, *seconds);
            engine
                .pool()
                .cooldowns()
                .wait_slowmode_ready(peer_id, None, cancel, engine.pool().bus())
                .await?;
            continue;
        }
        let Some((dc_id, seconds, premium)) = extract_flood_wait(&err, home_dc) else {
            return Ok(Err(err));
        };
        if flood_retry_budget_exhausted(&mut flood_attempts, max_retries, premium) {
            return Ok(Err(err));
        }
        wait_out_flood(engine.pool(), dc_id, seconds, premium, None, cancel).await?;
    }
}

/// Retries a home-DC RPC on `ProtocolError::FloodWait` using the engine's `CooldownRegistry`,
/// returning non-`FloodWait` protocol errors (or `FloodWait` once retries are exhausted) intact.
/// `FLOOD_PREMIUM_WAIT` never exhausts the retries; see [`flood_retry_budget_exhausted`].
pub(crate) async fn retry_on_flood_raw<F, Fut, T>(
    engine: &EngineHandle,
    cancel: &CancelToken,
    op: F,
) -> Result<Result<T, ProtocolError>, EngineError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    retry_rpc_raw(engine, None, cancel, op).await
}

/// Retries a home-DC RPC on `ProtocolError::FloodWait` and converts remaining protocol errors into [`EngineError`].
pub(crate) async fn retry_on_flood<F, Fut, T>(
    engine: &EngineHandle,
    cancel: &CancelToken,
    op: F,
) -> Result<T, EngineError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    match retry_on_flood_raw(engine, cancel, op).await? {
        Ok(val) => Ok(val),
        Err(err) => Err(EngineError::from(err)),
    }
}

/// Retries a peer-targeted send/forward RPC on both DC `FloodWait` and per-peer `SlowmodeWait`.
pub(crate) async fn retry_on_flood_and_slowmode_raw<F, Fut, T>(
    engine: &EngineHandle,
    peer_id: i64,
    cancel: &CancelToken,
    op: F,
) -> Result<Result<T, ProtocolError>, EngineError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    retry_rpc_raw(engine, Some(peer_id), cancel, op).await
}

/// Retries a peer-targeted send/forward RPC on DC `FloodWait` and per-peer `SlowmodeWait`,
/// converting remaining protocol errors into [`EngineError`].
pub(crate) async fn retry_on_flood_and_slowmode<F, Fut, T>(
    engine: &EngineHandle,
    peer_id: i64,
    cancel: &CancelToken,
    op: F,
) -> Result<T, EngineError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    match retry_on_flood_and_slowmode_raw(engine, peer_id, cancel, op).await? {
        Ok(val) => Ok(val),
        Err(err) => Err(EngineError::from(err)),
    }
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

pub(crate) async fn expand_grouped_messages(
    engine: &EngineHandle,
    peer: &PeerRefData,
    anchor: &MessageSummary,
    takeout_id: Option<tdl_protocol::TakeoutSessionId>,
    cancel: &CancelToken,
) -> Result<Vec<MessageSummary>, EngineError> {
    let Some(gid) = anchor.grouped_id else {
        return Ok(vec![anchor.clone()]);
    };

    let mut by_id: std::collections::BTreeMap<i32, MessageSummary> =
        std::collections::BTreeMap::new();
    by_id.insert(anchor.id, anchor.clone());

    const STEP: i32 = 30;
    for upward in [true, false] {
        let mut cursor = anchor.id;
        for _ in 0..16 {
            if (upward && cursor == i32::MAX) || (!upward && cursor <= 1) {
                break;
            }
            let (offset_id, min_id) = if upward {
                // The offset is exclusive. Zero starts at the latest message,
                // including i32::MAX when there is no representable higher ID.
                (cursor.checked_add(STEP + 1).unwrap_or(0), cursor)
            } else {
                (cursor, 0)
            };
            let query = tdl_protocol::HistoryQuery {
                offset_id,
                offset_date: 0,
                limit: STEP,
                min_id,
                takeout_id,
            };
            let batch = album_history_window(engine, peer, query, cancel).await?;
            let edge = if upward {
                batch.iter().map(|m| m.id).max()
            } else {
                batch.iter().map(|m| m.id).min()
            };
            let Some(edge) = edge else { break };
            for msg in batch {
                if msg.grouped_id == Some(gid) {
                    by_id.insert(msg.id, msg);
                }
            }
            if !by_id.contains_key(&edge) {
                break;
            }
            cursor = edge;
        }
    }

    Ok(by_id.into_values().collect())
}

/// History is returned newest first. A short first page can contain only
/// unrelated messages above the album, so finish the window before deciding
/// whether its far edge belongs to the group.
async fn album_history_window(
    engine: &EngineHandle,
    peer: &PeerRefData,
    mut query: tdl_protocol::HistoryQuery,
    cancel: &CancelToken,
) -> Result<Vec<MessageSummary>, EngineError> {
    let mut window = Vec::new();
    while query.limit > 0 {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let mut page =
            retry_on_flood(engine, cancel, || engine.backend().get_history(peer, query)).await?;
        page.retain(|m| m.id > query.min_id && (query.offset_id == 0 || m.id < query.offset_id));
        let Some(oldest) = page.iter().map(|m| m.id).min() else {
            break;
        };
        query.limit -= page.len() as i32;
        window.extend(page);
        if oldest <= query.min_id + 1 {
            break;
        }
        query.offset_id = oldest;
    }
    Ok(window)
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
