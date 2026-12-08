use std::fs::Metadata;
use std::io::{ErrorKind, Read};
use std::path::Path;

use tdl_core::{ChunkBitmap, TransferId, TransferKind, TransferState, TransferTask};

use crate::error::StorageError;
use crate::fs_sec::{open_regular_file_verified, symlink_metadata_stable};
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

        if task.kind == TransferKind::Download
            && reconcile_download_task(storage, &task, &mut report, now_ms).await?
        {
            continue;
        }

        if task.state.is_active() {
            pause_interrupted(storage, &mut report, task.id, now_ms).await?;
        }
    }

    Ok(report)
}

async fn reconcile_download_task(
    storage: &StorageHandle,
    task: &TransferTask,
    report: &mut ReconcileReport,
    now_ms: i64,
) -> Result<bool, StorageError> {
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
                        Some("unsafe non-regular file at transfer path".to_string()),
                        None,
                        now_ms,
                    )
                    .await?;
            }
            storage
                .reset_bitmap(task.id, task.bitmap.total_size(), now_ms)
                .await?;
            report.failed_unsafe_paths.push(task.id);
            Ok(true)
        }
        FsInspection::FinalizedComplete => {
            // Only Running can complete, and Failed can only be retried through Queued.
            let via: &[TransferState] = match task.state {
                TransferState::Running => &[],
                TransferState::Failed => &[TransferState::Queued, TransferState::Running],
                _ => &[TransferState::Running],
            };
            storage
                .update_task_state_via(task.id, via, TransferState::Completed, None, None, now_ms)
                .await?;
            report.finalized_completed.push(task.id);
            Ok(true)
        }
        FsInspection::ResetBitmap => {
            if task.state.is_active() {
                pause_interrupted(storage, report, task.id, now_ms).await?;
            }
            storage
                .reset_bitmap(task.id, task.bitmap.total_size(), now_ms)
                .await?;
            report.bitmaps_reset.push(task.id);
            Ok(true)
        }
        FsInspection::KeepBitmap => {
            if task.state.is_active() {
                pause_interrupted(storage, report, task.id, now_ms).await?;
            }
            report.preserved_for_resume.push(task.id);
            Ok(true)
        }
        FsInspection::NoBitmap => Ok(false),
    }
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
    let staging_meta = staging_path.map(symlink_metadata_stable).transpose();
    let destination_meta = destination.map(symlink_metadata_stable).transpose();
    if [&staging_meta, &destination_meta]
        .into_iter()
        .any(|result| matches!(result, Ok(Some(meta)) if !meta.is_file()))
    {
        return FsInspection::UnsafePath;
    }

    let staging_missing = match &staging_meta {
        Ok(None) => true,
        Ok(Some(_)) => false,
        Err(err) => err.kind() == ErrorKind::NotFound,
    };
    if staging_missing
        && let (Some(dest), Ok(Some(meta))) = (destination, destination_meta)
        && meta.len() == bitmap.total_size()
        && (bitmap.total_size() != 0 || confirmed_empty)
        && bitmap.is_complete()
        && part_header_crc32.is_none_or(|crc| header_matches(dest, &meta, bitmap.total_size(), crc))
    {
        return FsInspection::FinalizedComplete;
    }

    if bitmap.completed_bytes() == 0 {
        return FsInspection::NoBitmap;
    }

    match (staging_path, staging_meta) {
        (Some(part), Ok(Some(meta))) => {
            if part_progress_matches(part, &meta, bitmap, part_header_crc32) {
                FsInspection::KeepBitmap
            } else {
                FsInspection::ResetBitmap
            }
        }
        (Some(_), Err(err)) if err.kind() != ErrorKind::NotFound => FsInspection::KeepBitmap,
        _ => FsInspection::ResetBitmap,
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
    header_matches(part, meta, total_size, expected_crc)
}

fn header_matches(path: &Path, meta: &Metadata, total_size: u64, expected_crc: u32) -> bool {
    let mut header = [0u8; 4096];
    let header = &mut header[..total_size.min(4096) as usize];
    let Ok((mut file, _)) = open_regular_file_verified(path, meta) else {
        return false;
    };
    file.read_exact(header).is_ok() && compute_part_header_crc32(header) == expected_crc
}

/// Checks that the staging file matches its recorded ranges and completed header checksum.
pub fn validate_part_for_resume(
    part: &Path,
    bitmap: &ChunkBitmap,
    expected_crc: Option<u32>,
) -> bool {
    symlink_metadata_stable(part)
        .is_ok_and(|meta| part_progress_matches(part, &meta, bitmap, expected_crc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn inspect_download_paths_preserves_bitmap_on_non_notfound_io_error() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("locked_downloads");
        std::fs::create_dir(&dir).expect("mkdir");
        let part = dir.join("file.bin.part");
        std::fs::write(&part, vec![0xAB; 4096]).expect("write part");

        let mut bitmap = ChunkBitmap::new(8192);
        bitmap.mark_range_done(0, 4096);
        let crc = compute_part_header_crc32(&[0xAB; 4096]);

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");
        let can_enforce_perms =
            matches!(symlink_metadata_stable(&part), Err(ref e) if e.kind() != ErrorKind::NotFound);
        let inspection = inspect_download_paths(Some(&part), None, &bitmap, Some(crc), false);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 700");

        if can_enforce_perms {
            assert!(
                matches!(inspection, FsInspection::KeepBitmap),
                "permission/transient I/O error on staging path must preserve resume bitmap"
            );
        }
    }
}
