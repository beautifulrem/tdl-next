use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;

use tdl_core::{TransferKind, TransferState};

use crate::error::StorageError;
use crate::handle::StorageHandle;
use crate::models::{ReconcileReport, compute_part_header_crc32};

enum FsInspection {
    UnsafePath,
    FinalizedComplete,
    ResetBitmap,
    KeepBitmap,
    NoBitmap,
}

pub(crate) async fn reconcile_storage(
    storage: &StorageHandle,
    now_ms: i64,
) -> Result<ReconcileReport, StorageError> {
    storage.flush().await?;

    let all_tasks = storage.list_tasks(None, None).await?;
    let mut report = ReconcileReport::default();

    for task in all_tasks {
        if task.state.is_terminal() {
            continue;
        }
        report.inspected_tasks += 1;

        let (_, part_header_crc32) = storage
            .get_bitmap_with_crc(task.id)
            .await?
            .unwrap_or_else(|| (task.bitmap.clone(), None));

        if task.kind == TransferKind::Download {
            let staging = task.staging_path.clone();
            let dest = task.destination.clone();
            let bitmap = task.bitmap.clone();

            let inspection = tokio::task::spawn_blocking(move || {
                inspect_download_paths(
                    staging.as_deref(),
                    dest.as_deref(),
                    &bitmap,
                    part_header_crc32,
                )
            })
            .await
            .map_err(|e| StorageError::Io(format!("reconcile inspection panicked: {e}")))?;

            match inspection {
                FsInspection::UnsafePath => {
                    if task.state == TransferState::Paused {
                        let _ = storage
                            .update_task_state(
                                task.id,
                                TransferState::Queued,
                                Some("reconciling unsafe path".to_string()),
                                None,
                                now_ms,
                            )
                            .await?;
                    }
                    if task.state != TransferState::Failed {
                        storage
                            .update_task_state(
                                task.id,
                                TransferState::Failed,
                                Some("unsafe symlink or directory at transfer path".to_string()),
                                None,
                                now_ms,
                            )
                            .await?;
                    }
                    storage
                        .reset_bitmap(task.id, task.bitmap.total_size(), now_ms)
                        .await?;
                    report.failed_unsafe_paths.push(task.id);
                    continue;
                }
                FsInspection::FinalizedComplete => {
                    if task.state != TransferState::Running {
                        if task.state == TransferState::Failed {
                            let _ = storage
                                .update_task_state(
                                    task.id,
                                    TransferState::Queued,
                                    None,
                                    None,
                                    now_ms,
                                )
                                .await?;
                        }
                        let _ = storage
                            .update_task_state(task.id, TransferState::Running, None, None, now_ms)
                            .await?;
                    }
                    storage
                        .update_task_state(task.id, TransferState::Completed, None, None, now_ms)
                        .await?;
                    report.finalized_completed.push(task.id);
                    continue;
                }
                FsInspection::ResetBitmap => {
                    if task.state.is_active() {
                        storage
                            .update_task_state(
                                task.id,
                                TransferState::Paused,
                                Some("interrupted by unexpected shutdown".to_string()),
                                None,
                                now_ms,
                            )
                            .await?;
                        report.paused_interrupted.push(task.id);
                    }
                    storage
                        .reset_bitmap(task.id, task.bitmap.total_size(), now_ms)
                        .await?;
                    report.bitmaps_reset.push(task.id);
                    continue;
                }
                FsInspection::KeepBitmap => {
                    if task.state.is_active() {
                        storage
                            .update_task_state(
                                task.id,
                                TransferState::Paused,
                                Some("interrupted by unexpected shutdown".to_string()),
                                None,
                                now_ms,
                            )
                            .await?;
                        report.paused_interrupted.push(task.id);
                    }
                    report.preserved_for_resume.push(task.id);
                    continue;
                }
                FsInspection::NoBitmap => {}
            }
        }

        if task.state.is_active() {
            storage
                .update_task_state(
                    task.id,
                    TransferState::Paused,
                    Some("interrupted by unexpected shutdown".to_string()),
                    None,
                    now_ms,
                )
                .await?;
            report.paused_interrupted.push(task.id);
        }
    }

    storage.flush().await?;
    Ok(report)
}

fn inspect_download_paths(
    staging_path: Option<&Path>,
    destination: Option<&Path>,
    bitmap: &tdl_core::ChunkBitmap,
    part_header_crc32: Option<u32>,
) -> FsInspection {
    if is_symlink_or_dir(staging_path) || is_symlink_or_dir(destination) {
        return FsInspection::UnsafePath;
    }

    let staging_exists = staging_path.is_some_and(|p| match std::fs::symlink_metadata(p) {
        Ok(_) => true,
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(_) => true,
    });

    if !staging_exists
        && let Some(dest) = destination
        && let Ok(meta) = std::fs::symlink_metadata(dest)
        && meta.is_file()
        && meta.len() == bitmap.total_size()
        && bitmap.is_complete()
    {
        return FsInspection::FinalizedComplete;
    }

    if bitmap.completed_bytes() == 0 {
        return FsInspection::NoBitmap;
    }

    let Some(part) = staging_path else {
        return FsInspection::ResetBitmap;
    };

    let meta = match std::fs::symlink_metadata(part) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return FsInspection::ResetBitmap,
        Err(_) => return FsInspection::ResetBitmap,
    };

    if !meta.is_file() {
        return FsInspection::UnsafePath;
    }

    let disk_len = meta.len();
    let total_size = bitmap.total_size();
    let max_recorded_end = bitmap.ranges().last().map(|r| r.end).unwrap_or(0);

    if disk_len > total_size || disk_len < max_recorded_end {
        return FsInspection::ResetBitmap;
    }

    if let Some(expected_crc) = part_header_crc32 {
        let header_len = 4096u64.min(total_size);
        if header_len > 0 && bitmap.contains_range(0, header_len) {
            let to_read = usize::try_from(header_len.min(disk_len)).unwrap_or(4096);
            let mut buf = vec![0u8; to_read];
            let Ok(mut f) = File::open(part) else {
                return FsInspection::ResetBitmap;
            };
            if f.read_exact(&mut buf).is_err() {
                return FsInspection::ResetBitmap;
            }
            if compute_part_header_crc32(&buf) != expected_crc {
                return FsInspection::ResetBitmap;
            }
        }
    }

    FsInspection::KeepBitmap
}

fn is_symlink_or_dir(path: Option<&Path>) -> bool {
    let Some(p) = path else {
        return false;
    };
    match std::fs::symlink_metadata(p) {
        Ok(meta) => meta.file_type().is_symlink() || meta.is_dir(),
        Err(_) => false,
    }
}
