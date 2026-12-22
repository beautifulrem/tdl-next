use std::fs::Metadata;
use std::io::{ErrorKind, Read};
use std::path::Path;

use tdl_core::{ChunkBitmap, TransferKind, TransferState, TransferTask};
use tokio_util::sync::CancellationToken;

use crate::error::{StorageError, check_cancel};
use crate::fs_sec::{
    open_regular_file_verified_io, symlink_metadata_stable, sync_recovered_publication,
};
use crate::handle::StorageHandle;
use crate::models::{ReconcileReport, TaskClaimSpec, compute_part_header_crc32};

/// Outcome of publication recovery under the download destination lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadPublication {
    Unfinished,
    Complete,
    FileOnly,
}

#[derive(Clone, Copy)]
pub(crate) enum FsInspection {
    UnsafePath,
    FinalizedComplete,
    SyncPending,
    FileSynced,
    ResetBitmap,
    KeepBitmap,
    NoBitmap,
}

pub(crate) async fn reconcile_storage(
    storage: &StorageHandle,
    now_ms: i64,
    reserved: &std::collections::HashSet<tdl_core::TransferId>,
) -> Result<ReconcileReport, StorageError> {
    // Batched marks carry the `.part` header CRC, which is only read back from SQLite.
    storage.flush().await?;

    let tasks = storage.list_unfinished_tasks(None).await?;
    let mut report = ReconcileReport::default();

    for task in tasks {
        let id = task.id;
        let inspection = if reserved.contains(&id) {
            // Pause an interrupted writer without consuming the approved file.
            FsInspection::KeepBitmap
        } else if task.kind == TransferKind::Download {
            match inspect_download(storage, &task, None).await? {
                FsInspection::SyncPending => FsInspection::KeepBitmap,
                FsInspection::FileSynced => FsInspection::FinalizedComplete,
                result => result,
            }
        } else {
            FsInspection::NoBitmap
        };
        let active = task.state.is_active();
        let needs_update = active
            || !matches!(
                inspection,
                FsInspection::KeepBitmap | FsInspection::NoBitmap
            );
        if needs_update
            && !storage
                .apply_inspection(task, inspection, now_ms, None)
                .await?
        {
            continue;
        }
        match inspection {
            FsInspection::UnsafePath => report.failed_unsafe_paths.push(id),
            FsInspection::FinalizedComplete => report.finalized_completed.push(id),
            remaining => {
                if active {
                    report.paused_interrupted.push(id);
                }
                if matches!(remaining, FsInspection::ResetBitmap) {
                    report.bitmaps_reset.push(id);
                } else if matches!(remaining, FsInspection::KeepBitmap) {
                    report.preserved_for_resume.push(id);
                }
            }
        }
    }
    Ok(report)
}

impl StorageHandle {
    /// Retry publication for one stopped download without resetting progress or
    /// reconciling other tasks that may still have active writers.
    pub async fn finish_published_download(
        &self,
        task: TransferTask,
        now_ms: i64,
        cancel: &CancellationToken,
        explicit_retry: bool,
    ) -> Result<DownloadPublication, StorageError> {
        use DownloadPublication::{Complete, FileOnly, Unfinished};
        let (TransferKind::Download, TransferState::Paused | TransferState::Failed, Some(path)) =
            (task.kind, task.state, &task.destination)
        else {
            return Ok(Unfinished);
        };
        // Inspection can block on a slow flush. It cannot commit a state change,
        // so cancellation can return the saved path without waiting for the disk.
        let inspection = cancel
            .run_until_cancelled(inspect_download(self, &task, Some(cancel)))
            .await
            .ok_or(StorageError::Canceled)??;
        let result = match inspection {
            FsInspection::FinalizedComplete => Complete,
            FsInspection::FileSynced => FileOnly,
            // Automatic recovery leaves real directory errors pending. Only a selected
            // ordinary retry may accept a fully verified, synced file instead.
            FsInspection::SyncPending
                if explicit_retry && !self.checked_download(task.id).await? =>
            {
                self.sync_verified_download(&task, path.clone(), cancel)
                    .await?;
                FileOnly
            }
            FsInspection::SyncPending => {
                return Err(StorageError::Io(
                    "file saved, sync pending. Check the destination filesystem and resume".into(),
                ));
            }
            _ => return Ok(Unfinished),
        };
        if self
            .apply_inspection(task, FsInspection::FinalizedComplete, now_ms, Some(cancel))
            .await?
        {
            Ok(result)
        } else {
            Ok(Unfinished)
        }
    }

    /// Whether a download still requires plan-aware recovery.
    pub async fn checked_download(&self, id: tdl_core::TransferId) -> Result<bool, StorageError> {
        let key = TaskClaimSpec::download_policy_key(id);
        Ok(self.get_app_metadata(&key).await?.as_deref() == Some(TaskClaimSpec::CHECKED_DOWNLOAD))
    }

    async fn apply_inspection(
        &self,
        task: TransferTask,
        inspection: FsInspection,
        now_ms: i64,
        cancel: Option<&CancellationToken>,
    ) -> Result<bool, StorageError> {
        check_cancel(cancel)?;
        let _guards = self.inner.lock_task(task.id).await;
        // Keep filesystem work out of the SQLite writer transaction. A failed
        // unlink does not undo publication or require another download.
        if matches!(inspection, FsInspection::FinalizedComplete) {
            let snapshot = task.clone();
            let storage = self.clone();
            let token = cancel.cloned();
            tokio::task::spawn_blocking(move || {
                if let Err(error) = remove_published_link(&storage, &snapshot, token.as_ref()) {
                    tracing::warn!(id = %snapshot.id, %error, "could not retire published staging link");
                }
            }).await.map_err(|e| StorageError::Io(e.to_string()))?;
        }
        let cancel = cancel.cloned();
        self.run_write(move |conn, cfg| {
            crate::writer::reconcile_task_tx(conn, cfg, task, inspection, now_ms, cancel.as_ref())
        })
        .await
    }
}

async fn inspect_download(
    storage: &StorageHandle,
    task: &TransferTask,
    cancel: Option<&CancellationToken>,
) -> Result<FsInspection, StorageError> {
    check_cancel(cancel)?;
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

    // Ordinary downloads support filesystems without directory sync. A checked
    // transfer must still satisfy the original publication requirement.
    if matches!(inspection, FsInspection::FileSynced) && storage.checked_download(task.id).await? {
        return Ok(FsInspection::SyncPending);
    }
    // A crash between rename and the Completed transition leaves only the destination.
    // Never certify it from its length and header when chunk checksums are available.
    let inspection = if matches!(
        inspection,
        FsInspection::FinalizedComplete | FsInspection::FileSynced
    ) && let Some(dest) = &task.destination
    {
        match storage
            .verify_chunks(task.id, dest.clone(), task.bitmap.clone(), cancel)
            .await
        {
            Ok((verified, _)) if !verified.is_complete() => FsInspection::ResetBitmap,
            Ok((_, covered))
                if covered != task.bitmap.total_size()
                    && storage.checked_download(task.id).await? =>
            {
                FsInspection::KeepBitmap
            }
            Ok(_) => inspection,
            Err(StorageError::UnsafePath(_)) => FsInspection::UnsafePath,
            Err(StorageError::Io(_)) => FsInspection::KeepBitmap,
            Err(err) => return Err(err),
        }
    } else {
        inspection
    };
    Ok(inspection)
}

enum HeaderCheck {
    Match,
    Mismatch,
    UnsafePath,
    TransientIo(std::io::Error),
}

fn sync_failed(dest: &Path, meta: &Metadata, err: std::io::Error) -> FsInspection {
    tracing::warn!(%err, "could not sync published download directory during reconciliation");
    // Automatic recovery only accepts file sync for unavailable directory
    // operations. Real I/O failures require an explicit retry.
    if crate::directory_sync_unavailable(&err)
        && let Ok((file, _)) = open_regular_file_verified_io(dest, meta)
        && file.sync_all().is_ok()
    {
        return FsInspection::FileSynced;
    }
    FsInspection::SyncPending
}

fn same_link(part: &Path, file: &Path, stage: &Metadata, dest: &Metadata) -> bool {
    if part == file || !stage.is_file() || !dest.is_file() {
        return false;
    }
    #[cfg(unix)]
    return crate::fs_sec::same_inode(stage, dest);
    #[cfg(windows)]
    return same_file::is_same_file(part, file).unwrap_or(false);
}

// Accept only the task-private name or its original <filename>.part.
fn staging_names(task: &TransferTask) -> Option<(&Path, &Path)> {
    let part = task.staging_path.as_deref()?;
    let dest = task.destination.as_deref()?;
    let name = part.file_name()?;
    if part.parent() != dest.parent() || name.eq_ignore_ascii_case(dest.file_name()?) {
        return None;
    }
    let legacy =
        part.extension().is_some_and(|ext| ext == "part") && part.file_stem() == dest.file_name();
    (legacy || name == std::ffi::OsStr::new(&task.id.download_part_name())).then_some((part, dest))
}

fn remove_published_link(
    storage: &StorageHandle,
    task: &TransferTask,
    cancel: Option<&CancellationToken>,
) -> Result<(), StorageError> {
    let Some((part, dest)) = staging_names(task) else {
        return Ok(());
    };
    let stage = match symlink_metadata_stable(part) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    let target = symlink_metadata_stable(dest)?;
    if !same_link(part, dest, &stage, &target) {
        return Ok(());
    }
    let unused = storage
        .inner
        .read_pool
        .query_blocking(|conn| crate::queries::staging_available(conn, task, part))?;
    if unused && let (Some(parent), Some(name)) = (part.parent(), part.file_name()) {
        check_cancel(cancel)?;
        let safe = tdl_core::SafePath::resolve_contained(parent, Path::new(name))?;
        if safe.as_path() == part && crate::fs_sec::unlink_staging_alias(&safe, dest, &target)? {
            crate::fs_sec::sync_publication(dest)?;
        }
    }
    Ok(())
}

/// A visible publication candidate for a checked preview. Execution must
/// still verify the recorded bytes and sync the destination under lock.
pub fn published_download_path(task: &TransferTask) -> Option<&Path> {
    let path = task.destination.as_deref()?;
    let dest = symlink_metadata_stable(path).ok()?;
    if !dest.is_file() || dest.len() != task.bitmap.total_size() || !task.bitmap.is_complete() {
        return None;
    }
    if let Some(part) = task.staging_path.as_deref() {
        match symlink_metadata_stable(part) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Ok(stage) if same_link(part, path, &stage, &dest) => {}
            _ => return None,
        }
    }
    Some(path)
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

    // An interrupted no-replace link can leave both names. A separate
    // staging file, even with identical bytes, is still work in progress.
    let published = match (&staging_meta, &destination_meta) {
        (Ok(None), _) => true,
        (Err(err), _) => err.kind() == ErrorKind::NotFound,
        (Ok(Some(part)), Ok(Some(dest))) => staging_path
            .zip(destination)
            .is_some_and(|(stage, file)| same_link(stage, file, part, dest)),
        _ => false,
    };
    if published && bitmap.is_complete() && (bitmap.total_size() != 0 || confirmed_empty) {
        match (destination, &destination_meta) {
            (Some(dest), Ok(Some(meta))) if meta.len() == bitmap.total_size() => {
                let header = part_header_crc32.map_or(HeaderCheck::Match, |crc| {
                    inspect_header(dest, meta, bitmap.total_size(), crc)
                });
                match header {
                    HeaderCheck::Match => {
                        // The writer may have returned the published name before sync finished.
                        return match sync_recovered_publication(dest) {
                            Ok(()) => FsInspection::FinalizedComplete,
                            Err(err) => sync_failed(dest, meta, err),
                        };
                    }
                    HeaderCheck::UnsafePath => return FsInspection::UnsafePath,
                    HeaderCheck::TransientIo(_) => return FsInspection::KeepBitmap,
                    HeaderCheck::Mismatch => {}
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
    fn file_sync_fallback_requires_an_unsupported_operation_and_the_same_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("published");
        std::fs::write(&dest, b"bytes").expect("publish");
        let meta = dest.metadata().expect("metadata");
        let retry = |kind: ErrorKind| sync_failed(&dest, &meta, kind.into());
        assert!(matches!(
            retry(ErrorKind::Unsupported),
            FsInspection::FileSynced
        ));
        assert!(matches!(
            retry(ErrorKind::StorageFull),
            FsInspection::SyncPending
        ));
        std::fs::rename(&dest, dir.path().join("original")).expect("move");
        std::fs::write(&dest, b"other").expect("replace");
        assert!(matches!(
            retry(ErrorKind::PermissionDenied),
            FsInspection::SyncPending
        ));
    }

    #[tokio::test]
    async fn interrupted_hard_link_publication_requires_the_same_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().canonicalize().expect("canonical directory");
        let part = base.join("download.part");
        let dest = base.join("download");
        let mut bitmap = ChunkBitmap::new(3);
        bitmap.mark_range_done(0, 3);
        let crc = compute_part_header_crc32(b"abc");
        let inspect =
            || inspect_download_paths(Some(&part), Some(&dest), &bitmap, Some(crc), false);
        std::fs::write(&part, b"abc").expect("stage");
        std::fs::write(&dest, b"abc").expect("unrelated file");
        assert!(!matches!(inspect(), FsInspection::FinalizedComplete));
        std::fs::remove_file(&dest).expect("clear");
        std::fs::hard_link(&part, &dest).expect("publish");
        assert!(matches!(inspect(), FsInspection::FinalizedComplete));

        let storage = StorageHandle::open_in_dir(&base).await.expect("open");
        let mut task = TransferTask::new(
            tdl_core::Namespace::default(),
            TransferKind::Download,
            3,
            100,
        );
        task.state = TransferState::Paused;
        task.destination = Some(dest.clone());
        task.staging_path = Some(part.clone());
        task.bitmap = bitmap;
        storage.upsert_task(&task).await.expect("save task");
        let report = storage.reconcile_on_startup(120).await.expect("recover");
        assert_eq!(report.finalized_completed, [task.id]);
        assert!(!part.try_exists().expect("stage"));
        assert_eq!(std::fs::read(dest).expect("destination"), b"abc");
        storage.shutdown().await.expect("shutdown");
    }

    #[test]
    fn published_download_can_be_reconciled_after_becoming_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("download.bin");
        std::fs::write(&dest, b"abc").expect("publish");
        let original = dest.metadata().expect("metadata").permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&dest, readonly).expect("read only");
        let mut bitmap = ChunkBitmap::new(3);
        bitmap.mark_range_done(0, 3);
        let crc = compute_part_header_crc32(b"abc");
        let result = inspect_download_paths(None, Some(&dest), &bitmap, Some(crc), false);
        std::fs::set_permissions(dest, original).expect("restore permissions");
        assert!(matches!(result, FsInspection::FinalizedComplete));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn file_only_retry_requires_checksums_for_every_byte() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open_in_dir(dir.path()).await.expect("open");
        let path = dir.path().join("published");
        std::fs::write(&path, b"abcdef").expect("publish");
        let mut task = TransferTask::new(
            tdl_core::Namespace::default(),
            TransferKind::Download,
            6,
            100,
        );
        task.bitmap.mark_range_done(0, 6);
        storage.upsert_task(&task).await.expect("seed");
        let cancel = CancellationToken::new();
        let verify = || storage.sync_verified_download(&task, path.clone(), &cancel);
        // A complete bitmap can still contain unchecked legacy ranges.
        for (offset, bytes) in [(0, b"ab"), (4, b"ef"), (2, b"cd")] {
            assert!(verify().await.is_err());
            storage
                .mark_download_chunk_done(task.id, 6, offset, bytes, None, 110)
                .await
                .expect("mark");
            storage.flush().await.expect("flush");
        }
        verify().await.expect("verified all ranges");
        let stopped = cancel.child_token();
        stopped.cancel();
        assert_eq!(
            storage
                .sync_verified_download(&task, path.clone(), &stopped)
                .await,
            Err(StorageError::Canceled)
        );
        std::fs::write(&path, b"abXXef").expect("corrupt middle");
        assert!(verify().await.is_err());
        storage.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn stale_inspection_cannot_finalize_a_different_destination() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open_in_dir(dir.path()).await.expect("open");
        let mut task = TransferTask::new(
            tdl_core::Namespace::default(),
            TransferKind::Download,
            3,
            100,
        );
        task.state = tdl_core::TransferState::Running;
        task.destination = Some(dir.path().join("old"));
        storage.upsert_task(&task).await.expect("seed");
        storage
            .mark_chunk_done(task.id, 3, 0, 3, None, 110)
            .await
            .expect("mark");
        storage.flush().await.expect("flush");
        std::fs::write(dir.path().join("old"), b"old").expect("old destination");
        let snapshot = storage
            .get_task(task.id)
            .await
            .expect("read")
            .expect("snapshot");
        let result = inspect_download(&storage, &snapshot, None)
            .await
            .expect("inspect");
        assert!(matches!(result, FsInspection::FinalizedComplete));

        // Same millisecond and state, but another operation has replanned the target.
        let new = dir.path().join("new");
        storage
            .update_task_destination(task.id, Some(&new), false, snapshot.updated_at_ms)
            .await
            .expect("replan");
        let applied = storage
            .apply_inspection(snapshot, result, 120, None)
            .await
            .expect("repair");
        assert!(!applied);
        let current = storage
            .get_task(task.id)
            .await
            .expect("read")
            .expect("current");
        assert_eq!(current.state, task.state);
        assert_eq!(current.destination, Some(new));
        storage.shutdown().await.expect("shutdown");
    }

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

        // 4. A searchable directory need not be listable to finish a pending sync.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).expect("chmod 300");
        let cannot_list = std::fs::File::open(&dir).is_err();
        let recovered =
            inspect_download_paths(Some(&part), Some(&dest), &done_bitmap, Some(crc), false);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 700");
        if cannot_list {
            #[cfg(target_os = "macos")]
            assert!(matches!(recovered, FsInspection::FinalizedComplete));
            #[cfg(not(target_os = "macos"))]
            assert!(matches!(recovered, FsInspection::FileSynced));
        }
        assert!(matches!(
            inspect_download_paths(Some(&part), Some(&dest), &done_bitmap, Some(crc), false),
            FsInspection::FinalizedComplete
        ));

        // 5. Swapped inode passed into inspect_header returns UnsafePath (not Mismatch).
        let other = dir.join("other.bin");
        std::fs::write(&other, vec![0xAB; 4096]).expect("write other");
        let stale_meta = symlink_metadata_stable(&other).expect("meta other");
        assert!(matches!(
            inspect_header(&dest, &stale_meta, 4096, crc),
            HeaderCheck::UnsafePath
        ));
    }
}
