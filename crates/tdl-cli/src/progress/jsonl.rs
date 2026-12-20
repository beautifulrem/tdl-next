//! `--progress-jsonl` machine-readable progress stream on `stderr`.
//!
//! Emits only structured fields from accepted [`TaskProgressSnapshot`]s — never labels,
//! paths, credentials, or free-form event messages. Other diagnostics (warnings, the
//! final `--json-errors` record) may still appear on `stderr` around this stream, so
//! consumers must parse by `type` rather than assume every line is progress.

use serde_json::json;
use tdl_engine::{EngineEvent, TaskProgressSnapshot};

use super::InlineProgressState;

fn progress(s: &TaskProgressSnapshot) -> String {
    json!({
        "schema_version": 1,
        "type": "progress",
        "task_id": s.task_id.to_string(),
        "kind": s.kind.as_str(),
        "state": s.state.as_str(),
        "bytes_done": s.bytes_done,
        "total_bytes": s.total_bytes,
        "chunks_done": s.chunks_done,
        "total_chunks": s.total_chunks,
        "bytes_per_sec": s.bytes_per_sec,
        "eta_seconds": s.eta_seconds,
        "active_workers": s.active_workers,
        "target_workers": s.target_workers,
        "updated_at_ms": s.updated_at_ms,
    })
    .to_string()
}

pub(super) fn apply(state: &mut InlineProgressState, event: EngineEvent) -> Option<String> {
    let id = match event {
        EngineEvent::TaskAdded { task_id, .. } | EngineEvent::TaskStateChanged { task_id, .. } => {
            task_id
        }
        EngineEvent::TransferProgress(snap) => {
            let (snap, changed) = state.record_progress(snap, true)?;
            return changed.then(|| progress(snap));
        }
        EngineEvent::RateLimitWait {
            task_id,
            wait_seconds,
            until_ms,
            premium,
            ..
        } => {
            let line = json!({
                "schema_version": 1,
                "type": "rate_limit",
                "task_id": task_id.map(|id| id.to_string()),
                "wait_seconds": wait_seconds,
                "until_ms": until_ms,
                "premium": premium,
            });
            return Some(line.to_string());
        }
        EngineEvent::TaskDestinationChanged { .. }
        | EngineEvent::LogNotice { .. }
        | EngineEvent::Error { .. } => return None,
    };
    // Emit only the accepted snapshot, not a delayed raw event or its freeform message.
    let previous = state.tasks.get(&id).cloned();
    state.apply_event(event, false);
    let current = state.tasks.get(&id)?;
    (Some(current) != previous.as_ref()).then(|| progress(current))
}

/// Lag recovery marker plus a full snapshot replay, so a consumer that missed events can
/// rebuild state without guessing which tasks are still live.
pub(super) fn resync(state: &InlineProgressState) -> impl Iterator<Item = String> {
    std::iter::once(r#"{"schema_version":1,"type":"resync"}"#.to_owned())
        .chain(state.tasks.values().map(progress))
}
