use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use tar::Archive;
use tdl_core::validate_path_segment;
use tempfile::NamedTempFile;
use zip::ZipArchive;

use super::MAX_BINARY_BYTES;
use crate::CancelToken;
use crate::error::EngineError;

pub(super) fn resolve_and_preflight_executable(
    override_exe: Option<&Path>,
    force: bool,
) -> Result<(PathBuf, PathBuf), EngineError> {
    let raw_exe = match override_exe {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe()?,
    };

    let parent_raw = raw_exe.parent().ok_or_else(|| {
        EngineError::InvalidInput(format!(
            "executable '{}' has no parent directory",
            raw_exe.display()
        ))
    })?;
    let parent_dir = if parent_raw.as_os_str().is_empty() {
        std::env::current_dir()?
    } else {
        std::fs::canonicalize(parent_raw)
            .map_err(|e| EngineError::from_io_with_path(parent_raw.display().to_string(), e))?
    };

    let file_name = raw_exe.file_name().ok_or_else(|| {
        EngineError::InvalidInput(format!(
            "executable '{}' has no file name",
            raw_exe.display()
        ))
    })?;

    let resolved_exe = if raw_exe.exists() {
        std::fs::canonicalize(&raw_exe)
            .map_err(|e| EngineError::from_io_with_path(raw_exe.display().to_string(), e))?
    } else {
        parent_dir.join(file_name)
    };
    if resolved_exe.is_dir() {
        return Err(EngineError::InvalidInput(format!(
            "target executable '{}' is a directory",
            resolved_exe.display()
        )));
    }

    let exe_str = resolved_exe.to_string_lossy();
    if !force && (exe_str.contains("/Cellar/") || exe_str.contains("\\Cellar\\")) {
        return Err(EngineError::PermissionDenied(format!(
            "self-update is disabled for Homebrew-managed installations ('{exe_str}')"
        )));
    }

    let resolved_parent = resolved_exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or(parent_dir);

    probe_dir_writable(&resolved_parent)?;

    Ok((resolved_exe, resolved_parent))
}

fn probe_dir_writable(dir: &Path) -> Result<(), EngineError> {
    let probe = NamedTempFile::new_in(dir)
        .map_err(|e| EngineError::from_io_with_path(dir.display().to_string(), e))?;
    probe
        .close()
        .map_err(|e| EngineError::from_io_with_path(dir.display().to_string(), e))
}

const MAX_TARGZ_DECOMPRESSED_BYTES: u64 = MAX_BINARY_BYTES.saturating_mul(2);

/// Extracts `bin_name` from a `.tar.gz` file into `out_file`, rejecting traversal, symlinks,
/// hardlinks, and oversized payloads or decompression bombs.
pub(super) fn extract_binary_from_targz(
    archive_file: &File,
    bin_name: &str,
    out_file: &mut File,
) -> Result<(), EngineError> {
    extract_binary_from_targz_bounded(
        archive_file,
        bin_name,
        out_file,
        MAX_BINARY_BYTES,
        MAX_TARGZ_DECOMPRESSED_BYTES,
    )
}

fn extract_binary_from_targz_bounded(
    archive_file: &File,
    bin_name: &str,
    out_file: &mut File,
    max_binary_bytes: u64,
    max_stream_bytes: u64,
) -> Result<(), EngineError> {
    let mut cloned = archive_file.try_clone()?;
    cloned.rewind()?;
    let gz = GzDecoder::new(cloned).take(max_stream_bytes.saturating_add(1));
    let mut archive = Archive::new(gz);
    let mut found = false;

    let scan_res: Result<(), EngineError> = (|| {
        let entries = archive
            .entries()
            .map_err(|e| EngineError::Integrity(format!("invalid tar.gz archive: {e}")))?;

        for entry_res in entries {
            let mut entry =
                entry_res.map_err(|e| EngineError::Integrity(format!("corrupt tar entry: {e}")))?;
            let entry_type = entry.header().entry_type();
            if entry_type.is_symlink() || entry_type.is_hard_link() {
                return Err(EngineError::UnsafePath(
                    "update archive contains forbidden symlink or hardlink entry".to_string(),
                ));
            }

            let path = entry
                .path()
                .map_err(|e| EngineError::UnsafePath(format!("invalid tar entry path: {e}")))?;
            let single_name = validate_archive_entry_path(&path)?;

            if !entry_type.is_file() {
                continue;
            }
            if single_name.as_deref() == Some(bin_name) {
                if found {
                    return Err(EngineError::Integrity(format!(
                        "archive contains duplicate '{bin_name}' entries"
                    )));
                }
                copy_bounded(&mut entry, out_file, max_binary_bytes)?;
                found = true;
            }
        }
        Ok(())
    })();

    if archive.into_inner().limit() == 0 {
        return Err(EngineError::Integrity(format!(
            "tar.gz decompressed stream exceeds size limit of {max_stream_bytes} bytes"
        )));
    }
    scan_res?;

    if !found {
        return Err(EngineError::NotFound(format!(
            "binary '{bin_name}' not found in tar.gz archive"
        )));
    }
    Ok(())
}

/// Extracts `bin_name` from a `.zip` file into `out_file`, rejecting traversal, symlinks,
/// and oversized payloads.
pub fn extract_binary_from_zip(
    archive_file: &File,
    bin_name: &str,
    out_file: &mut File,
) -> Result<(), EngineError> {
    let mut cloned = archive_file.try_clone()?;
    cloned.rewind()?;
    let mut archive = ZipArchive::new(cloned)
        .map_err(|e| EngineError::Integrity(format!("invalid zip archive: {e}")))?;
    const MAX_ZIP_ENTRIES: usize = 4096;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(EngineError::Integrity(format!(
            "zip archive entry count {} exceeds limit {MAX_ZIP_ENTRIES}",
            archive.len()
        )));
    }
    let mut found = false;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| EngineError::Integrity(format!("corrupt zip entry: {e}")))?;

        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|m| (m & 0o170_000) == 0o120_000)
        {
            return Err(EngineError::UnsafePath(
                "update zip archive contains forbidden symlink entry".to_string(),
            ));
        }

        let entry_name = entry
            .name()
            .map_err(|e| EngineError::UnsafePath(format!("invalid zip entry name: {e}")))?;
        let single_name = validate_archive_entry_path(Path::new(entry_name.as_ref()))?;
        if entry.is_dir() {
            continue;
        }
        if single_name.as_deref() == Some(bin_name) {
            if found {
                return Err(EngineError::Integrity(format!(
                    "zip archive contains duplicate '{bin_name}' entries"
                )));
            }
            if entry.size() > MAX_BINARY_BYTES {
                return Err(EngineError::Integrity(format!(
                    "zip entry '{bin_name}' declares size {} exceeding limit",
                    entry.size()
                )));
            }
            copy_bounded(&mut entry, out_file, MAX_BINARY_BYTES)?;
            found = true;
        }
    }

    if !found {
        return Err(EngineError::NotFound(format!(
            "binary '{bin_name}' not found in zip archive"
        )));
    }
    Ok(())
}

fn validate_archive_entry_path(path: &Path) -> Result<Option<String>, EngineError> {
    let raw = path.to_string_lossy();
    if raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        return Err(EngineError::UnsafePath(format!(
            "forbidden archive entry path '{raw}'"
        )));
    }

    let mut normal_segments = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    EngineError::UnsafePath(format!("non-UTF-8 archive entry '{raw}'"))
                })?;
                validate_path_segment(s)?;
                normal_segments.push(s.to_string());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(EngineError::UnsafePath(format!(
                    "path traversal in archive entry '{raw}'"
                )));
            }
        }
    }

    if normal_segments.len() == 1 {
        Ok(normal_segments.pop())
    } else {
        Ok(None)
    }
}

fn copy_bounded<R: Read>(
    reader: &mut R,
    out_file: &mut File,
    max_bytes: u64,
) -> Result<(), EngineError> {
    let mut limited = reader.take(max_bytes.saturating_add(1));
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = match limited.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(EngineError::Integrity(format!(
                "extracted binary exceeds size limit of {max_bytes} bytes"
            )));
        }
        out_file.write_all(&buf[..n])?;
    }
    out_file.flush()?;
    Ok(())
}

pub(super) fn swap_executable_atomically(
    staged: NamedTempFile,
    target: &Path,
    parent_dir: &Path,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    // Extraction runs on a blocking thread. Once replacement starts, complete
    // it (including any necessary restore) without another cancellation point.
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    #[cfg(not(windows))]
    {
        staged
            .persist(target)
            .map_err(|e| EngineError::from_io_with_path(target.display().to_string(), e.error))?;
        if let Ok(dir) = File::open(parent_dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        let staged_path = staged.into_temp_path();
        let backup = NamedTempFile::new_in(parent_dir)?;
        let backup_path = backup.into_temp_path();
        let backup_display = backup_path.display().to_string();
        let moved_old = if target.exists() {
            std::fs::rename(target, &backup_path)
                .map_err(|e| EngineError::from_io_with_path(target.display().to_string(), e))?;
            true
        } else {
            false
        };
        if let Err(err) = staged_path.persist(target) {
            if moved_old && let Err(restore_err) = std::fs::rename(&backup_path, target) {
                let _ = backup_path.keep();
                return Err(EngineError::Io(format!(
                    "failed to install executable ({}), failed to restore original from \
                     '{backup_display}': {restore_err}",
                    err.error
                )));
            }
            return Err(EngineError::from_io_with_path(
                target.display().to_string(),
                err.error,
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    #[test]
    fn canceled_update_discards_staging_and_keeps_original_executable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("tdln");
        std::fs::write(&target, b"old").expect("original executable");
        let mut staged = NamedTempFile::new_in(dir.path()).expect("stage update");
        staged.write_all(b"new").expect("write staged executable");
        let path = staged.path().to_owned();
        let cancel = CancelToken::new();
        cancel.cancel();
        let result = swap_executable_atomically(staged, &target, dir.path(), &cancel);
        assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
        assert_eq!(std::fs::read(target).expect("original executable"), b"old");
        assert!(!path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn windows_swap_preserves_preexisting_old_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("tdln.exe");
        let old = dir.path().join("tdln.exe.old");
        std::fs::write(&target, b"current").expect("write target");
        std::fs::write(&old, b"sentinel").expect("write old sentinel");
        let mut staged = NamedTempFile::new_in(dir.path()).expect("staged");
        staged.write_all(b"new").expect("write staged");
        staged.as_file().sync_all().expect("sync staged");

        swap_executable_atomically(staged, &target, dir.path(), &CancelToken::new())
            .expect("swap executable");
        assert_eq!(std::fs::read(&target).expect("read target"), b"new");
        assert_eq!(std::fs::read(&old).expect("read sentinel"), b"sentinel");
    }

    #[test]
    fn targz_rejects_oversized_preceding_dummy_entry_stream_bomb() {
        let mut tar_gz = NamedTempFile::new().expect("tmp targz");
        {
            let enc = GzEncoder::new(tar_gz.as_file_mut(), Compression::fast());
            let mut builder = tar::Builder::new(enc);

            // Preceding non-matching entry (256 KiB of zeros compresses tiny, exceeds 64 KiB cap).
            let dummy = vec![0u8; 256 * 1024];
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(dummy.len() as u64);
            hdr.set_mode(0o644);
            hdr.set_cksum();
            builder
                .append_data(&mut hdr, "padding.bin", dummy.as_slice())
                .expect("append dummy");

            let bin_bytes = b"real-binary";
            let mut bhdr = tar::Header::new_gnu();
            bhdr.set_size(bin_bytes.len() as u64);
            bhdr.set_mode(0o755);
            bhdr.set_cksum();
            builder
                .append_data(&mut bhdr, "tdln", &bin_bytes[..])
                .expect("append tdln");

            let enc = builder.into_inner().expect("finish tar");
            enc.finish().expect("finish gz");
        }

        let mut out = NamedTempFile::new().expect("tmp out");
        let err = extract_binary_from_targz_bounded(
            tar_gz.as_file(),
            "tdln",
            out.as_file_mut(),
            32 * 1024,
            64 * 1024,
        )
        .expect_err("must reject stream exceeding max_stream_bytes");
        assert!(matches!(err, EngineError::Integrity(_)), "got {err:?}");
    }
}
