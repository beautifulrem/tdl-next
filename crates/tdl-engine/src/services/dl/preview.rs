//! Read-only download observations shared by dry runs and guarded execution.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tdl_core::{TransferId, TransferTask};

use super::{
    CandidateItem, DownloadCandidates, DownloadOptions, DownloadSummary, destination_exists_error,
};
use crate::services::file_identity::FileIdentity;
use crate::services::plan::{TransferPlan, fingerprint};
use crate::{CancelToken, EngineError, EngineHandle};

/// One planned download as `EngineHandle::preview_download` reports it, resolved without
/// creating directories, writing transfer storage, or fetching media chunks.
#[derive(Debug, serde::Serialize)]
pub struct DownloadPreviewItem {
    pub peer_kind: &'static str,
    pub peer_id: i64,
    pub message_id: i32,
    pub media_id: String,
    #[serde(serialize_with = "crate::services::serialize_path_display")]
    pub destination: PathBuf,
    pub total_bytes: Option<u64>,
    pub destination_state: Option<String>,
    pub path_id: TransferId,
    /// Only verify a previously published file. Never download or replace it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify_task_id: Option<TransferId>,
}

// A retry can have a different task ID after an earlier completed download.
// Keep the original path ID for locking and plan comparison.
pub(super) async fn pending_publications(
    engine: &EngineHandle,
    ctx: &super::DownloadPlanCtx<'_>,
) -> Result<HashMap<TransferId, TransferTask>, EngineError> {
    if !ctx.preflight || ctx.opts.restart {
        return Ok(HashMap::new());
    }
    let storage = engine.storage();
    let tasks = storage.checked_publications(&ctx.opts.namespace).await?;
    if tasks.is_empty() {
        return Ok(HashMap::new());
    }
    let retries: HashMap<TransferId, TransferId> = storage
        .filter_app_metadata_prefix(super::RETRY_PREFIX, |key, value| {
            Some((
                value.parse().ok()?,
                key.strip_prefix(super::RETRY_PREFIX)?.parse().ok()?,
            ))
        })
        .await?
        .into_iter()
        .collect();
    Ok(tasks
        .into_iter()
        .map(|task| {
            let path_id = retries.get(&task.id).copied().unwrap_or(task.id);
            (path_id, task)
        })
        .collect())
}

impl DownloadCandidates {
    /// Keep the resolved candidates for execution. Retrying the lookup after
    /// validating the preview could fetch a different set of messages.
    pub(super) async fn inspect(
        mut self,
        engine: &EngineHandle,
        opts: &DownloadOptions,
        mut summary: DownloadSummary,
        cancel: &CancelToken,
        output: Option<&mut Vec<DownloadPreviewItem>>,
    ) -> Result<(Vec<CandidateItem>, DownloadSummary), EngineError> {
        let overwrite = opts.overwrite;
        let token = cancel.clone();
        let skipped = std::mem::take(&mut self.skipped_items);
        let (mut planned, items, mut summary) = tokio::task::spawn_blocking(move || {
            let mut items = Vec::new();
            let (planned, _) = self.plan(Some(&mut items), overwrite, &mut summary, &token)?;
            Ok::<_, EngineError>((planned, items, summary))
        })
        .await
        .map_err(|e| EngineError::Io(format!("preview task panicked: {e}")))??;
        summary.plan = Some(summary.preview(engine, opts, &items, skipped));
        if let Some(output) = output {
            *output = items;
        } else {
            for (candidate, item) in planned.iter_mut().zip(items) {
                candidate.reviewed = Some(ReviewedDestination::new(
                    item.destination,
                    item.destination_state,
                    item.verify_task_id,
                ));
            }
        }
        Ok((planned, summary))
    }
}

impl DownloadSummary {
    fn preview(
        &self,
        engine: &EngineHandle,
        opts: &DownloadOptions,
        items: &[DownloadPreviewItem],
        skipped: Vec<Value>,
    ) -> TransferPlan {
        TransferPlan::new(
            engine,
            "download",
            json!({
                "dry_run_count": items.len(),
                "dry_run_items": items,
                "skipped_items": skipped,
                "skipped_existing": self.skipped_existing,
                "skipped_filtered": self.skipped_filtered,
                "skipped_deleted": self.skipped_deleted,
                "deleted_ids": self.deleted_ids,
                "failed": self.failed.iter().map(|(source, error)| json!({ "source": source, "error": error })).collect::<Vec<_>>(),
                "rewrite_ext": opts.rewrite_ext,
                "skip_same": opts.skip_same,
                "overwrite": opts.overwrite,
                "restart": opts.restart,
            }),
        )
    }
}

/// Only the exact file observed in the approved plan may be replaced.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReviewedDestination {
    path: PathBuf,
    state: Option<String>,
    pub(crate) verify_task_id: Option<TransferId>,
}

impl ReviewedDestination {
    pub(crate) fn appeared(path: &Path) -> EngineError {
        EngineError::execution_change(json!({
            "field": "destination_state", "destination": path.display().to_string(),
            "expected": null, "actual": "exists"
        }))
    }

    pub(in crate::services) fn new(
        path: PathBuf,
        state: Option<String>,
        verify_task_id: Option<TransferId>,
    ) -> Arc<Self> {
        Arc::new(Self {
            path,
            state,
            verify_task_id,
        })
    }

    pub(crate) fn verify_path(&self, resolved: &Path) -> Result<(), EngineError> {
        if resolved != self.path {
            return Err(EngineError::execution_change(json!({
                "field": "destination", "expected": self.path.display().to_string(),
                "actual": resolved.display().to_string()
            })));
        }
        // Check again under the destination lock, before any media is fetched.
        self.allow_overwrite(resolved).map(|_| ())
    }

    pub(crate) fn allow_overwrite(&self, target: &Path) -> Result<bool, EngineError> {
        self.check_state(target, destination_state(target)?)
    }

    pub(crate) fn verify_displaced(
        &self,
        saved: &tdl_core::DisplacedFile,
    ) -> Result<(), EngineError> {
        let meta = saved.metadata()?;
        let actual = if meta.is_file() {
            let (dir, name) = saved.entry();
            destination_id(
                FileIdentity::from_entry(dir, name.as_os_str(), &meta)?,
                meta.modified().map(|t| t.into_std()),
            )
        } else {
            "not a regular file".into()
        };
        self.check_state(&self.path, Some(actual)).map(drop)
    }

    fn check_state(&self, target: &Path, actual: Option<String>) -> Result<bool, EngineError> {
        // Sniffing may change the extension. An alternate path was never
        // inspected, so it can only be published with a no-replace rename.
        let expected = self.state.as_ref().filter(|_| target == self.path);
        if expected != actual.as_ref() {
            return Err(EngineError::execution_change(json!({
                "field": "destination_state", "destination": target.display().to_string(),
                "expected": expected, "actual": actual
            })));
        }
        Ok(expected.is_some() && self.verify_task_id.is_none())
    }
}

fn destination_id(identity: FileIdentity, modified: std::io::Result<SystemTime>) -> String {
    // Upload receipts historically clamp pre-epoch times to zero. Distinguish
    // those times in download plans without changing existing receipt keys.
    match modified.unwrap_or(UNIX_EPOCH).duration_since(UNIX_EPOCH) {
        Ok(_) => fingerprint(identity),
        Err(before) => fingerprint((identity, before.duration())),
    }
}

fn destination_state(path: &Path) -> Result<Option<String>, EngineError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(destination_id(
            FileIdentity::from_path(path, &meta),
            meta.modified(),
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(EngineError::from_io_with_path(
            path.display().to_string(),
            e,
        )),
    }
}

impl CandidateItem {
    pub(super) fn select_publication(
        &mut self,
        pending: &HashMap<TransferId, TransferTask>,
        rewrite: bool,
    ) {
        if let Some(task) = pending.get(&self.det_id)
            && super::matches_publication(task, &self.media, &self.final_path, rewrite)
            && let Some(path) = tdl_storage::published_download_path(task)
            && let Some(name) = path.file_name()
        {
            self.rel_path.set_file_name(name);
            self.final_path = path.to_owned();
            self.verify_task_id = Some(task.id);
        }
    }

    pub(super) fn skipped(&self, existing: &Path) -> Result<Value, EngineError> {
        Ok(json!({
            "decision": "existing", "peer_kind": self.peer_kind,
            "peer_id": self.peer_id, "message_id": self.msg_id,
            "media_id": fingerprint(self.media.location.payload_id()),
            "total_bytes": self.media.size,
            "destination": self.final_path.display().to_string(),
            "existing": existing.display().to_string(),
            "destination_state": destination_state(existing)?,
            "path_id": self.det_id,
        }))
    }

    pub(super) fn preview(&self, overwrite: bool) -> Result<DownloadPreviewItem, EngineError> {
        let state = destination_state(&self.final_path)?;
        if state.is_some() && !overwrite && self.verify_task_id.is_none() {
            return Err(destination_exists_error(&self.final_path));
        }
        Ok(DownloadPreviewItem {
            peer_kind: self.peer_kind,
            peer_id: self.peer_id,
            message_id: self.msg_id,
            media_id: fingerprint(self.media.location.payload_id()),
            destination: self.final_path.clone(),
            total_bytes: self.media.size,
            destination_state: state,
            path_id: self.det_id,
            verify_task_id: self.verify_task_id,
        })
    }
}

#[test]
fn checked_overwrite_verifies_the_entry_moved_after_the_path_check() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target =
        tdl_core::SafePath::resolve_contained(dir.path(), Path::new("out.bin")).expect("path");
    let path = target.as_path();
    std::fs::write(path, b"approved").expect("original");
    let reviewed = ReviewedDestination::new(
        path.to_owned(),
        destination_state(path).expect("stat"),
        None,
    );
    assert!(reviewed.allow_overwrite(path).expect("match"));

    std::fs::rename(path, dir.path().join("original")).expect("move");
    std::fs::write(path, b"incoming").expect("replacement");
    let saved = target.displace().expect("preserve");
    assert!(matches!(
        reviewed.verify_displaced(&saved),
        Err(EngineError::PlanChanged { .. })
    ));
    saved.restore().expect("restore");
    assert_eq!(std::fs::read(path).expect("incoming"), b"incoming");
}
