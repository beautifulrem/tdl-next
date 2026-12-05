use std::fs::File;
use std::path::Path;

use tempfile::{Builder, TempPath};

use crate::error::EngineError;

pub(super) fn open_atomic_json_part(output: &Path) -> Result<(File, TempPath), EngineError> {
    let dir = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !dir.exists() {
        std::fs::create_dir_all(dir)
            .map_err(|e| EngineError::from_io_with_path(dir.display().to_string(), e))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(output)
        && meta.file_type().is_symlink()
    {
        return Err(EngineError::UnsafePath(format!(
            "output path '{}' must not be a symlink",
            output.display()
        )));
    }
    if output.file_name().and_then(|s| s.to_str()).is_none() {
        return Err(EngineError::UnsafePath(
            "output path missing file name".to_string(),
        ));
    }
    let prefix = format!(".export-{}", tdl_core::TransferId::new().as_uuid().simple());
    Builder::new()
        .prefix(&prefix)
        .rand_bytes(0)
        .suffix(".part")
        .tempfile_in(dir)
        .map(|temp| temp.into_parts())
        .map_err(|e| EngineError::from_io_with_path(output.display().to_string(), e))
}

pub(super) fn finalize_atomic_json_file(
    file: File,
    part: TempPath,
    output: &Path,
) -> Result<(), EngineError> {
    file.sync_all()
        .map_err(|e| EngineError::from_io_with_path(part.display().to_string(), e))?;
    drop(file);
    part.persist(output)
        .map_err(|e| EngineError::from_io_with_path(output.display().to_string(), e.error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_export_removes_stage_and_keeps_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join("export.json");
        std::fs::write(&output, b"previous output").expect("old output");
        let (file, part) = open_atomic_json_part(&output).expect("stage export");
        let stage = part.to_path_buf();
        assert!(stage.is_file());
        drop(file);
        drop(part);
        assert!(!stage.exists());
        assert_eq!(
            std::fs::read(&output).expect("existing output"),
            b"previous output"
        );
    }

    #[test]
    fn failed_export_rename_removes_stage() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join("export.json");
        std::fs::create_dir(&output).expect("directory at output path");
        let (file, part) = open_atomic_json_part(&output).expect("stage export");
        let stage = part.to_path_buf();
        finalize_atomic_json_file(file, part, &output).expect_err("cannot replace directory");
        assert!(output.is_dir());
        assert!(!stage.exists());
    }
}
