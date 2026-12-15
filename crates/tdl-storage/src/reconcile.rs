use std::fs::Metadata;
use std::io::{ErrorKind, Read};
use std::path::Path;

use tdl_core::{ChunkBitmap, TransferId, TransferKind, TransferState, TransferTask};

use crate::error::StorageError;
use crate::fs_sec::symlink_metadata_stable;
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

    let tasks = storage.list_unfinished_tasks(None).await?;
    let mut report = ReconcileReport::default();

    for task in tasks {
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
    match inspect_download(storage, task).await? {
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

async fn inspect_download(
    storage: &StorageHandle,
    task: &TransferTask,
) -> Result<FsInspection, StorageError> {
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

    // A crash between rename and the Completed transition leaves only the destination.
    // Never certify it from its length and header when chunk checksums are available.
    let inspection = if matches!(inspection, FsInspection::FinalizedComplete)
        && let Some(dest) = &task.destination
    {
        match storage
            .verify_download_chunks(task.id, dest.clone(), task.bitmap.clone())
            .await
        {
            Ok(verified) if verified.is_complete() => FsInspection::FinalizedComplete,
            Ok(_) => FsInspection::ResetBitmap,
            Err(StorageError::UnsafePath(_)) => FsInspection::UnsafePath,
            Err(StorageError::Io(_)) => FsInspection::KeepBitmap,
            Err(err) => return Err(err),
        }
    } else {
        inspection
    };
    Ok(inspection)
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

enum HeaderCheck {
    Match,
    Mismatch,
    UnsafePath,
    TransientIo(std::io::Error),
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
    if staging_missing && bitmap.is_complete() && (bitmap.total_size() != 0 || confirmed_empty) {
        match (destination, &destination_meta) {
            (Some(dest), Ok(Some(meta))) if meta.len() == bitmap.total_size() => {
                match part_header_crc32 {
                    None => return FsInspection::FinalizedComplete,
                    Some(crc) => match inspect_header(dest, meta, bitmap.total_size(), crc) {
                        HeaderCheck::Match => return FsInspection::FinalizedComplete,
                        HeaderCheck::UnsafePath => return FsInspection::UnsafePath,
                        HeaderCheck::TransientIo(_) => return FsInspection::KeepBitmap,
                        HeaderCheck::Mismatch => {}
                    },
                }
            }
            (Some(_), Err(err))
                if err.kind() != ErrorKind::NotFound && bitmap.completed_bytes() > 0 =>
            {
                return FsInspection::KeepBitmap;
            }
            _ => {}
        }
    }

    if bitmap.completed_bytes() == 0 {
        return FsInspection::NoBitmap;
    }

    match (staging_path, staging_meta) {
        (Some(part), Ok(Some(meta))) => {
            match part_progress_check(part, &meta, bitmap, part_header_crc32) {
                HeaderCheck::Match | HeaderCheck::TransientIo(_) => FsInspection::KeepBitmap,
                HeaderCheck::UnsafePath => FsInspection::UnsafePath,
                HeaderCheck::Mismatch => FsInspection::ResetBitmap,
            }
        }
        (Some(_), Err(err)) if err.kind() != ErrorKind::NotFound => FsInspection::KeepBitmap,
        _ => FsInspection::ResetBitmap,
    }
}

fn part_progress_check(
    part: &Path,
    meta: &Metadata,
    bitmap: &ChunkBitmap,
    expected_crc: Option<u32>,
) -> HeaderCheck {
    let total_size = bitmap.total_size();
    let Some(last) = bitmap.ranges().last() else {
        return HeaderCheck::Mismatch;
    };
    if !meta.is_file() {
        return HeaderCheck::UnsafePath;
    }
    if meta.len() > total_size || meta.len() < last.end {
        return HeaderCheck::Mismatch;
    }
    let header_len = total_size.min(4096) as usize;
    if !bitmap.contains_range(0, header_len as u64) {
        return HeaderCheck::Match;
    }
    let Some(expected_crc) = expected_crc else {
        return HeaderCheck::Mismatch;
    };
    inspect_header(part, meta, total_size, expected_crc)
}

fn inspect_header(path: &Path, meta: &Metadata, total_size: u64, expected_crc: u32) -> HeaderCheck {
    let mut header = [0u8; 4096];
    let header = &mut header[..total_size.min(4096) as usize];
    let (mut file, _fd_meta) = match crate::fs_sec::open_regular_file_verified_io(path, meta) {
        Ok(opened) => opened,
        Err(e) if e.kind() == ErrorKind::NotFound => return HeaderCheck::Mismatch,
        Err(e) if e.kind() == ErrorKind::InvalidInput => return HeaderCheck::UnsafePath,
        Err(e) => return HeaderCheck::TransientIo(e),
    };

    match file.read_exact(header) {
        Ok(()) if compute_part_header_crc32(header) == expected_crc => HeaderCheck::Match,
        Ok(()) => HeaderCheck::Mismatch,
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => HeaderCheck::Mismatch,
        Err(e) => HeaderCheck::TransientIo(e),
    }
}

/// Checks that the staging file matches its recorded ranges and completed header checksum,
/// returning `Ok(false)` when it definitively does not match.
///
/// Transient I/O failures surface as `Err`, not `false`: callers treat `false` as license to
/// discard or overwrite the `.part`, so an unreadable file must never be authorized for
/// replacement on a guess.
pub fn try_validate_part_for_resume(
    part: &Path,
    bitmap: &ChunkBitmap,
    expected_crc: Option<u32>,
) -> std::io::Result<bool> {
    let meta = match symlink_metadata_stable(part) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    match part_progress_check(part, &meta, bitmap, expected_crc) {
        HeaderCheck::Match => Ok(true),
        HeaderCheck::Mismatch => Ok(false),
        HeaderCheck::TransientIo(e) => Err(e),
        HeaderCheck::UnsafePath => Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "unsafe staging file",
        )),
    }
}

/// Checks that the staging file matches its recorded ranges and completed header checksum.
/// Treats any transient I/O failure as non-matching; use [`try_validate_part_for_resume`]
/// when the caller decides whether the `.part` may be replaced.
pub fn validate_part_for_resume(
    part: &Path,
    bitmap: &ChunkBitmap,
    expected_crc: Option<u32>,
) -> bool {
    try_validate_part_for_resume(part, bitmap, expected_crc).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn inspect_download_paths_preserves_bitmap_on_dir_file_and_dest_permission_errors() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("locked_downloads");
        std::fs::create_dir(&dir).expect("mkdir");
        let part = dir.join("file.bin.part");
        std::fs::write(&part, vec![0xAB; 4096]).expect("write part");

        let mut bitmap = ChunkBitmap::new(8192);
        bitmap.mark_range_done(0, 4096);
        let crc = compute_part_header_crc32(&[0xAB; 4096]);

        // 1. Unreadable parent directory (symlink_metadata returns PermissionDenied).
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");
        let can_enforce_dir =
            matches!(symlink_metadata_stable(&part), Err(ref e) if e.kind() != ErrorKind::NotFound);
        let dir_insp = inspect_download_paths(Some(&part), None, &bitmap, Some(crc), false);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 700");
        if can_enforce_dir {
            assert!(matches!(dir_insp, FsInspection::KeepBitmap));
        }

        // 2. Traversable parent dir, unreadable `.part` file (open returns PermissionDenied).
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o000))
            .expect("chmod part 000");
        let can_enforce_file = std::fs::File::open(&part).is_err();
        let file_insp = inspect_download_paths(Some(&part), None, &bitmap, Some(crc), false);
        let resume_ok = validate_part_for_resume(&part, &bitmap, Some(crc));
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o600))
            .expect("chmod part 600");
        if can_enforce_file {
            assert!(matches!(file_insp, FsInspection::KeepBitmap));
            assert!(
                !resume_ok,
                "validate_part_for_resume must still fail closed on unreadable part"
            );
        }

        // 3. Post-rename crash: `.part` missing, completed bitmap, unreadable `destination`.
        std::fs::remove_file(&part).expect("rm part");
        let dest = dir.join("file.bin");
        std::fs::write(&dest, vec![0xAB; 4096]).expect("write dest");
        let mut done_bitmap = ChunkBitmap::new(4096);
        done_bitmap.mark_range_done(0, 4096);
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o000))
            .expect("chmod dest 000");
        let dest_insp =
            inspect_download_paths(Some(&part), Some(&dest), &done_bitmap, Some(crc), false);
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600))
            .expect("chmod dest 600");
        if can_enforce_file {
            assert!(matches!(dest_insp, FsInspection::KeepBitmap));
        }

        // 4. Swapped inode passed into inspect_header returns UnsafePath (not Mismatch).
        let other = dir.join("other.bin");
        std::fs::write(&other, vec![0xAB; 4096]).expect("write other");
        let stale_meta = symlink_metadata_stable(&other).expect("meta other");
        assert!(matches!(
            inspect_header(&dest, &stale_meta, 4096, crc),
            HeaderCheck::UnsafePath
        ));
    }
}
