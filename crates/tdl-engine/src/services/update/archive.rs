use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use tar::Archive;
use tdl_core::validate_path_segment;
use tempfile::NamedTempFile;
use zip::ZipArchive;

use super::MAX_BINARY_BYTES;
use crate::error::EngineError;

pub(super) fn resolve_and_preflight_executable(
    override_exe: Option<&Path>,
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

    let exe_str = resolved_exe.to_string_lossy();
    if exe_str.contains("/Cellar/") || exe_str.contains("\\Cellar\\") {
        return Err(EngineError::PermissionDenied(format!(
            "self-update is disabled for Homebrew-managed installations ('{exe_str}')"
        )));
    }

    let resolved_parent = resolved_exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or(parent_dir);

    probe_dir_writable(&resolved_parent, file_name)?;

    Ok((resolved_exe, resolved_parent))
}

fn probe_dir_writable(dir: &Path, file_name: &std::ffi::OsStr) -> Result<(), EngineError> {
    let pid = std::process::id();
    let probe_name = format!(".{}.write_probe.{pid}", file_name.to_string_lossy());
    let probe_path = dir.join(probe_name);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    match opts.open(&probe_path) {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe_path);
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(EngineError::from_io_with_path(dir.display().to_string(), e)),
    }
}

/// Extracts `bin_name` from a `.tar.gz` file into `out_file`, rejecting traversal, symlinks,
/// hardlinks, and oversized payloads.
pub fn extract_binary_from_targz(
    archive_file: &File,
    bin_name: &str,
    out_file: &mut File,
) -> Result<(), EngineError> {
    let mut cloned = archive_file.try_clone()?;
    cloned.rewind()?;
    let gz = GzDecoder::new(cloned);
    let mut archive = Archive::new(gz);
    let mut found = false;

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
            copy_bounded(&mut entry, out_file, MAX_BINARY_BYTES)?;
            found = true;
        }
    }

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
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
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
) -> Result<(), EngineError> {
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
        let _ = parent_dir;
        let mut old_os = target.as_os_str().to_os_string();
        old_os.push(".old");
        let old_path = PathBuf::from(old_os);
        let _ = std::fs::remove_file(&old_path);
        let staged_path = staged.into_temp_path();
        if target.exists() {
            std::fs::rename(target, &old_path)
                .map_err(|e| EngineError::from_io_with_path(target.display().to_string(), e))?;
        }
        if let Err(e) = std::fs::rename(&staged_path, target) {
            if old_path.exists() {
                let _ = std::fs::rename(&old_path, target);
            }
            return Err(EngineError::from_io_with_path(
                target.display().to_string(),
                e,
            ));
        }
        let _ = std::fs::remove_file(&old_path);
        Ok(())
    }
}
