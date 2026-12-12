mod writer;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use tdl_core::{SafePath, TransferId, validate_path_segment};

use crate::CancelToken;
use crate::error::EngineError;

pub use writer::BoundedDiskWriter;
pub(crate) use writer::StagingOpenMode;

pub(crate) use tdl_storage::strip_trailing_for_lstat;

/// Verifies `path` is a regular non-symlink file, opens it for reading, and re-verifies the
/// opened descriptor (`is_file` and Unix `(dev, ino)`) to fail closed on symlink swaps.
pub(crate) fn open_regular_file(path: &Path, label: &str) -> Result<File, EngineError> {
    let path = strip_trailing_for_lstat(path);
    tdl_storage::open_regular_file_nofollow(path)
        .map(|(file, _)| file)
        .map_err(|err| match err {
            tdl_storage::StorageError::UnsafePath(msg) => {
                EngineError::UnsafePath(format!("{label}: {msg}"))
            }
            other => other.into(),
        })
}

/// Moves `src` to `dst`, replacing an existing destination only when `overwrite` is `true`.
///
/// When `overwrite` is `false`, uses atomic `hard_link` + `remove_file` so concurrent writers
/// cannot slip between an existence check and `rename(2)` / `MoveFileExW`. If hard links are
/// unavailable, uses an atomic no-replace rename where supported and fails closed elsewhere.
pub(crate) fn move_file_checked(
    src: &Path,
    dst: &Path,
    overwrite: bool,
    exists_msg: impl FnOnce() -> String,
) -> Result<(), EngineError> {
    let dst_str = dst.display().to_string();
    if overwrite {
        return std::fs::rename(src, dst).map_err(|e| EngineError::from_io_with_path(&dst_str, e));
    }

    match std::fs::hard_link(src, dst) {
        Ok(()) => {
            if let Err(e) = std::fs::remove_file(src)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(EngineError::from_io_with_path(src.display().to_string(), e));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(EngineError::InvalidInput(exists_msg()))
        }
        Err(e) if is_hard_link_unsupported(&e) => match rename_noreplace(src, dst) {
            Ok(()) => Ok(()),
            Err(re) if re.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(EngineError::InvalidInput(exists_msg()))
            }
            Err(re) => Err(EngineError::from_io_with_path(&dst_str, re)),
        },
        Err(e) => Err(EngineError::from_io_with_path(&dst_str, e)),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn rename_noreplace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use rustix::fs::{RenameFlags, renameat_with};

    let cwd = File::open(".")?;
    Ok(renameat_with(&cwd, src, &cwd, dst, RenameFlags::NOREPLACE)?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn rename_noreplace(_src: &Path, _dst: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic no-replace rename is unavailable on this platform",
    ))
}

fn is_hard_link_unsupported(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::Unsupported
            | std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::CrossesDevices
    ) {
        return true;
    }
    // On Windows FAT32/exFAT/SMB/WebDAV volumes, CreateHardLinkW returns ERROR_INVALID_FUNCTION (1)
    // or ERROR_NOT_SUPPORTED (50), which std maps to ErrorKind::Uncategorized.
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(1 | 50)) {
        return true;
    }
    false
}

/// Reserved `--rewrite-ext` destination: the resolved target plus the active-path guard and
/// cross-process destination lock that must stay held until the staged bytes are published.
pub(crate) type RewriteTarget = (SafePath, crate::engine::ActiveDownloadPathsGuard, File);

/// Contained staging `.part` and final destination paths inside the same parent directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingPaths {
    pub part_path: SafePath,
    pub final_path: SafePath,
}

/// Resolves safe, containment-checked destination and task-isolated `.part` staging paths.
///
/// Both files stay in the same parent directory for atomic rename. The staging filename is
/// independent of the destination name so it cannot collide with another download's destination
/// or with a pre-existing user file.
pub fn resolve_download_paths(
    base_dir: &Path,
    rel_path: &Path,
    task_id: TransferId,
    create_base: bool,
) -> Result<StagingPaths, EngineError> {
    let final_path = if create_base {
        SafePath::resolve_contained_or_create_base(base_dir, rel_path)?
    } else {
        SafePath::resolve_contained(base_dir, rel_path)?
    };

    let part_name = format!(".tdln.{}.part", task_id.as_uuid().simple());
    let part_rel = match final_path.relative_path().parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(part_name),
        _ => PathBuf::from(part_name),
    };
    let part_path = SafePath::resolve_contained(final_path.base_dir(), &part_rel)?;

    Ok(StagingPaths {
        part_path,
        final_path,
    })
}

/// Resolves download paths while accepting the legacy `<final>.part` staging name for an
/// interrupted task created before task-isolated staging names were introduced.
pub(crate) fn resolve_download_paths_for_resume(
    base_dir: &Path,
    rel_path: &Path,
    task_id: TransferId,
    create_base: bool,
    stored_staging: Option<&Path>,
) -> Result<StagingPaths, EngineError> {
    let mut paths = resolve_download_paths(base_dir, rel_path, task_id, create_base)?;
    let Some(stored_staging) = stored_staging else {
        return Ok(paths);
    };
    let Some(final_name) = paths
        .final_path
        .relative_path()
        .file_name()
        .and_then(|s| s.to_str())
    else {
        return Ok(paths);
    };
    let legacy_name = format!("{final_name}.part");
    if legacy_name.len() > 255 || validate_path_segment(&legacy_name).is_err() {
        return Ok(paths);
    }
    let legacy_rel = match paths.final_path.relative_path().parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(legacy_name),
        _ => PathBuf::from(legacy_name),
    };
    if stored_staging
        .strip_prefix(paths.final_path.base_dir())
        .ok()
        == Some(legacy_rel.as_path())
    {
        paths.part_path = SafePath::resolve_contained(paths.final_path.base_dir(), &legacy_rel)?;
    }
    Ok(paths)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum DestCollisionKey {
    #[cfg(any(target_os = "macos", windows))]
    Folded(String),
    #[cfg(not(any(target_os = "macos", windows)))]
    Exact(PathBuf),
}

pub(crate) fn dest_collision_key(path: &Path) -> DestCollisionKey {
    #[cfg(target_os = "macos")]
    {
        use unicode_normalization::UnicodeNormalization as _;
        DestCollisionKey::Folded(
            path.to_string_lossy()
                .nfd()
                .collect::<String>()
                .to_lowercase(),
        )
    }
    #[cfg(windows)]
    {
        DestCollisionKey::Folded(path.to_string_lossy().to_lowercase())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        DestCollisionKey::Exact(path.to_path_buf())
    }
}

fn destination_lock_digest(path: &Path) -> [u8; 32] {
    match dest_collision_key(path) {
        #[cfg(any(target_os = "macos", windows))]
        DestCollisionKey::Folded(path) => Sha256::digest(path.as_bytes()).into(),
        #[cfg(not(any(target_os = "macos", windows)))]
        DestCollisionKey::Exact(path) => Sha256::digest(path.as_os_str().as_encoded_bytes()).into(),
    }
}

pub(crate) async fn acquire_destination_lock(
    final_path: &Path,
    cancel: &CancelToken,
) -> Result<File, EngineError> {
    let (file, lock_str) = open_destination_lock(final_path)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(EngineError::Canceled),
                    () = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
                }
            }
            Err(err) => {
                return Err(EngineError::from_io_with_path(&lock_str, err.into()));
            }
        }
    }
}

pub(crate) async fn try_acquire_destination_lock(
    final_path: &Path,
) -> Result<Option<File>, EngineError> {
    let (file, lock_str) = open_destination_lock(final_path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(err) => Err(EngineError::from_io_with_path(&lock_str, err.into())),
    }
}

fn open_destination_lock(final_path: &Path) -> Result<(File, String), EngineError> {
    let lock_dir = destination_lock_dir();
    tdl_storage::ensure_secure_dir(&lock_dir)?;
    let digest = destination_lock_digest(final_path);
    let lock_path = lock_dir.join(format!(
        ".tdln-{}.lock",
        tdl_protocol::encode_hex_lower(&digest)
    ));
    let lock_str = lock_path.display().to_string();
    let file = tdl_storage::open_secure_rw(&lock_path).map_err(EngineError::from)?;
    Ok((file, lock_str))
}

fn destination_lock_dir() -> std::path::PathBuf {
    let user = std::env::var_os("USER")
        .or_else(|| std::env::var_os("USERNAME"))
        .unwrap_or_default();
    let scope = tdl_protocol::encode_hex_lower(&Sha256::digest(user.as_encoded_bytes()));
    std::env::temp_dir().join(format!("tdl-next-locks-{}", &scope[..16]))
}

#[cfg(unix)]
fn read_file_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(windows)]
fn read_file_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

/// Reads exactly `len` bytes starting at `offset` from an already-opened shared `File` inside
/// `spawn_blocking`, failing with [`EngineError::Integrity`] if the file ends before that.
pub(crate) async fn read_part_at_file(
    file: Arc<File>,
    path: PathBuf,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, EngineError> {
    tokio::task::spawn_blocking(move || {
        let p_str = path.display().to_string();
        let mut buf = vec![0u8; len];
        let mut total = 0usize;
        #[cfg(any(unix, windows))]
        {
            while total < len {
                let read_offset = offset.checked_add(total as u64).ok_or_else(|| {
                    EngineError::Io(format!(
                        "disk read offset overflow at {p_str}: offset={offset} total={total}"
                    ))
                })?;
                let n = match read_file_at(&file, &mut buf[total..], read_offset) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(EngineError::from_io_with_path(&p_str, e)),
                };
                total += n;
            }
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = file;
            let mut f = File::open(&path).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
            f.seek(SeekFrom::Start(offset))
                .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
            while total < len {
                let n = match f.read(&mut buf[total..]) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(EngineError::from_io_with_path(&p_str, e)),
                };
                total += n;
            }
        }
        // The bitmap marks the full `len` as sent, so a short read must not be uploaded.
        if total < len {
            return Err(EngineError::Integrity(format!(
                "upload source '{p_str}' changed during upload: expected {len} bytes at \
                 offset {offset}, read {total}"
            )));
        }
        Ok(buf)
    })
    .await
    .map_err(|e| EngineError::Io(format!("disk read task failed: {e}")))?
}

/// Hashes the uploaded bytes from the same open file, after positional readers have finished.
pub(crate) async fn stream_md5_hex(
    file: Arc<File>,
    path: PathBuf,
    len: u64,
) -> Result<String, EngineError> {
    tokio::task::spawn_blocking(move || {
        let p_str = path.display().to_string();
        let mut reader = file.as_ref();
        reader
            .seek(SeekFrom::Start(0))
            .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
        let mut hasher = md5::Context::new();
        let read = std::io::copy(&mut reader.take(len), &mut hasher)
            .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
        if read != len {
            return Err(EngineError::Integrity(format!(
                "upload source '{p_str}' changed during upload: expected {len} bytes, read {read}"
            )));
        }
        Ok(format!("{:x}", hasher.finalize()))
    })
    .await
    .map_err(|e| EngineError::Io(format!("md5 stream task failed: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn try_acquire_destination_lock_reports_contention() {
        let path = Path::new("/tmp/tdl-destination-lock-test.bin");
        let first = try_acquire_destination_lock(path)
            .await
            .expect("first lock")
            .expect("uncontended");
        assert!(
            try_acquire_destination_lock(path)
                .await
                .expect("second lock")
                .is_none()
        );
        drop(first);
        assert!(
            try_acquire_destination_lock(path)
                .await
                .expect("retry lock")
                .is_some()
        );
    }

    #[test]
    fn destination_lock_key_matches_in_process_case_folding() {
        let upper = Path::new("/tmp/Photo.jpg");
        let lower = Path::new("/tmp/photo.jpg");
        #[cfg(any(target_os = "macos", windows))]
        assert_eq!(
            destination_lock_digest(upper),
            destination_lock_digest(lower)
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            destination_lock_digest(Path::new("/tmp/café.jpg")),
            destination_lock_digest(Path::new("/tmp/cafe\u{301}.jpg"))
        );
        #[cfg(not(any(target_os = "macos", windows)))]
        assert_ne!(
            destination_lock_digest(upper),
            destination_lock_digest(lower)
        );
    }

    #[test]
    fn destination_lock_directory_is_private_and_per_user() {
        let lock_dir = destination_lock_dir();
        assert_eq!(lock_dir.parent(), Some(std::env::temp_dir().as_path()));
        assert!(
            lock_dir
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("tdl-next-locks-"))
        );
    }

    #[test]
    fn resolve_download_paths_handles_255_byte_filename_and_rejects_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let long_name = "a".repeat(255);
        let tid = TransferId::new();

        let paths = resolve_download_paths(dir.path(), Path::new(&long_name), tid, false)
            .expect("255-byte filename staging path should succeed");
        let part_seg = paths
            .part_path
            .as_path()
            .file_name()
            .and_then(|s| s.to_str())
            .expect("part name");
        assert!(part_seg.len() <= 255);
        assert_eq!(
            paths.part_path.as_path().parent(),
            paths.final_path.as_path().parent()
        );

        let traversal = resolve_download_paths(dir.path(), Path::new("../escape.bin"), tid, false);
        assert!(matches!(traversal, Err(EngineError::UnsafePath(_))));
    }

    #[test]
    fn resolve_download_paths_uses_task_isolated_staging_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = TransferId::new();
        let second = TransferId::new();
        let foo =
            resolve_download_paths(dir.path(), Path::new("foo"), first, false).expect("foo paths");
        let foo_part = resolve_download_paths(dir.path(), Path::new("foo.part"), second, false)
            .expect("foo.part paths");
        let foo_again = resolve_download_paths(dir.path(), Path::new("foo"), second, false)
            .expect("second foo paths");

        assert_eq!(
            foo.part_path.as_path().file_name().and_then(|s| s.to_str()),
            Some(format!(".tdln.{}.part", first.as_uuid().simple()).as_str())
        );
        assert_ne!(foo.part_path, foo_again.part_path);
        assert_ne!(foo.part_path, foo_part.final_path);
        assert_ne!(foo.final_path, foo_part.part_path);
    }

    #[test]
    fn resolve_download_paths_for_resume_accepts_only_the_matching_legacy_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let task_id = TransferId::new();
        let paths =
            resolve_download_paths(dir.path(), Path::new("foo"), task_id, false).expect("paths");
        let base = paths.final_path.base_dir();
        let legacy = base.join("foo.part");
        let resumed = resolve_download_paths_for_resume(
            dir.path(),
            Path::new("foo"),
            task_id,
            false,
            Some(&legacy),
        )
        .expect("legacy resume");
        assert_eq!(resumed.part_path.as_path(), legacy);

        let unrelated = resolve_download_paths_for_resume(
            dir.path(),
            Path::new("foo"),
            task_id,
            false,
            Some(&base.join("other.part")),
        )
        .expect("unrelated staging ignored");
        assert_eq!(unrelated.part_path, paths.part_path);
    }

    #[tokio::test]
    async fn reading_a_part_of_a_shrunken_source_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("src.bin");
        std::fs::write(&path, vec![0x42u8; 8192]).expect("write");
        let file = Arc::new(open_regular_file(&path, "upload source").expect("open"));

        let whole = read_part_at_file(Arc::clone(&file), path.clone(), 0, 8192)
            .await
            .expect("read whole part");
        assert_eq!(whole.len(), 8192);

        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("reopen")
            .set_len(4096)
            .expect("shrink");
        let err = read_part_at_file(file, path, 0, 8192)
            .await
            .expect_err("a part cut short by the shrink must not be returned");
        assert!(
            matches!(err, EngineError::Integrity(ref msg) if msg.contains("changed during upload")),
            "got {err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn upload_checksum_uses_the_open_file_after_path_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("src.bin");
        std::fs::write(&path, b"original").expect("write");
        let file = Arc::new(open_regular_file(&path, "upload source").expect("open"));
        std::fs::rename(&path, dir.path().join("old.bin")).expect("rename source");
        std::fs::write(&path, b"replaced").expect("replace original path");
        let checksum = stream_md5_hex(file, path, 8).await.expect("hash source");
        assert_eq!(checksum, format!("{:x}", md5::compute(b"original")));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn rename_noreplace_is_atomic_under_concurrency() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().expect("tempdir");
        let dst = dir.path().join("dest.bin");
        let successes = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|index| {
                    let src = dir.path().join(format!("src-{index}.bin"));
                    std::fs::write(&src, format!("payload-{index}")).expect("write src");
                    let dst = &dst;
                    let successes = &successes;
                    scope.spawn(move || {
                        if rename_noreplace(&src, dst).is_ok() {
                            successes.fetch_add(1, Ordering::Relaxed);
                        }
                    })
                })
                .collect();
            for handle in handles {
                handle.join().expect("rename thread");
            }
        });
        assert_eq!(successes.load(Ordering::Relaxed), 1);
        assert!(dst.is_file());
        assert_eq!(
            (0..8)
                .filter(|index| dir.path().join(format!("src-{index}.bin")).exists())
                .count(),
            7
        );
    }

    #[tokio::test]
    async fn destination_lock_serializes_processes() {
        use std::time::Duration;

        const CHILD_ENV: &str = "TDLN_DEST_LOCK_TEST_CHILD";
        const PATH_ENV: &str = "TDLN_DEST_LOCK_TEST_PATH";
        const READY_ENV: &str = "TDLN_DEST_LOCK_TEST_READY";
        const GATE_ENV: &str = "TDLN_DEST_LOCK_TEST_GATE";
        if let Ok(path) = std::env::var(PATH_ENV) {
            let path = PathBuf::from(path);
            let ready = PathBuf::from(std::env::var_os(READY_ENV).expect("ready path"));
            let gate = PathBuf::from(std::env::var_os(GATE_ENV).expect("gate path"));
            let cancel = CancelToken::new();
            let _lock = acquire_destination_lock(&path, &cancel)
                .await
                .expect("child lock");
            std::fs::write(ready, b"ready").expect("ready");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !gate.exists() {
                assert!(std::time::Instant::now() < deadline, "gate timeout");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = tmp.path().join("out.bin");
        let ready = tmp.path().join("ready");
        let gate = tmp.path().join("gate");
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "disk::tests::destination_lock_serializes_processes",
            ])
            .env(CHILD_ENV, "1")
            .env(PATH_ENV, &dest)
            .env(READY_ENV, &ready)
            .env(GATE_ENV, &gate)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn lock holder");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(std::time::Instant::now() < deadline, "child lock timeout");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let cancel = CancelToken::new();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                acquire_destination_lock(&dest, &cancel),
            )
            .await
            .is_err(),
            "second process must not acquire an active destination lock"
        );
        std::fs::write(gate, b"go").expect("release lock holder");
        assert!(child.wait().expect("wait lock holder").success());
        let _lock = tokio::time::timeout(
            Duration::from_secs(1),
            acquire_destination_lock(&dest, &cancel),
        )
        .await
        .expect("lock after holder exit")
        .expect("acquire released lock");
    }

    #[test]
    fn move_file_checked_refuses_to_clobber_existing_destination_without_overwrite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("staged.part");
        let dst = dir.path().join("dest.bin");
        std::fs::write(&src, b"new-bytes").expect("write src");
        std::fs::write(&dst, b"existing-bytes").expect("write dst");

        let err = move_file_checked(&src, &dst, false, || "already exists".to_string())
            .expect_err("must reject existing destination when overwrite=false");
        assert!(matches!(err, EngineError::InvalidInput(ref m) if m == "already exists"));
        assert_eq!(std::fs::read(&dst).expect("read dst"), b"existing-bytes");
        assert_eq!(std::fs::read(&src).expect("read src"), b"new-bytes");

        // Moving to an unoccupied destination succeeds atomically and removes src.
        let dst2 = dir.path().join("fresh.bin");
        move_file_checked(&src, &dst2, false, || "unexpected".to_string())
            .expect("non-overwrite move to absent target succeeds");
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst2).expect("read dst2"), b"new-bytes");

        // Moving with overwrite=true replaces existing target.
        move_file_checked(&dst2, &dst, true, || "unexpected".to_string())
            .expect("overwrite move succeeds");
        assert!(!dst2.exists());
        assert_eq!(std::fs::read(&dst).expect("read dst"), b"new-bytes");
    }
}
