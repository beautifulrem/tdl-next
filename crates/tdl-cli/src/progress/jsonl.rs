//! `--progress-jsonl` machine-readable progress stream on `stderr`.
//!
//! Emits only structured fields from accepted [`TaskProgressSnapshot`]s — never labels,
//! paths, credentials, or free-form event messages. Other diagnostics (warnings, the
//! final `--json-errors` record) may still appear on `stderr` around this stream, so
//! consumers must parse by `type` rather than assume every line is progress.

use serde_json::json;
use tdl_engine::{EngineEvent, TaskProgressSnapshot, TransferUpdateKind};

use super::{InlineProgressState, write_plain_stderr};

fn format_progress(s: &TaskProgressSnapshot) -> String {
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

fn emit(s: &TaskProgressSnapshot) {
    let _ = write_plain_stderr(&format_progress(s));
}

pub(super) fn apply_to_line(state: &mut InlineProgressState, event: EngineEvent) -> Option<String> {
    let id = match event {
        EngineEvent::TaskAdded { task_id, .. } | EngineEvent::TaskStateChanged { task_id, .. } => {
            task_id
        }
        EngineEvent::TransferProgress(snap) => {
            return state
                .record_progress(snap, TransferUpdateKind::Progress)
                .and_then(|(snap, changed)| changed.then(|| format_progress(snap)));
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
    state
        .tasks
        .get(&id)
        .filter(|s| Some(*s) != previous.as_ref())
        .map(format_progress)
}

pub(super) fn apply(state: &mut InlineProgressState, event: EngineEvent) {
    if let Some(line) = apply_to_line(state, event) {
        let _ = write_plain_stderr(&line);
    }
}

/// Lag recovery marker plus a full snapshot replay, so a consumer that missed events can
/// rebuild state without guessing which tasks are still live.
pub(super) fn resync(state: &InlineProgressState) {
    let _ = write_plain_stderr(r#"{"schema_version":1,"type":"resync"}"#);
    for s in state.tasks.values() {
        emit(s);
    }
}
