mod writer;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use tdl_core::{DisplacedFile, SafePath, TransferId, validate_path_segment};

use crate::CancelToken;
use crate::error::EngineError;
use crate::transfer_lock::{ItemLock, ItemLockMode, acquire_item_lock, try_item_lock};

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
/// Prefer a single no-replace rename. In the hard-link fallback, creating
/// the destination publishes the file. Removing the staging name is best effort.
pub(crate) fn move_file_checked(
    staging: &SafePath,
    dst: &Path,
    overwrite: bool,
    on_conflict: impl FnOnce() -> EngineError,
) -> Result<(), EngineError> {
    use std::io::ErrorKind;

    let src = staging.as_path();
    let result = if overwrite {
        std::fs::rename(src, dst)
    } else {
        match rename_noreplace(src, dst) {
            Err(err) if err.kind() == ErrorKind::Unsupported => {
                let expected = std::fs::symlink_metadata(src)?;
                std::fs::hard_link(src, dst).inspect(|()| {
                    if let Err(err) = tdl_storage::unlink_staging_alias(staging, dst, &expected) {
                        tracing::warn!(%err, staging = %src.display(), "published file but could not remove staging name");
                    }
                })
            }
            result => result,
        }
    };
    result.map_err(|err| {
        if !overwrite && err.kind() == ErrorKind::AlreadyExists {
            on_conflict()
        } else {
            EngineError::from_io_with_path(dst.display().to_string(), err)
        }
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn rename_noreplace(src: &Path, dst: &Path) -> std::io::Result<()> {
    rename_noreplace_at(rustix::fs::CWD, src, rustix::fs::CWD, dst)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use tdl_core::rename_noreplace_at;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn rename_noreplace(_src: &Path, _dst: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic no-replace rename is unavailable on this platform",
    ))
}

/// Reserved `--rewrite-ext` destination: the resolved target plus the active-path guard and
/// cross-process destination lock that must stay held until the staged bytes are published.
pub(crate) type RewriteTarget = (SafePath, crate::engine::ActiveDownloadPathsGuard, ItemLock);

/// Only directory sync errors can qualify for a file-only retry.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PublicationError {
    #[error(transparent)]
    Directory(#[from] std::io::Error),
    #[error(transparent)]
    Verification(#[from] EngineError),
}

/// Contained staging `.part` and final destination paths inside the same parent directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingPaths {
    pub part_path: SafePath,
    pub final_path: SafePath,
    pub(crate) reviewed: Option<Arc<crate::services::dl::ReviewedDestination>>,
    pub(crate) temporary: bool,
}

impl StagingPaths {
    fn prepare_staging_dir(&self) -> Result<(), EngineError> {
        // Checked batches have already synced their parents. Never replace
        // a directory that went missing while the file was queued.
        if self.reviewed.is_none() {
            self.part_path.create_parent_dirs_checked()?;
        }
        self.part_path.reverify()?;
        // Only a checked plan requires directory sync before fetching media.
        let Some(path) = self
            .persistent_destination()
            .filter(|_| self.reviewed.is_some())
        else {
            return Ok(());
        };
        tdl_storage::sync_publication(path)
            .map_err(|err| EngineError::from_io_with_path(path.display().to_string(), err))
    }

    fn persistent_destination(&self) -> Option<&Path> {
        // A clone consumes the synced file immediately, then removes it.
        // Only a persistent download needs its name to survive a restart.
        (!self.temporary).then_some(self.final_path.as_path())
    }

    fn sync_published(
        &self,
        saved: Option<(DisplacedFile, File)>,
        expected_len: u64,
    ) -> Result<(), PublicationError> {
        let sync = self
            .persistent_destination()
            .map_or(Ok(()), tdl_storage::sync_publication);
        let Some((previous, published)) = saved else {
            return sync.map_err(Into::into);
        };
        let recovery = previous.path().display();
        sync.map_err(|err| {
            std::io::Error::new(
                err.kind(),
                format!("{err}, check previous destination at '{recovery}'"),
            )
        })?;
        // Keep the old entry until the new name is durable. A writer can
        // still edit the old file or take over the new name during sync.
        let verified = || -> Result<(), EngineError> {
            verify_download_file(&published, self.final_path.as_path(), expected_len)?;
            self.reviewed
                .as_ref()
                .expect("checked overwrite")
                .verify_displaced(&previous)?;
            previous.discard()?;
            Ok(())
        };
        verified().map_err(|mut err| {
            match &mut err {
                EngineError::PlanChanged { changes, .. } => {
                    if let Some(change) = changes
                        .get_mut(0)
                        .and_then(serde_json::Value::as_object_mut)
                    {
                        change.insert("recovery_path".into(), recovery.to_string().into());
                    }
                }
                EngineError::UnsafePath(msg)
                | EngineError::Integrity(msg)
                | EngineError::PermissionDenied(msg)
                | EngineError::Io(msg)
                | EngineError::DiskFull { detail: msg, .. } => {
                    msg.push_str(&format!(", check previous destination at '{recovery}'"));
                }
                _ => {}
            }
            PublicationError::Verification(err)
        })
    }

    pub(crate) fn reverify(&self) -> Result<(), EngineError> {
        self.final_path.reverify()?;
        self.part_path.reverify()?;
        Ok(())
    }

    pub(crate) fn overwrite_disabled(&self) -> EngineError {
        if self.reviewed.is_some() {
            return crate::services::dl::ReviewedDestination::appeared(self.final_path.as_path());
        }
        EngineError::InvalidInput(format!(
            "destination '{}' already exists and overwrite is disabled",
            self.final_path.as_path().display()
        ))
    }
}

fn ensure_regular_staging_file(meta: &std::fs::Metadata, part_p: &Path) -> Result<(), EngineError> {
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(EngineError::UnsafePath(format!(
            "staging path '{}' is not a regular file",
            part_p.display()
        )));
    }
    Ok(())
}

fn verify_download_file(file: &File, path: &Path, expected_len: u64) -> Result<(), EngineError> {
    let name = path.display();

    // Check the name against the synced descriptor before publishing and
    // before retiring the previous destination after directory sync.
    let opened = file.metadata()?;
    let named = std::fs::symlink_metadata(path)?;
    ensure_regular_staging_file(&named, path)?;
    #[cfg(unix)]
    let same = {
        use std::os::unix::fs::MetadataExt as _;
        (opened.dev(), opened.ino()) == (named.dev(), named.ino())
    };
    #[cfg(windows)]
    let same =
        same_file::Handle::from_file(file.try_clone()?)? == same_file::Handle::from_path(path)?;
    #[cfg(any(unix, windows))]
    if !same {
        return Err(EngineError::UnsafePath(format!(
            "download file '{name}' was replaced"
        )));
    }
    if opened.len() != expected_len || named.len() != expected_len {
        return Err(EngineError::Integrity(format!(
            "download file '{name}' changed length (expected {expected_len})"
        )));
    }
    Ok(())
}

pub(crate) fn is_private_staging(id: TransferId, part: &Path) -> bool {
    part.file_name().and_then(|s| s.to_str()) == Some(id.download_part_name().as_str())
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

    let part_name = task_id.download_part_name();
    let part_rel = match final_path.relative_path().parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(part_name),
        _ => PathBuf::from(part_name),
    };
    let part_path = SafePath::resolve_contained(final_path.base_dir(), &part_rel)?;

    Ok(StagingPaths {
        part_path,
        final_path,
        reviewed: None,
        temporary: false,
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

impl DestCollisionKey {
    pub(crate) fn into_path(self) -> PathBuf {
        match self {
            #[cfg(any(target_os = "macos", windows))]
            Self::Folded(path) => path.into(),
            #[cfg(not(any(target_os = "macos", windows)))]
            Self::Exact(path) => path,
        }
    }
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
) -> Result<ItemLock, EngineError> {
    acquire_item_lock(
        &destination_lock_path(final_path),
        ItemLockMode::Exclusive,
        cancel,
    )
    .await
}

pub(crate) fn try_acquire_destination_lock(
    final_path: &Path,
) -> Result<Option<ItemLock>, EngineError> {
    try_item_lock(&destination_lock_path(final_path))
}

fn destination_lock_path(final_path: &Path) -> PathBuf {
    let digest = destination_lock_digest(final_path);
    destination_lock_dir().join(format!(
        ".tdln-{}.lock",
        tdl_protocol::encode_hex_lower(&digest)
    ))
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
mod tests;
