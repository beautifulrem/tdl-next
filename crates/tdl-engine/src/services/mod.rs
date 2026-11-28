//! Headless application service modules (`dl`, `up`, `forward`, `chat`, `auth`, `account`,
//! `migrate`, `doctor`, `update`, MIME, Telegram HTML).

pub mod account;
pub mod auth;
pub mod chat;
pub mod dl;
pub mod doctor;
pub mod forward;
pub mod html;
pub mod migrate;
pub mod mime;
pub mod up;
pub mod update;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use sha2::{Digest as _, Sha256};
use tdl_core::{
    CompiledExpr, EnvMessage, EnvMessageMedia, ExprEnvKind, ExprEvaluator, ExprInputMode,
    FieldsIntrospector, LinkTarget, TransferId, parse_peer_url, peer_set_lookup,
    resolve_expr_input,
};
use tdl_protocol::{MessageSummary, PeerIdKind, PeerRefData, ProtocolError};
use uuid::Uuid;

use crate::cancel::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;

/// Returns Go-compatible `-` field introspection output for `kind`.
pub fn introspect_fields(kind: ExprEnvKind) -> String {
    FieldsIntrospector::format_fields(&FieldsIntrospector::fields_for(kind))
}

pub(crate) fn message_to_env_message(msg: &MessageSummary) -> EnvMessage {
    let media = match &msg.media {
        Some(m) => EnvMessageMedia {
            name: m.file_name.clone().unwrap_or_default(),
            size: m.size.and_then(|s| i64::try_from(s).ok()).unwrap_or(0),
            dc: m.location.dc_id(),
        },
        None => EnvMessageMedia::default(),
    };
    EnvMessage {
        mentioned: msg.mentioned,
        silent: msg.silent,
        from_scheduled: msg.from_scheduled,
        pinned: msg.pinned,
        id: msg.id,
        from_id: msg.from_id.unwrap_or(0),
        date: msg.date,
        message: msg.text.clone(),
        media,
        views: msg.views.unwrap_or(0),
        forwards: msg.forwards.unwrap_or(0),
    }
}

/// Retries a home-DC RPC on `ProtocolError::FloodWait` using the engine's `CooldownRegistry`,
/// returning non-`FloodWait` protocol errors (or `FloodWait` once retries are exhausted) intact.
pub(crate) async fn retry_on_flood_raw<F, Fut, T>(
    engine: &EngineHandle,
    cancel: &CancelToken,
    mut op: F,
) -> Result<Result<T, ProtocolError>, EngineError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProtocolError>>,
{
    let max_flood_retries = engine.config().max_chunk_retries.max(3);
    let mut flood_attempts: u32 = 0;
    let home_dc = engine.backend().home_dc();

    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        match op().await {
            Ok(val) => return Ok(Ok(val)),
            Err(ProtocolError::FloodWait { seconds, premium }) => {
                flood_attempts += 1;
                if flood_attempts > max_flood_retries {
                    return Ok(Err(ProtocolError::FloodWait { seconds, premium }));
                }
                engine
                    .pool()
                    .cooldowns()
                    .record_dc_flood(home_dc, seconds, premium);
                engine
                    .pool()
                    .cooldowns()
                    .wait_dc_ready(home_dc, None, cancel, engine.bus())
                    .await?;
            }
            Err(ProtocolError::DcFloodWait {
                dc_id,
                seconds,
                premium,
            }) => {
                flood_attempts += 1;
                if flood_attempts > max_flood_retries {
                    return Ok(Err(ProtocolError::DcFloodWait {
                        dc_id,
                        seconds,
                        premium,
                    }));
                }
                engine
                    .pool()
                    .cooldowns()
                    .record_dc_flood(dc_id, seconds, premium);
                engine
                    .pool()
                    .cooldowns()
                    .wait_dc_ready(dc_id, None, cancel, engine.bus())
                    .await?;
            }
            Err(other) => return Ok(Err(other)),
        }
    }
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
    let target = LinkTarget::Username(clean.to_string());
    retry_on_flood(engine, cancel, || engine.backend().resolve_peer(&target)).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerTargetClass {
    /// Expression syntax, whitespace, or boolean/nil literals.
    NotPeer,
    /// Unambiguous peer reference (`@username`, Telegram/http URL, or numeric `i64` ID).
    UnambiguousPeer,
    /// Bare identifier (`[A-Za-z0-9_]+`) that may be an env field or an uncached username.
    BareIdent,
}

fn classify_peer_target(trimmed: &str) -> PeerTargetClass {
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return PeerTargetClass::NotPeer;
    }
    if trimmed.contains(['"', '\'', '`', '{', '}', '(', ')', '[', ']']) {
        return PeerTargetClass::NotPeer;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("tg://")
        || lower.starts_with("t.me/")
        || lower.starts_with("telegram.me/")
        || lower.starts_with("telegram.dog/")
    {
        return PeerTargetClass::UnambiguousPeer;
    }
    if matches!(lower.as_str(), "true" | "false" | "nil" | "null") {
        return PeerTargetClass::NotPeer;
    }
    if let Some(rest) = trimmed.strip_prefix('@') {
        return if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            PeerTargetClass::UnambiguousPeer
        } else {
            PeerTargetClass::NotPeer
        };
    }
    if trimmed.parse::<i64>().is_ok() {
        return PeerTargetClass::UnambiguousPeer;
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        PeerTargetClass::BareIdent
    } else {
        PeerTargetClass::NotPeer
    }
}

fn is_known_dest_env_ident(ident: &str, env_kind: ExprEnvKind) -> bool {
    match env_kind {
        ExprEnvKind::UploadEnv => matches!(
            ident,
            "FilePath" | "FileName" | "FileExt" | "ThumbPath" | "MIME"
        ),
        ExprEnvKind::ForwardEnv => matches!(ident, "From" | "Message"),
        ExprEnvKind::ChatDialog => {
            matches!(ident, "ID" | "Type" | "VisibleName" | "Username" | "Topics")
        }
        ExprEnvKind::EnvMessage => matches!(
            ident,
            "Mentioned"
                | "Silent"
                | "FromScheduled"
                | "Pinned"
                | "ID"
                | "FromID"
                | "Date"
                | "Message"
                | "Media"
                | "Views"
                | "Forwards"
        ),
    }
}

pub(crate) async fn compile_destination_expr(
    engine: &EngineHandle,
    raw: Option<&str>,
    env_kind: ExprEnvKind,
    known_peers: &HashSet<String>,
    peer_cache: &mut HashMap<String, PeerRefData>,
    cancel: &CancelToken,
) -> Result<Option<CompiledExpr>, EngineError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    if !Path::new(raw).is_file()
        && !Path::new(trimmed).is_file()
        && !known_peers.contains(raw)
        && !known_peers.contains(trimmed)
    {
        let should_resolve = match classify_peer_target(trimmed) {
            PeerTargetClass::UnambiguousPeer => true,
            PeerTargetClass::BareIdent => !is_known_dest_env_ident(trimmed, env_kind),
            PeerTargetClass::NotPeer => false,
        };
        if should_resolve {
            let peer = resolve_peer_str(engine, trimmed, cancel).await?;
            peer_cache.insert(trimmed.to_string(), peer);
            let escaped = serde_json::to_string(trimmed).map_err(|e| {
                EngineError::InvalidInput(format!("failed to quote peer '{trimmed}': {e}"))
            })?;
            return Ok(Some(ExprEvaluator::compile(&escaped)?));
        }
    }

    let expr_input = if Path::new(raw).is_file() {
        raw
    } else {
        trimmed
    };
    let resolved = resolve_expr_input(
        expr_input,
        ExprInputMode::Destination,
        peer_set_lookup(known_peers),
    )?
    .unwrap_or_else(|| r#""""#.to_string());
    Ok(Some(ExprEvaluator::compile(&resolved)?))
}

pub(crate) fn normalize_ext_filters(exts: &[String]) -> Vec<String> {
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
    TransferId::from_uuid(Uuid::from_bytes(bytes))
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

    // 1. Page upward from `anchor.id` while the highest ID in the window matches `grouped_id`.
    let mut cursor_low = anchor.id;
    let mut seen_up_cursors: HashSet<i32> = HashSet::new();
    for _ in 0..16 {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        if !seen_up_cursors.insert(cursor_low) {
            break;
        }
        let window_top = cursor_low.saturating_add(STEP).saturating_add(1);
        let query = tdl_protocol::HistoryQuery {
            offset_id: window_top,
            offset_date: 0,
            add_offset: 0,
            limit: STEP,
            max_id: 0,
            min_id: cursor_low,
            takeout_id,
        };
        let batch =
            retry_on_flood(engine, cancel, || engine.backend().get_history(peer, query)).await?;

        if batch.is_empty() {
            break;
        }
        let mut max_batch_id = i32::MIN;
        let mut max_matches_group = false;
        for m in batch {
            if m.id > max_batch_id {
                max_batch_id = m.id;
                max_matches_group = m.grouped_id == Some(gid);
            }
            if m.grouped_id == Some(gid) {
                by_id.insert(m.id, m);
            }
        }
        if !max_matches_group || max_batch_id < cursor_low.saturating_add(STEP) {
            break;
        }
        cursor_low = max_batch_id;
    }

    // 2. Page downward from `anchor.id` while the lowest ID in the window matches `grouped_id`.
    let mut offset_id = anchor.id;
    let mut seen_down_offsets: HashSet<i32> = HashSet::new();
    for _ in 0..16 {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        if offset_id <= 1 || !seen_down_offsets.insert(offset_id) {
            break;
        }
        let query = tdl_protocol::HistoryQuery {
            offset_id,
            offset_date: 0,
            add_offset: 0,
            limit: STEP,
            max_id: 0,
            min_id: 0,
            takeout_id,
        };
        let batch =
            retry_on_flood(engine, cancel, || engine.backend().get_history(peer, query)).await?;

        if batch.is_empty() {
            break;
        }
        let mut min_batch_id = i32::MAX;
        let mut min_matches_group = false;
        for m in batch {
            if m.id < min_batch_id {
                min_batch_id = m.id;
                min_matches_group = m.grouped_id == Some(gid);
            }
            if m.grouped_id == Some(gid) {
                by_id.insert(m.id, m);
            }
        }
        if !min_matches_group || min_batch_id <= 1 {
            break;
        }
        offset_id = min_batch_id;
    }

    Ok(by_id.into_values().collect())
}
