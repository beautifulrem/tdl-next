use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use tdl_core::TransferId;

use crate::error::EngineError;

pub(super) struct PartFileGuard {
    path: PathBuf,
    active: bool,
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub(super) fn open_atomic_json_part(
    output: &Path,
) -> Result<(PathBuf, BufWriter<File>, PartFileGuard), EngineError> {
    let (part_path, file, guard) = open_atomic_json_part_raw(output)?;
    Ok((part_path, BufWriter::new(file), guard))
}

pub(super) fn open_atomic_json_part_raw(
    output: &Path,
) -> Result<(PathBuf, File, PartFileGuard), EngineError> {
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| EngineError::from_io_with_path(parent.display().to_string(), e))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(output)
        && meta.file_type().is_symlink()
    {
        return Err(EngineError::UnsafePath(format!(
            "output path '{}' must not be a symlink",
            output.display()
        )));
    }

    let file_name = output
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| EngineError::UnsafePath("output path missing file name".to_string()))?;
    let suffix = format!(".{}.part", TransferId::new().as_uuid().simple());
    let max_prefix_bytes = 255usize.saturating_sub(1 + suffix.len());
    let bounded_prefix = truncate_utf8_boundary(file_name, max_prefix_bytes);
    let part_name = if bounded_prefix.is_empty() {
        format!(".export{suffix}")
    } else {
        format!(".{bounded_prefix}{suffix}")
    };
    let part_path = match output.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(part_name),
        _ => PathBuf::from(part_name),
    };
    let part_str = part_path.display().to_string();
    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts.mode(0o600);
    }
    let file = open_opts
        .open(&part_path)
        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;

    Ok((
        part_path.clone(),
        file,
        PartFileGuard {
            path: part_path,
            active: true,
        },
    ))
}

fn truncate_utf8_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(super) fn finalize_atomic_json_part(
    mut writer: BufWriter<File>,
    part_path: &Path,
    target_path: &Path,
    guard: &mut PartFileGuard,
) -> Result<(), EngineError> {
    let part_str = part_path.display().to_string();
    writer
        .flush()
        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    let file = writer
        .into_inner()
        .map_err(|e| EngineError::Io(e.to_string()))?;
    finalize_atomic_json_file(file, part_path, target_path, guard)
}

pub(super) fn finalize_atomic_json_file(
    file: File,
    part_path: &Path,
    target_path: &Path,
    guard: &mut PartFileGuard,
) -> Result<(), EngineError> {
    let part_str = part_path.display().to_string();
    file.sync_all()
        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    drop(file);

    std::fs::rename(part_path, target_path)
        .map_err(|e| EngineError::from_io_with_path(target_path.display().to_string(), e))?;
    guard.active = false;
    Ok(())
}
