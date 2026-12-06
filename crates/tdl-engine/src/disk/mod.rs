mod writer;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tdl_core::{SafePath, TransferId, validate_path_segment};

use crate::error::EngineError;

pub use writer::BoundedDiskWriter;

/// Verifies `path` is a regular non-symlink file and opens it for reading.
pub(crate) fn open_regular_file(path: &Path, label: &str) -> Result<File, EngineError> {
    let p_str = path.display().to_string();
    let meta =
        std::fs::symlink_metadata(path).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(EngineError::UnsafePath(format!(
            "{label} '{}' must be a regular non-symlink file",
            path.display()
        )));
    }
    File::open(path).map_err(|e| EngineError::from_io_with_path(&p_str, e))
}

/// Contained staging `.part` and final destination paths inside the same parent directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingPaths {
    pub part_path: SafePath,
    pub final_path: SafePath,
}

/// Resolves safe, containment-checked destination and `.part` staging paths.
///
/// Guarantees the `.part` filename segment stays `<= 255` UTF-8 bytes even when the
/// destination filename is already 251..=255 bytes long, while keeping both files in
/// the same parent directory for atomic rename.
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

    let rel = final_path.relative_path();
    let final_name = rel.file_name().and_then(|s| s.to_str()).ok_or_else(|| {
        EngineError::UnsafePath("destination missing valid UTF-8 filename".into())
    })?;

    let candidate = format!("{final_name}.part");
    let part_name = if candidate.len() <= 255 && validate_path_segment(&candidate).is_ok() {
        candidate
    } else {
        format!(".tdln.{}.part", task_id.as_uuid().simple())
    };

    let part_rel = match rel.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(part_name),
        _ => PathBuf::from(part_name),
    };
    let part_path = SafePath::resolve_contained(final_path.base_dir(), &part_rel)?;

    Ok(StagingPaths {
        part_path,
        final_path,
    })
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

/// Bounded streaming disk reader for upload chunks and MD5 verification without loading whole files into RAM.
#[derive(Debug, Clone, Default)]
pub struct BoundedDiskReader;

impl BoundedDiskReader {
    /// Validates that `path` is a regular non-symlink file and opens it for shared positional reads.
    pub fn open_checked(path: &Path) -> Result<Arc<File>, EngineError> {
        Ok(Arc::new(open_regular_file(path, "upload source")?))
    }

    /// Reads exactly `len` bytes starting at `offset` from an already-opened shared `File` inside
    /// `spawn_blocking`, failing with [`EngineError::Integrity`] if the file ends before that.
    pub async fn read_part_at_file(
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
                    let n = read_file_at(&file, &mut buf[total..], read_offset)
                        .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
                    if n == 0 {
                        break;
                    }
                    total += n;
                }
            }
            #[cfg(all(not(unix), not(windows)))]
            {
                let _ = file;
                let mut f =
                    File::open(&path).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
                f.seek(SeekFrom::Start(offset))
                    .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
                while total < len {
                    let n = f
                        .read(&mut buf[total..])
                        .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
                    if n == 0 {
                        break;
                    }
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
    pub async fn stream_md5_hex(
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
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[tokio::test]
    async fn reading_a_part_of_a_shrunken_source_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("src.bin");
        std::fs::write(&path, vec![0x42u8; 8192]).expect("write");
        let file = BoundedDiskReader::open_checked(&path).expect("open");

        let whole = BoundedDiskReader::read_part_at_file(Arc::clone(&file), path.clone(), 0, 8192)
            .await
            .expect("read whole part");
        assert_eq!(whole.len(), 8192);

        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("reopen")
            .set_len(4096)
            .expect("shrink");
        let err = BoundedDiskReader::read_part_at_file(file, path, 0, 8192)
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
        let file = BoundedDiskReader::open_checked(&path).expect("open");
        std::fs::rename(&path, dir.path().join("old.bin")).expect("rename source");
        std::fs::write(&path, b"replaced").expect("replace original path");
        let checksum = BoundedDiskReader::stream_md5_hex(file, path, 8)
            .await
            .expect("hash source");
        assert_eq!(checksum, format!("{:x}", md5::compute(b"original")));
    }
}
