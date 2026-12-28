use std::time::{SystemTime, UNIX_EPOCH};

use tdl_core::{ChunkBitmap, TransferId, TransferKind, TransferTask};
use tdl_protocol::should_use_big_file;
use tdl_storage::TaskClaimSpec;

use super::{EngineError, KernelUploadRequest, TransferKernel, UploadChecks, UploadPlan, checks};
use crate::scheduler::claim_precondition;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct UploadResumeState {
    file_id: i64,
    part_size: i32,
    // Old records without a content digest cannot safely reuse remote parts.
    parts_sha256: [u8; 32],
    #[serde(default)]
    mtime_secs: Option<i64>,
    #[serde(default)]
    mtime_subsec_nanos: Option<u32>,
}

impl TransferKernel {
    pub(super) async fn prepare_upload_claim(
        &self,
        req: &KernelUploadRequest,
        initial_id: TransferId,
        checks: &UploadChecks,
        source_modified: Option<SystemTime>,
    ) -> Result<(TaskClaimSpec, UploadPlan), EngineError> {
        let now_ms = tdl_core::now_unix_ms();
        let total_size = checks.size;
        let meta_key = format!("upload_state:{initial_id}");
        let mtime = source_modified.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        let mtime_secs = mtime.map(|d| d.as_secs() as i64);
        let mtime_subsec_nanos = mtime.map(|d| d.subsec_nanos());
        let parts_sha256 = checks.parts_digest();
        let total_parts = checks::part_count(total_size, checks.part_size)?;

        let existing = self.storage.get_task(initial_id).await?;
        let precondition = claim_precondition(
            existing.as_ref(),
            TransferKind::Upload,
            &req.namespace,
            req.restart,
        )?;
        let existing = existing.filter(|_| !req.restart);
        let saved = if existing.as_ref().is_some_and(|task| {
            task.destination.as_deref() == Some(req.source_path.as_path())
                && task.bitmap.total_size() == total_size
        }) {
            self.storage
                .get_app_metadata(&meta_key)
                .await?
                .and_then(|raw| serde_json::from_str::<UploadResumeState>(&raw).ok())
                .filter(|state| {
                    state.file_id > 0
                        && state.part_size == checks.part_size
                        && state.parts_sha256 == parts_sha256
                        && state.mtime_secs.is_none_or(|m| Some(m) == mtime_secs)
                        && state
                            .mtime_subsec_nanos
                            .is_none_or(|ns| Some(ns) == mtime_subsec_nanos)
                })
        } else {
            None
        };

        let mut task = existing.unwrap_or_else(|| {
            let mut task = TransferTask::new(
                req.namespace.clone(),
                TransferKind::Upload,
                total_size,
                now_ms,
            );
            task.id = initial_id;
            task
        });
        let (state, metadata_update) = match saved {
            Some(state) => (state, None),
            None => {
                let state = UploadResumeState {
                    // The v4 version nibble keeps the low 63 bits of the LE value nonzero.
                    file_id: TransferId::new().as_uuid().to_u128_le() as i64 & i64::MAX,
                    part_size: checks.part_size,
                    parts_sha256,
                    mtime_secs,
                    mtime_subsec_nanos,
                };
                let json =
                    serde_json::to_string(&state).map_err(|e| EngineError::Io(e.to_string()))?;
                task.bitmap = ChunkBitmap::new(total_size);
                task.destination = Some(req.source_path.clone());
                task.updated_at_ms = now_ms;
                // Persisted atomically with `tasks` + `chunk_bitmaps` in `claim_task_running_with_receipt`
                // so a crash or concurrent process cannot pair stale `upload_state` with a new bitmap.
                (state, Some((meta_key, Some(json))))
            }
        };

        Ok((
            TaskClaimSpec {
                task,
                restart: req.restart,
                precondition,
                part_header_crc32: None,
                metadata_update,
                now_ms,
            },
            UploadPlan {
                is_big: should_use_big_file(total_size),
                file_id: state.file_id,
                part_size: state.part_size,
                total_parts,
            },
        ))
    }
}
