use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;

use tempfile::NamedTempFile;

use crate::error::StorageError;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt as _;

/// Trims trailing separators and trailing `/.` components so POSIX `lstat` inspects the
/// symlink entry itself instead of dereferencing through a trailing slash.
pub fn strip_trailing_for_lstat(path: &Path) -> &Path {
    let normalized = path.components().as_path();
    if normalized.as_os_str().is_empty() {
        path
    } else {
        normalized
    }
}

/// Validates that `target` names a concrete regular file path (not empty, root, `.`/`..`,
/// trailing directory syntax like `foo/` or `foo/.`, an existing symlink, or an existing
/// directory/non-regular file).
pub fn validate_file_target_path(target: &Path) -> Result<(), StorageError> {
    if target.file_name().is_none()
        || strip_trailing_for_lstat(target).as_os_str() != target.as_os_str()
    {
        return Err(StorageError::UnsafePath(format!(
            "target path '{}' does not name a regular file",
            target.display()
        )));
    }
    match symlink_metadata_stable(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StorageError::UnsafePath(format!(
                    "refusing symlink at '{}'",
                    target.display()
                )));
            }
            if !meta.is_file() {
                return Err(StorageError::UnsafePath(format!(
                    "target path '{}' exists and is not a regular file",
                    target.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StorageError::Io(format!(
            "failed to inspect '{}': {e}",
            target.display()
        ))),
    }
}

#[cfg(not(windows))]
pub(crate) fn symlink_metadata_stable(path: &Path) -> std::io::Result<std::fs::Metadata> {
    std::fs::symlink_metadata(strip_trailing_for_lstat(path))
}

#[cfg(windows)]
pub(crate) fn symlink_metadata_stable(path: &Path) -> std::io::Result<std::fs::Metadata> {
    let path = strip_trailing_for_lstat(path);
    let mut attempt = 0u32;
    loop {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => return Ok(meta),
            Err(e) if e.kind() == ErrorKind::PermissionDenied && attempt < 25 => {
                // On Windows NTFS, recently unlinked SQLite `-wal`/`-shm` sidecars can briefly
                // sit in `STATUS_DELETE_PENDING` (`PermissionDenied`, os error 5) while an
                // external filter driver (e.g. Windows Defender) releases its scan handle.
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Returns `Ok(true)` if `path` exists and is not a symlink, `Ok(false)` if missing,
/// or `Err(UnsafePath)` if `path` is a symlink.
pub(crate) fn path_exists_non_symlink(path: &Path) -> Result<bool, StorageError> {
    match symlink_metadata_stable(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StorageError::UnsafePath(format!(
                    "refusing symlink at '{}'",
                    path.display()
                )));
            }
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(StorageError::Io(format!(
            "failed to inspect '{}': {e}",
            path.display()
        ))),
    }
}

/// Rejects `path` if `symlink_metadata` reveals it is a symlink.
pub fn reject_symlink_entry(path: &Path) -> Result<(), StorageError> {
    path_exists_non_symlink(path).map(|_| ())
}

/// Ensures `dir` exists as a non-symlink directory with strict `0o700` permissions on Unix.
pub fn ensure_secure_dir(dir: &Path) -> Result<(), StorageError> {
    let dir = strip_trailing_for_lstat(dir);
    reject_symlink_entry(dir)?;
    let io_err = |e: std::io::Error| {
        StorageError::Io(format!("cannot prepare directory '{}': {e}", dir.display()))
    };

    if !dir.exists() {
        #[cfg(unix)]
        {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(dir).map_err(io_err)?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(dir).map_err(io_err)?;
        }
    }

    let meta = symlink_metadata_stable(dir).map_err(io_err)?;
    if meta.file_type().is_symlink() {
        return Err(StorageError::UnsafePath(format!(
            "directory '{}' is a symlink",
            dir.display()
        )));
    }
    if !meta.is_dir() {
        return Err(StorageError::UnsafePath(format!(
            "path '{}' exists and is not a directory",
            dir.display()
        )));
    }

    #[cfg(unix)]
    if dir != Path::new(".") && (meta.permissions().mode() & 0o777) != 0o700 {
        let dir_file = File::open(dir).map_err(io_err)?;
        let fd_meta = dir_file.metadata().map_err(io_err)?;
        if !fd_meta.is_dir() || (meta.dev(), meta.ino()) != (fd_meta.dev(), fd_meta.ino()) {
            return Err(StorageError::UnsafePath(format!(
                "directory '{}' changed during open (possible symlink swap)",
                dir.display()
            )));
        }
        dir_file
            .set_permissions(std::fs::Permissions::from_mode(0o700))
            .map_err(io_err)?;
    }
    Ok(())
}

/// Enforces that `path` (if it exists) is a regular non-symlink file with `0o600` permissions on Unix.
///
/// Must NOT open and close `path` on Unix: callers invoke this on a live SQLite database and its
/// `-wal`/`-shm` sidecars, and POSIX `close(2)` releases every `fcntl(2)` advisory lock held by
/// the current process on the same inode (including SQLite's WAL/SHM locks).
pub(crate) fn enforce_secure_file(path: &Path) -> Result<(), StorageError> {
    match symlink_metadata_stable(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StorageError::UnsafePath(format!(
                    "refusing symlink file '{}'",
                    path.display()
                )));
            }
            if !meta.is_file() {
                return Err(StorageError::UnsafePath(format!(
                    "expected regular file at '{}'",
                    path.display()
                )));
            }
            #[cfg(unix)]
            if (meta.permissions().mode() & 0o777) != 0o600 {
                match std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                    Err(e) => return Err(StorageError::Io(e.to_string())),
                }
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StorageError::Io(e.to_string())),
    }
}

fn check_strict_file_meta(path: &Path, meta: &std::fs::Metadata) -> Result<(), StorageError> {
    if meta.file_type().is_symlink() {
        return Err(StorageError::UnsafePath(format!(
            "refusing symlink file '{}'",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(StorageError::UnsafePath(format!(
            "path '{}' is not a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        let mode = meta.permissions().mode() & 0o777;
        if (mode & 0o077) != 0 {
            return Err(StorageError::InsecurePermissions {
                path: path.display().to_string(),
                detail: format!("mode {mode:04o} exposes group/world access (expected 0600)"),
            });
        }
    }
    Ok(())
}

/// Verifies that an existing file is a non-symlink regular file with no group/other permissions on
/// Unix, returning its `lstat` metadata for post-open identity checks.
pub(crate) fn verify_strict_existing_file_meta(
    path: &Path,
) -> Result<std::fs::Metadata, StorageError> {
    let meta = symlink_metadata_stable(path)?;
    check_strict_file_meta(path, &meta)?;
    Ok(meta)
}

/// Verifies that an existing file is a non-symlink regular file and has no group/other permissions on Unix.
pub(crate) fn verify_strict_existing_file(path: &Path) -> Result<(), StorageError> {
    verify_strict_existing_file_meta(path).map(|_| ())
}

/// Verifies that `db_path` (which must exist) and any existing SQLite sidecars
/// (`-wal`, `-shm`, `-journal`) are non-symlink regular files with no group/other permissions on
/// Unix. Uses `lstat` only (never opens fds) so it is safe on a live SQLite database.
pub fn verify_strict_db_files(db_path: &Path) -> Result<(), StorageError> {
    verify_strict_existing_file(db_path)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sidecar_path(db_path, suffix);
        match symlink_metadata_stable(&sidecar) {
            Ok(meta) => check_strict_file_meta(&sidecar, &meta)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Opens `path` for reading and verifies the opened descriptor is a regular non-symlink file.
pub fn open_regular_file_nofollow(path: &Path) -> Result<(File, std::fs::Metadata), StorageError> {
    let meta = symlink_metadata_stable(path)?;
    ensure_regular_file_meta(path, &meta)?;
    open_regular_file_verified(path, &meta)
}

/// Opens an existing regular non-symlink file for reading and writing, verifying descriptor identity.
pub fn open_regular_file_rw_nofollow(
    path: &Path,
) -> Result<(File, std::fs::Metadata), StorageError> {
    let meta = symlink_metadata_stable(path)?;
    ensure_regular_file_meta(path, &meta)?;
    open_regular_file_with(path, &meta, true).map_err(map_open_regular_file_error)
}

fn ensure_regular_file_meta(path: &Path, meta: &std::fs::Metadata) -> Result<(), StorageError> {
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(StorageError::UnsafePath(format!(
            "path '{}' is not a regular non-symlink file",
            path.display()
        )));
    }
    Ok(())
}

/// Opens `path` for reading and verifies the opened descriptor is a regular file matching
/// `lstat_meta`'s Unix `(dev, ino)` so a concurrent symlink swap fails closed.
pub(crate) fn open_regular_file_verified(
    path: &Path,
    lstat_meta: &std::fs::Metadata,
) -> Result<(File, std::fs::Metadata), StorageError> {
    open_regular_file_verified_io(path, lstat_meta).map_err(map_open_regular_file_error)
}

pub(crate) fn open_regular_file_verified_io(
    path: &Path,
    lstat_meta: &std::fs::Metadata,
) -> std::io::Result<(File, std::fs::Metadata)> {
    open_regular_file_with(path, lstat_meta, false)
}

fn map_open_regular_file_error(err: std::io::Error) -> StorageError {
    if err.kind() == ErrorKind::InvalidInput {
        StorageError::UnsafePath(err.to_string())
    } else {
        err.into()
    }
}

fn open_regular_file_with(
    path: &Path,
    lstat_meta: &std::fs::Metadata,
    write: bool,
) -> std::io::Result<(File, std::fs::Metadata)> {
    #[cfg(windows)]
    let path_handle = match same_file::Handle::from_path(path) {
        Ok(handle) => Some(handle),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    #[cfg(windows)]
    let mut opts = OpenOptions::new();
    #[cfg(windows)]
    opts.read(true).write(write).custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    #[cfg(windows)]
    let file = opts.open(path)?;
    #[cfg(not(windows))]
    let file = if write {
        OpenOptions::new().read(true).write(true).open(path)?
    } else {
        File::open(path)?
    };
    let fd_meta = file.metadata()?;
    if !fd_meta.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("path '{}' is not a regular file", path.display()),
        ));
    }
    #[cfg(unix)]
    if (lstat_meta.dev(), lstat_meta.ino()) != (fd_meta.dev(), fd_meta.ino()) {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "path '{}' changed during open (possible symlink swap)",
                path.display()
            ),
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if fd_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!("path '{}' is a reparse point", path.display()),
            ));
        }
        let expected = match path_handle {
            Some(handle) => handle,
            None => same_file::Handle::from_path(path)?,
        };
        let opened = same_file::Handle::from_file(file.try_clone()?)?;
        if expected != opened {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "path '{}' changed during open (possible file swap)",
                    path.display()
                ),
            ));
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = lstat_meta;
    Ok((file, fd_meta))
}

/// Enforces `0o600` permissions on a SQLite database and its `-wal` / `-shm` / `-journal` sidecars.
pub(crate) fn enforce_db_sidecar_permissions(db_path: &Path) -> Result<(), StorageError> {
    enforce_secure_file(db_path)?;
    enforce_secure_file(&sidecar_path(db_path, "-wal"))?;
    enforce_secure_file(&sidecar_path(db_path, "-shm"))?;
    enforce_secure_file(&sidecar_path(db_path, "-journal"))?;
    Ok(())
}

/// Validates `db_path` and its `-wal` / `-shm` / `-journal` sidecar files name regular non-symlink
/// files before opening SQLite (preventing symlink traversal or blocking on FIFO sidecars,
/// including SQLite's initial `hasHotJournal` probe on fresh connections).
pub(crate) fn validate_db_paths(db_path: &Path) -> Result<(), StorageError> {
    validate_file_target_path(db_path)?;
    validate_file_target_path(&sidecar_path(db_path, "-wal"))?;
    validate_file_target_path(&sidecar_path(db_path, "-shm"))?;
    validate_file_target_path(&sidecar_path(db_path, "-journal"))?;
    Ok(())
}

/// Returns the path with `suffix` appended to the filename (e.g., `"-wal"`, `"-shm"`).
pub(crate) fn sidecar_path(db_path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    std::path::PathBuf::from(os)
}

/// Returns `path.parent()`, normalizing a bare relative filename's empty parent (`""`) to `"."`.
pub(crate) fn parent_dir_or_dot(path: &Path) -> Result<&Path, StorageError> {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => Ok(p),
        Some(_) => Ok(Path::new(".")),
        None => Err(StorageError::UnsafePath(format!(
            "target path '{}' has no parent",
            path.display()
        ))),
    }
}

/// Opens or creates a regular file with `0o600` permissions (never following symlinks on creation).
pub fn open_secure_rw(path: &Path) -> Result<File, StorageError> {
    try_open_secure_rw(path)?.ok_or_else(|| {
        StorageError::UnsafePath(format!("path '{}' changed during open", path.display()))
    })
}

/// As [`open_secure_rw`], but a regular file being retired or replaced during
/// open returns `None`. Callers handling short-lived locks can retry by name.
pub fn try_open_secure_rw(path: &Path) -> Result<Option<File>, StorageError> {
    validate_file_target_path(path)?;
    ensure_secure_dir(parent_dir_or_dot(path)?)?;
    validate_file_target_path(path)?;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    opts.mode(0o600);
    #[cfg(windows)]
    let path_handle = match same_file::Handle::from_path(path) {
        Ok(handle) => Some(handle),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    #[cfg(windows)]
    opts.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(StorageError::UnsafePath(format!(
            "expected regular file at '{}'",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        let path_meta = match symlink_metadata_stable(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        ensure_regular_file_meta(path, &path_meta)?;
        if (path_meta.dev(), path_meta.ino()) != (meta.dev(), meta.ino()) {
            return Ok(None);
        }
        if meta.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(StorageError::UnsafePath(format!(
                "path '{}' is a reparse point",
                path.display()
            )));
        }
        let expected = match path_handle {
            Some(handle) => handle,
            None => match same_file::Handle::from_path(path) {
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                result => result?,
            },
        };
        let opened = same_file::Handle::from_file(file.try_clone()?)?;
        if expected != opened {
            return Ok(None);
        }
    }
    Ok(Some(file))
}

/// Atomically writes `bytes` to `target` with `0o600` file permissions and `0o700` parent directory,
/// `fsync`ing both the temporary file and parent directory (where supported).
pub(crate) fn atomic_write_secure(target: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    atomic_write_secure_inner(target, bytes, false).map(|_| ())
}

/// Like [`atomic_write_secure`], but uses `persist_noclobber` and returns `Ok(false)` if `target`
/// already existed.
pub(crate) fn atomic_write_secure_noclobber(
    target: &Path,
    bytes: &[u8],
) -> Result<bool, StorageError> {
    atomic_write_secure_inner(target, bytes, true)
}

/// Atomically writes `bytes` to a user-chosen output path (such as a backup file) with `0o600`
/// file permissions without modifying parent directory permissions or rejecting ancestor symlinks
/// (such as `/tmp` on macOS). Symlinks at `target` itself are still rejected.
pub(crate) fn atomic_write_user_file(target: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    write_user_file(target, bytes, false).map(drop)
}

/// Like [`atomic_write_user_file`], returning false if another writer owns the name.
pub(crate) fn atomic_write_user_file_noclobber(
    target: &Path,
    bytes: &[u8],
) -> Result<bool, StorageError> {
    write_user_file(target, bytes, true)
}

fn write_user_file(target: &Path, bytes: &[u8], noclobber: bool) -> Result<bool, StorageError> {
    validate_file_target_path(target)?;
    let parent = parent_dir_or_dot(target)?;
    std::fs::create_dir_all(parent).map_err(|e| {
        StorageError::Io(format!(
            "cannot prepare directory '{}': {e}",
            parent.display()
        ))
    })?;
    write_and_persist_atomic(parent, target, bytes, noclobber)
}

fn atomic_write_secure_inner(
    target: &Path,
    bytes: &[u8],
    noclobber: bool,
) -> Result<bool, StorageError> {
    validate_file_target_path(target)?;
    let parent = parent_dir_or_dot(target)?;
    ensure_secure_dir(parent)?;
    write_and_persist_atomic(parent, target, bytes, noclobber)
}

fn write_and_persist_atomic(
    parent: &Path,
    target: &Path,
    bytes: &[u8],
    noclobber: bool,
) -> Result<bool, StorageError> {
    reject_symlink_entry(target)?;

    let mut tmp = NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    if noclobber {
        match tmp.persist_noclobber(target) {
            Ok(_) => {}
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(StorageError::Io(e.error.to_string())),
        }
    } else {
        tmp.persist(target)
            .map_err(|e| StorageError::Io(e.error.to_string()))?;
    }
    sync_dir(parent);
    Ok(true)
}

/// Best-effort directory `fsync` for rename durability.
pub(crate) fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn open_secure_rw_rejects_reparse_points() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.lock");
        let link = dir.path().join("link.lock");
        std::fs::write(&target, b"lock").expect("write target");
        match std::os::windows::fs::symlink_file(&target, &link) {
            Ok(()) => {
                assert!(open_secure_rw(&link).is_err());
                assert!(open_regular_file_nofollow(&link).is_err());
                assert!(open_regular_file_rw_nofollow(&link).is_err());
            }
            Err(err) if err.kind() == ErrorKind::PermissionDenied => return,
            Err(err) => panic!("create symlink: {err}"),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn trailing_slash_and_dot_do_not_bypass_symlink_checks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real_dir = tmp.path().join("real");
        std::fs::create_dir(&real_dir).expect("create real dir");
        let link_dir = tmp.path().join("link");
        symlink(&real_dir, &link_dir).expect("create symlink");

        let with_slash = PathBuf::from(format!("{}/", link_dir.display()));
        let with_dot = link_dir.join(".");
        for candidate in [&link_dir, &with_slash, &with_dot] {
            assert!(
                matches!(
                    reject_symlink_entry(candidate),
                    Err(StorageError::UnsafePath(_))
                ),
                "expected UnsafePath for {}",
                candidate.display()
            );
            assert!(
                matches!(
                    ensure_secure_dir(candidate),
                    Err(StorageError::UnsafePath(_))
                ),
                "expected UnsafePath for ensure_secure_dir({})",
                candidate.display()
            );
        }
    }

    #[test]
    fn open_secure_rw_and_atomic_write_set_0600_and_reject_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let secure_dir = tmp.path().join("vault");
        let lock_file = secure_dir.join("vault.lock");
        let f = open_secure_rw(&lock_file).expect("open_secure_rw");
        assert_eq!(
            f.metadata().expect("meta").permissions().mode() & 0o777,
            0o600
        );

        let user_out = tmp.path().join("backup.bin");
        atomic_write_user_file(&user_out, b"payload").expect("atomic_write_user_file");
        assert_eq!(
            std::fs::metadata(&user_out)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let victim = tmp.path().join("victim");
        std::fs::write(&victim, b"keep").expect("write victim");
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644))
            .expect("chmod victim");
        let sym = secure_dir.join("sym.lock");
        symlink(&victim, &sym).expect("symlink");
        assert!(matches!(
            open_secure_rw(&sym),
            Err(StorageError::UnsafePath(_))
        ));
        assert!(matches!(
            atomic_write_user_file(&sym, b"x"),
            Err(StorageError::UnsafePath(_))
        ));
        assert_eq!(
            std::fs::metadata(&victim)
                .expect("victim meta")
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
    }

    #[test]
    fn open_regular_file_verified_rejects_swapped_inode_and_fchmod_tightens_modes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("secure_dir");
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod 755");
        ensure_secure_dir(&dir).expect("tighten dir");
        assert_eq!(
            std::fs::metadata(&dir)
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        let file_a = dir.join("a.bin");
        let file_b = dir.join("b.bin");
        std::fs::write(&file_a, b"alpha").expect("write a");
        std::fs::write(&file_b, b"beta").expect("write b");
        std::fs::set_permissions(&file_a, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 644");
        enforce_secure_file(&file_a).expect("tighten file");
        assert_eq!(
            std::fs::metadata(&file_a)
                .expect("file meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let meta_a = symlink_metadata_stable(&file_a).expect("meta a");
        assert!(open_regular_file_verified(&file_a, &meta_a).is_ok());
        assert!(matches!(
            open_regular_file_verified(&file_b, &meta_a),
            Err(StorageError::UnsafePath(_))
        ));
    }

    #[test]
    fn atomic_write_user_file_rejects_invalid_targets_before_creating_parents() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing_parent = tmp.path().join("should_not_be_created");
        let existing_dir = tmp.path().join("existing_dir");
        std::fs::create_dir(&existing_dir).expect("mkdir existing_dir");
        let trailing_slash =
            PathBuf::from(format!("{}/", missing_parent.join("out.bin").display()));
        let trailing_dot = missing_parent.join("out.bin").join(".");
        let missing_name = missing_parent.join("..");

        for bad in [
            existing_dir.as_path(),
            trailing_slash.as_path(),
            trailing_dot.as_path(),
            missing_name.as_path(),
            Path::new(""),
            Path::new("/"),
        ] {
            assert!(
                matches!(
                    atomic_write_user_file(bad, b"data"),
                    Err(StorageError::UnsafePath(_))
                ),
                "expected UnsafePath for {}",
                bad.display()
            );
        }
        assert!(
            !missing_parent.exists(),
            "parent directory must not be created when target path is invalid"
        );

        // validate_db_paths rejects directory/non-regular DB or WAL/SHM/journal sidecar entries,
        // and open_writer_connection rejects invalid DB targets before creating parents.
        let db_with_dir_wal = tmp.path().join("app.sqlite");
        std::fs::create_dir(sidecar_path(&db_with_dir_wal, "-wal")).expect("mkdir -wal");
        assert!(matches!(
            validate_db_paths(&db_with_dir_wal),
            Err(StorageError::UnsafePath(_))
        ));
        let db_with_dir_journal = tmp.path().join("journal.sqlite");
        std::fs::create_dir(sidecar_path(&db_with_dir_journal, "-journal"))
            .expect("mkdir -journal");
        assert!(matches!(
            validate_db_paths(&db_with_dir_journal),
            Err(StorageError::UnsafePath(_))
        ));
        let bad_db = PathBuf::from(format!("{}/", missing_parent.join("app.sqlite").display()));
        assert!(matches!(
            crate::migrations::open_writer_connection(&bad_db, 0, None),
            Err(StorageError::UnsafePath(_))
        ));
        assert!(
            !missing_parent.exists(),
            "open_writer_connection must not create parent dir for invalid DB path"
        );
    }

    #[cfg(unix)]
    #[test]
    fn verify_strict_db_files_rejects_permissive_or_symlink_sidecars() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = tmp.path().join("tdln.sqlite");
        std::fs::write(&db, b"db").expect("write db");
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).expect("chmod db");
        assert!(verify_strict_db_files(&db).is_ok());

        let wal = sidecar_path(&db, "-wal");
        std::fs::write(&wal, b"wal").expect("write wal");
        std::fs::set_permissions(&wal, std::fs::Permissions::from_mode(0o644)).expect("chmod wal");
        assert!(matches!(
            verify_strict_db_files(&db),
            Err(StorageError::InsecurePermissions { .. })
        ));
        std::fs::set_permissions(&wal, std::fs::Permissions::from_mode(0o600)).expect("fix wal");
        assert!(verify_strict_db_files(&db).is_ok());

        let journal = sidecar_path(&db, "-journal");
        std::os::unix::fs::symlink(&db, &journal).expect("symlink journal");
        assert!(matches!(
            verify_strict_db_files(&db),
            Err(StorageError::UnsafePath(_))
        ));
    }
}
