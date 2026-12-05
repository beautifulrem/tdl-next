use std::fs::{File, Metadata};
use std::io::{ErrorKind, Read};
use std::path::Path;

use tdl_core::{ChunkBitmap, TransferId, TransferKind, TransferState};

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
    // Batched marks carry the `.part` header CRC, which is only read back from SQLite.
    storage.flush().await?;

    let all_tasks = storage.list_tasks(None, None).await?;
    let mut report = ReconcileReport::default();

    for task in all_tasks {
        if task.state.is_terminal() {
            continue;
        }
        report.inspected_tasks += 1;

        if task.kind == TransferKind::Download {
            let part_header_crc32 = storage
                .get_bitmap_with_crc(task.id)
                .await?
                .and_then(|(_, crc)| crc);
            let confirmed_empty = task.media.as_ref().and_then(|media| media.size) == Some(0);
            let staging = task.staging_path.clone();
            let dest = task.destination.clone();
            let bitmap = task.bitmap.clone();

            let inspection = tokio::task::spawn_blocking(move || {
                inspect_download_paths(
                    staging.as_deref(),
                    dest.as_deref(),
                    &bitmap,
                    part_header_crc32,
                    confirmed_empty,
                )
            })
            .await
            .map_err(|e| StorageError::Io(format!("reconcile inspection panicked: {e}")))?;

            match inspection {
                FsInspection::UnsafePath => {
                    if task.state != TransferState::Failed {
                        // Paused cannot fail directly; it goes through Queued.
                        let via: &[TransferState] = if task.state == TransferState::Paused {
                            &[TransferState::Queued]
                        } else {
                            &[]
                        };
                        storage
                            .update_task_state_via(
                                task.id,
                                via,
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
                    // Only Running can complete, and Failed can only be retried through Queued.
                    let via: &[TransferState] = match task.state {
                        TransferState::Running => &[],
                        TransferState::Failed => &[TransferState::Queued, TransferState::Running],
                        _ => &[TransferState::Running],
                    };
                    storage
                        .update_task_state_via(
                            task.id,
                            via,
                            TransferState::Completed,
                            None,
                            None,
                            now_ms,
                        )
                        .await?;
                    report.finalized_completed.push(task.id);
                    continue;
                }
                FsInspection::ResetBitmap => {
                    if task.state.is_active() {
                        pause_interrupted(storage, &mut report, task.id, now_ms).await?;
                    }
                    storage
                        .reset_bitmap(task.id, task.bitmap.total_size(), now_ms)
                        .await?;
                    report.bitmaps_reset.push(task.id);
                    continue;
                }
                FsInspection::KeepBitmap => {
                    if task.state.is_active() {
                        pause_interrupted(storage, &mut report, task.id, now_ms).await?;
                    }
                    report.preserved_for_resume.push(task.id);
                    continue;
                }
                FsInspection::NoBitmap => {}
            }
        }

        if task.state.is_active() {
            pause_interrupted(storage, &mut report, task.id, now_ms).await?;
        }
    }

    Ok(report)
}

/// Pauses a still-active task as interrupted by the unexpected shutdown and records it.
async fn pause_interrupted(
    storage: &StorageHandle,
    report: &mut ReconcileReport,
    task_id: TransferId,
    now_ms: i64,
) -> Result<(), StorageError> {
    storage
        .update_task_state(
            task_id,
            TransferState::Paused,
            Some("interrupted by unexpected shutdown".to_string()),
            None,
            now_ms,
        )
        .await?;
    report.paused_interrupted.push(task_id);
    Ok(())
}

fn inspect_download_paths(
    staging_path: Option<&Path>,
    destination: Option<&Path>,
    bitmap: &ChunkBitmap,
    part_header_crc32: Option<u32>,
    confirmed_empty: bool,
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
        && (bitmap.total_size() != 0 || confirmed_empty)
        && bitmap.is_complete()
        && part_header_crc32.is_none_or(|crc| header_matches(dest, bitmap.total_size(), crc))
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
        Err(_) => return FsInspection::ResetBitmap,
    };

    if !meta.is_file() {
        return FsInspection::UnsafePath;
    }

    if part_progress_matches(part, &meta, bitmap, part_header_crc32) {
        FsInspection::KeepBitmap
    } else {
        FsInspection::ResetBitmap
    }
}

fn part_progress_matches(
    part: &Path,
    meta: &Metadata,
    bitmap: &ChunkBitmap,
    expected_crc: Option<u32>,
) -> bool {
    let total_size = bitmap.total_size();
    let Some(last) = bitmap.ranges().last() else {
        return false;
    };
    if !meta.is_file() || meta.len() > total_size || meta.len() < last.end {
        return false;
    }
    let header_len = total_size.min(4096) as usize;
    if !bitmap.contains_range(0, header_len as u64) {
        return true;
    }
    let Some(expected_crc) = expected_crc else {
        return false;
    };
    header_matches(part, total_size, expected_crc)
}

fn header_matches(path: &Path, total_size: u64, expected_crc: u32) -> bool {
    let mut header = [0u8; 4096];
    let header = &mut header[..total_size.min(4096) as usize];
    File::open(path)
        .and_then(|mut file| file.read_exact(header))
        .is_ok()
        && compute_part_header_crc32(header) == expected_crc
}

/// Checks that the staging file matches its recorded ranges and completed header checksum.
pub fn validate_part_for_resume(
    part: &Path,
    bitmap: &ChunkBitmap,
    expected_crc: Option<u32>,
) -> bool {
    std::fs::symlink_metadata(part)
        .is_ok_and(|meta| part_progress_matches(part, &meta, bitmap, expected_crc))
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
