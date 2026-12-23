//! What a dry run reports about each download, and the check that keeps an approved run from
//! replacing any other file.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::Serialize;
use serde_json::{Value, json};

use super::{CandidateItem, DownloadOptions, DownloadSummary};
use crate::services::plan::{TransferPlan, fingerprint};
use crate::{EngineError, EngineHandle};

/// One planned download as `EngineHandle::preview_download` reports it, resolved without
/// creating directories, touching transfer storage, or fetching media chunks.
#[derive(Debug, Serialize)]
pub struct DownloadPreviewItem {
    pub peer_kind: &'static str,
    pub peer_id: i64,
    pub message_id: i32,
    pub media_id: String,
    #[serde(serialize_with = "crate::services::serialize_path_display")]
    pub destination: PathBuf,
    /// The file `--overwrite` would replace.
    pub destination_state: Option<DestinationState>,
    pub total_bytes: Option<u64>,
}

/// Metadata that tells one existing destination from another. Inode numbers are left out
/// because FAT and exFAT mounts can renumber an unchanged file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DestinationState {
    kind: &'static str,
    size: u64,
    modified: String,
}

impl DestinationState {
    pub(super) fn read(path: &Path) -> Result<Option<Self>, EngineError> {
        let io_error = |e| EngineError::from_io_with_path(path.display().to_string(), e);
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(e)),
        };
        let modified = meta.modified().map_err(io_error)?;
        let (sign, offset) = match modified.duration_since(UNIX_EPOCH) {
            Ok(after) => ("", after),
            Err(before) => ("-", before.duration()),
        };
        Ok(Some(Self {
            kind: if meta.is_file() {
                "file"
            } else if meta.is_dir() {
                "directory"
            } else {
                "other"
            },
            size: meta.len(),
            modified: format!("{sign}{}.{:09}", offset.as_secs(), offset.subsec_nanos()),
        }))
    }
}

/// A destination as the approved plan saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewedDestination {
    pub(super) path: PathBuf,
    pub(super) state: Option<DestinationState>,
}

impl ReviewedDestination {
    /// Checks the path and the file on it before any media is fetched.
    pub(crate) fn recheck(&self, resolved: &Path) -> Result<(), EngineError> {
        if resolved != self.path {
            return Err(EngineError::execution_change(json!({
                "field": "destination",
                "expected": self.path.display().to_string(),
                "actual": resolved.display().to_string()
            })));
        }
        self.may_replace(resolved).map(drop)
    }

    /// Whether publishing to `target` replaces the approved file. Fails if anything else is
    /// there. `--rewrite-ext` can pick a name the plan never inspected, so that must be free.
    pub(crate) fn may_replace(&self, target: &Path) -> Result<bool, EngineError> {
        let expected = self.state.as_ref().filter(|_| target == self.path);
        let actual = DestinationState::read(target)?;
        if expected != actual.as_ref() {
            return Err(EngineError::execution_change(json!({
                "field": "destination_state",
                "destination": target.display().to_string(),
                "expected": expected,
                "actual": actual
            })));
        }
        Ok(expected.is_some())
    }
}

impl CandidateItem {
    pub(super) fn preview(&self) -> DownloadPreviewItem {
        DownloadPreviewItem {
            peer_kind: self.peer_kind,
            peer_id: self.peer_id,
            message_id: self.msg_id,
            media_id: fingerprint(self.media.location.payload_id()),
            destination: self.final_path.clone(),
            destination_state: self.reviewed.as_ref().and_then(|r| r.state.clone()),
            total_bytes: self.media.size,
        }
    }
}

impl DownloadSummary {
    pub(super) fn plan(
        &self,
        engine: &EngineHandle,
        opts: &DownloadOptions,
        items: &[DownloadPreviewItem],
        skipped: Vec<Value>,
    ) -> TransferPlan {
        let failed: Vec<_> = self
            .failed
            .iter()
            .map(|(source, error)| json!({"source": source, "error": error}))
            .collect();
        TransferPlan::new(
            engine,
            &opts.namespace,
            "download",
            json!({
                "dry_run_count": items.len(),
                "dry_run_items": items,
                "skipped_items": skipped,
                "skipped_existing": self.skipped_existing,
                "skipped_filtered": self.skipped_filtered,
                "skipped_deleted": self.skipped_deleted,
                "deleted_ids": self.deleted_ids,
                "failed": failed,
                "rewrite_ext": opts.rewrite_ext,
                "overwrite": opts.overwrite,
                "restart": opts.restart,
            }),
        )
    }
}
