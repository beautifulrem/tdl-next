//! What a dry run reports about each download.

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
    size: u64,
    /// Nanoseconds since 1970 as text, because the full range exceeds JSON integers.
    modified_ns: Option<String>,
}

impl DestinationState {
    pub(super) fn read(path: &Path) -> Result<Option<Self>, EngineError> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Ok(Some(Self {
                size: meta.len(),
                modified_ns: meta.modified().ok().map(|time| {
                    match time.duration_since(UNIX_EPOCH) {
                        Ok(after) => after.as_nanos().to_string(),
                        Err(before) => format!("-{}", before.duration().as_nanos()),
                    }
                }),
            })),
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
            .map(|(source, error)| json!({"source": source, "error": error.to_string()}))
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

#[test]
fn destination_state_tells_times_before_1970_apart() {
    use std::time::Duration;
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("old.bin");
    let file = std::fs::File::create(&path).expect("create");
    let state_at = |secs| {
        file.set_modified(UNIX_EPOCH - Duration::from_secs(secs))
            .expect("set mtime");
        DestinationState::read(&path).expect("read")
    };
    assert_ne!(state_at(2), state_at(1));
}
