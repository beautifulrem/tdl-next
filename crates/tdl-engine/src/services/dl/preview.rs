//! What a dry run reports about each download.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

use super::{CandidateItem, DownloadOptions, DownloadSummary};
use crate::services::file_identity::modified_parts;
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
    size: u64,
    modified_secs: i64,
    modified_nanos: u32,
}

impl DestinationState {
    pub(super) fn read(path: &Path) -> Result<Option<Self>, EngineError> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                let (modified_secs, modified_nanos) = modified_parts(&meta);
                Ok(Some(Self {
                    size: meta.len(),
                    modified_secs,
                    modified_nanos,
                }))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(EngineError::from_io_with_path(
                path.display().to_string(),
                e,
            )),
        }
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
            destination_state: self.destination_state.clone(),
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
        // Paths are shown as text, which can hide differences between non-UTF-8 names.
        let raw_paths: Vec<_> = items
            .iter()
            .map(|item| item.destination.as_os_str().as_encoded_bytes())
            .collect();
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
                "destinations_id": fingerprint(raw_paths),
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
