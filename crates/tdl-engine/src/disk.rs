use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use tdl_core::{ChunkBitmap, SafePath, TransferId, validate_path_segment};
use tdl_storage::compute_part_header_crc32;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use crate::config::DiskIoConfig;
use crate::error::EngineError;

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
        format!(".tdl.{}.part", task_id.as_uuid().simple())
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

enum DiskCmd {
    Write {
        offset: u64,
        data: Bytes,
        _permit: OwnedSemaphorePermit,
        reply: oneshot::Sender<Result<Option<u32>, EngineError>>,
    },
    SetTotalSize {
        total_size: u64,
        reply: oneshot::Sender<Result<Option<u32>, EngineError>>,
    },
    Flush {
        reply: oneshot::Sender<Result<(), EngineError>>,
    },
    Finalize {
        overwrite: bool,
        mtime_unix: Option<i32>,
        fsync: bool,
        reply: oneshot::Sender<Result<PathBuf, EngineError>>,
    },
}

struct HeaderTracker {
    total_size: u64,
    header_len: usize,
    buf: Vec<u8>,
    bitmap: ChunkBitmap,
    computed_crc: Option<u32>,
}

impl HeaderTracker {
    fn new(total_size: u64) -> Self {
        let header_len = usize::try_from(total_size.min(4096)).unwrap_or(4096);
        Self {
            total_size,
            header_len,
            buf: vec![0u8; header_len],
            bitmap: ChunkBitmap::new(header_len as u64),
            computed_crc: None,
        }
    }

    fn seed_from_existing(&mut self, file: &mut File) {
        if self.header_len == 0 {
            return;
        }
        let Ok(meta) = file.metadata() else {
            return;
        };
        if meta.len() < self.header_len as u64 {
            return;
        }
        if file.seek(SeekFrom::Start(0)).is_ok()
            && file.read_exact(&mut self.buf[..self.header_len]).is_ok()
        {
            let _ = self.bitmap.mark_range_done(0, self.header_len as u64);
            self.computed_crc = Some(compute_part_header_crc32(&self.buf));
        }
    }

    fn observe_write(&mut self, offset: u64, data: &[u8]) -> Option<u32> {
        if self.header_len == 0 || offset >= self.header_len as u64 || data.is_empty() {
            return self.computed_crc;
        }
        let start = offset as usize;
        let copy_len = data.len().min(self.header_len - start);
        self.buf[start..start + copy_len].copy_from_slice(&data[..copy_len]);
        let _ = self.bitmap.mark_range_done(offset, copy_len as u64);
        if self.bitmap.is_complete() {
            let crc = compute_part_header_crc32(&self.buf);
            self.computed_crc = Some(crc);
        }
        self.computed_crc
    }

    fn reconfigure_from_file(&mut self, file: &mut File, new_total: u64) -> Option<u32> {
        if new_total == self.total_size && self.computed_crc.is_some() {
            return self.computed_crc;
        }
        let mut next = Self::new(new_total);
        if self.total_size == 0 {
            // Unknown-size download: chunks were written while header_len was 0, so seed from disk.
            next.seed_from_existing(file);
        } else {
            // Known-size resize: preserve only actually-written header bytes/ranges so
            // zero-extended preallocation is never mistaken for completed header bytes.
            let copy_len = self.header_len.min(next.header_len);
            if copy_len > 0 {
                next.buf[..copy_len].copy_from_slice(&self.buf[..copy_len]);
                for range in self.bitmap.ranges() {
                    let clamped_end = range.end.min(next.header_len as u64);
                    if range.start < clamped_end {
                        let _ = next
                            .bitmap
                            .mark_range_done(range.start, clamped_end - range.start);
                    }
                }
                if next.bitmap.is_complete() {
                    next.computed_crc = Some(compute_part_header_crc32(&next.buf));
                }
            }
        }
        *self = next;
        self.computed_crc
    }
}

/// Bounded-memory, dedicated-thread `.part` writer with preallocation, header CRC-32 tracking,
/// `fsync`, `mtime`, TOCTOU reverification, and atomic rename.
#[derive(Debug)]
pub struct BoundedDiskWriter {
    paths: StagingPaths,
    tx: mpsc::Sender<DiskCmd>,
    bytes_sem: Arc<Semaphore>,
    max_buffered_bytes: usize,
    join: Option<std::thread::JoinHandle<()>>,
}

impl BoundedDiskWriter {
    /// Opens or creates a `.part` staging file on a dedicated blocking thread.
    pub async fn open(
        paths: StagingPaths,
        total_size: u64,
        resume: bool,
        cfg: &DiskIoConfig,
    ) -> Result<Self, EngineError> {
        let queue_cap = cfg.write_queue_chunks.max(1);
        let max_buffered_bytes = cfg.max_buffered_bytes.max(524_288);
        let (tx, rx) = mpsc::channel::<DiskCmd>(queue_cap);
        let (init_tx, init_rx) = oneshot::channel::<Result<(), EngineError>>();
        let preallocate = cfg.preallocate_part;
        let paths_clone = paths.clone();

        let join = std::thread::Builder::new()
            .name("tdl-disk-writer".to_string())
            .spawn(move || {
                disk_writer_actor(paths_clone, total_size, resume, preallocate, rx, init_tx);
            })
            .map_err(|e| EngineError::Io(format!("failed to spawn disk writer thread: {e}")))?;

        match init_rx.await {
            Ok(Ok(())) => Ok(Self {
                paths,
                tx,
                bytes_sem: Arc::new(Semaphore::new(max_buffered_bytes)),
                max_buffered_bytes,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                Err(EngineError::Io(
                    "disk writer terminated during startup".into(),
                ))
            }
        }
    }

    /// Returns the staging `.part` path.
    pub fn part_path(&self) -> &SafePath {
        &self.paths.part_path
    }

    /// Returns the final destination path.
    pub fn final_path(&self) -> &SafePath {
        &self.paths.final_path
    }

    /// Writes `data` at `offset` in the `.part` file, applying byte-bounded backpressure.
    ///
    /// Returns `Some(crc32)` once `[0, 4096.min(total_size))` has been fully written.
    pub async fn write_chunk(&self, offset: u64, data: Bytes) -> Result<Option<u32>, EngineError> {
        let permit_cost =
            u32::try_from(data.len().clamp(1, self.max_buffered_bytes)).unwrap_or(u32::MAX);
        let permit = Arc::clone(&self.bytes_sem)
            .acquire_many_owned(permit_cost)
            .await
            .map_err(|_| EngineError::Io("disk writer semaphore closed".into()))?;

        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DiskCmd::Write {
                offset,
                data,
                _permit: permit,
                reply,
            })
            .await
            .map_err(|_| EngineError::Io("disk writer channel closed".into()))?;
        rx.await
            .map_err(|_| EngineError::Io("disk writer actor dropped reply".into()))?
    }

    /// Updates file size after discovering total length (unknown-size streaming downloads)
    /// and returns the computed `part_header_crc32`.
    pub async fn set_total_size(&self, total_size: u64) -> Result<Option<u32>, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DiskCmd::SetTotalSize { total_size, reply })
            .await
            .map_err(|_| EngineError::Io("disk writer channel closed".into()))?;
        rx.await
            .map_err(|_| EngineError::Io("disk writer actor dropped reply".into()))?
    }

    /// Flushes OS buffers to disk.
    pub async fn flush(&self) -> Result<(), EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DiskCmd::Flush { reply })
            .await
            .map_err(|_| EngineError::Io("disk writer channel closed".into()))?;
        rx.await
            .map_err(|_| EngineError::Io("disk writer actor dropped reply".into()))?
    }

    /// Finalizes the `.part` file (`fsync`, `mtime`, TOCTOU `reverify`, atomic `rename`).
    pub async fn finalize(
        mut self,
        overwrite: bool,
        mtime_unix: Option<i32>,
        fsync: bool,
    ) -> Result<PathBuf, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DiskCmd::Finalize {
                overwrite,
                mtime_unix,
                fsync,
                reply,
            })
            .await
            .map_err(|_| EngineError::Io("disk writer channel closed".into()))?;
        let res = rx
            .await
            .map_err(|_| EngineError::Io("disk writer actor dropped finalize reply".into()))?;
        if let Some(handle) = self.join.take() {
            let _ = tokio::task::spawn_blocking(move || handle.join()).await;
        }
        res
    }
}

impl Drop for BoundedDiskWriter {
    fn drop(&mut self) {
        // Closing `tx` happens automatically when fields drop; detach or join if needed.
        if let Some(handle) = self.join.take() {
            drop(handle);
        }
    }
}

fn disk_writer_actor(
    paths: StagingPaths,
    total_size: u64,
    resume: bool,
    preallocate: bool,
    mut rx: mpsc::Receiver<DiskCmd>,
    init_tx: oneshot::Sender<Result<(), EngineError>>,
) {
    let open_res = open_staging_file(&paths, total_size, resume, preallocate);
    let (mut file, mut header) = match open_res {
        Ok(pair) => {
            let _ = init_tx.send(Ok(()));
            pair
        }
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let part_display = paths.part_path.as_path().display().to_string();
    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            DiskCmd::Write {
                offset,
                data,
                _permit: _,
                reply,
            } => {
                let res = (|| -> Result<Option<u32>, EngineError> {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::FileExt;
                        file.write_all_at(&data, offset)
                            .map_err(|e| EngineError::from_io_with_path(&part_display, e))?;
                    }
                    #[cfg(not(unix))]
                    {
                        file.seek(SeekFrom::Start(offset))
                            .map_err(|e| EngineError::from_io_with_path(&part_display, e))?;
                        file.write_all(&data)
                            .map_err(|e| EngineError::from_io_with_path(&part_display, e))?;
                    }
                    Ok(header.observe_write(offset, &data))
                })();
                let _ = reply.send(res);
            }
            DiskCmd::SetTotalSize { total_size, reply } => {
                let res = (|| -> Result<Option<u32>, EngineError> {
                    file.set_len(total_size)
                        .map_err(|e| EngineError::from_io_with_path(&part_display, e))?;
                    file.flush()
                        .map_err(|e| EngineError::from_io_with_path(&part_display, e))?;
                    Ok(header.reconfigure_from_file(&mut file, total_size))
                })();
                let _ = reply.send(res);
            }
            DiskCmd::Flush { reply } => {
                let res = file
                    .flush()
                    .map_err(|e| EngineError::from_io_with_path(&part_display, e));
                let _ = reply.send(res);
            }
            DiskCmd::Finalize {
                overwrite,
                mtime_unix,
                fsync,
                reply,
            } => {
                let res = finalize_file(file, &paths, overwrite, mtime_unix, fsync);
                let _ = reply.send(res);
                return;
            }
        }
    }
}

fn open_staging_file(
    paths: &StagingPaths,
    total_size: u64,
    resume: bool,
    preallocate: bool,
) -> Result<(File, HeaderTracker), EngineError> {
    paths.part_path.create_parent_dirs_checked()?;
    paths.part_path.reverify()?;
    let part_p = paths.part_path.as_path();
    let part_str = part_p.display().to_string();

    let mut header = HeaderTracker::new(total_size);
    let file = if resume {
        match std::fs::symlink_metadata(part_p) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(EngineError::UnsafePath(format!(
                        "staging path '{}' is not a regular file",
                        part_p.display()
                    )));
                }
                let mut f = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(part_p)
                    .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
                if preallocate && total_size > 0 && meta.len() != total_size {
                    f.set_len(total_size)
                        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
                }
                header.seed_from_existing(&mut f);
                f
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let f = paths
                    .part_path
                    .open_staged_new()
                    .map_err(|err| map_core_open_err(&part_str, err))?;
                if preallocate && total_size > 0 {
                    f.set_len(total_size)
                        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
                }
                f
            }
            Err(e) => return Err(EngineError::from_io_with_path(&part_str, e)),
        }
    } else {
        match std::fs::symlink_metadata(part_p) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(EngineError::UnsafePath(format!(
                        "staging path '{}' is not a regular file",
                        part_p.display()
                    )));
                }
                std::fs::remove_file(part_p)
                    .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(EngineError::from_io_with_path(&part_str, e)),
        }
        let f = paths
            .part_path
            .open_staged_new()
            .map_err(|err| map_core_open_err(&part_str, err))?;
        if preallocate && total_size > 0 {
            f.set_len(total_size)
                .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
        }
        f
    };

    Ok((file, header))
}

fn map_core_open_err(path: &str, err: tdl_core::CoreError) -> EngineError {
    match err {
        tdl_core::CoreError::Io(msg) => EngineError::Io(format!("{path}: {msg}")),
        other => EngineError::from(other),
    }
}

fn finalize_file(
    mut file: File,
    paths: &StagingPaths,
    overwrite: bool,
    mtime_unix: Option<i32>,
    fsync: bool,
) -> Result<PathBuf, EngineError> {
    let part_p = paths.part_path.as_path();
    let final_p = paths.final_path.as_path();
    let part_str = part_p.display().to_string();
    let final_str = final_p.display().to_string();

    file.flush()
        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    if fsync {
        file.sync_all()
            .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    }
    if let Some(ts) = mtime_unix
        && ts >= 0
    {
        let mtime = UNIX_EPOCH + Duration::from_secs(ts as u64);
        file.set_modified(mtime)
            .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    }
    // Close file descriptor explicitly before rename (mandatory on Windows).
    drop(file);

    paths.part_path.reverify()?;
    paths.final_path.create_parent_dirs_checked()?;
    paths.final_path.reverify()?;

    if !overwrite {
        match std::fs::symlink_metadata(final_p) {
            Ok(_) => {
                return Err(EngineError::InvalidInput(format!(
                    "destination '{}' already exists and overwrite is disabled",
                    final_p.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(EngineError::from_io_with_path(&final_str, e)),
        }
    }

    std::fs::rename(part_p, final_p).map_err(|e| EngineError::from_io_with_path(&final_str, e))?;

    if let Some(parent) = final_p.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }

    Ok(final_p.to_path_buf())
}

/// Bounded streaming disk reader for upload chunks and MD5 verification without loading whole files into RAM.
#[derive(Debug, Clone, Default)]
pub struct BoundedDiskReader;

impl BoundedDiskReader {
    /// Validates that `path` is a regular non-symlink file and opens it for shared positional reads.
    pub fn open_checked(path: &Path) -> Result<Arc<File>, EngineError> {
        let p_str = path.display().to_string();
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(EngineError::UnsafePath(format!(
                "upload source '{}' must be a regular non-symlink file",
                path.display()
            )));
        }
        let file = File::open(path).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
        Ok(Arc::new(file))
    }

    /// Reads `len` bytes starting at `offset` from an already-opened shared `File` inside `spawn_blocking`.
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
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileExt;
                while total < len {
                    let read_offset = offset.checked_add(total as u64).ok_or_else(|| {
                        EngineError::Io(format!(
                            "disk read offset overflow at {p_str}: offset={offset} total={total}"
                        ))
                    })?;
                    let n = file
                        .read_at(&mut buf[total..], read_offset)
                        .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
                    if n == 0 {
                        break;
                    }
                    total += n;
                }
            }
            #[cfg(not(unix))]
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
            buf.truncate(total);
            Ok(buf)
        })
        .await
        .map_err(|e| EngineError::Io(format!("disk read task failed: {e}")))?
    }

    /// Reads `len` bytes starting at `offset` from `path` inside `spawn_blocking`.
    pub async fn read_part_at(
        path: &Path,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, EngineError> {
        let p = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let p_str = p.display().to_string();
            let meta = std::fs::symlink_metadata(&p)
                .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(EngineError::UnsafePath(format!(
                    "upload source '{}' must be a regular non-symlink file",
                    p.display()
                )));
            }
            let file = File::open(&p).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
            let mut buf = vec![0u8; len];
            let mut total = 0usize;
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileExt;
                while total < len {
                    let read_offset = offset.checked_add(total as u64).ok_or_else(|| {
                        EngineError::Io(format!(
                            "disk read offset overflow at {p_str}: offset={offset} total={total}"
                        ))
                    })?;
                    let n = file
                        .read_at(&mut buf[total..], read_offset)
                        .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
                    if n == 0 {
                        break;
                    }
                    total += n;
                }
            }
            #[cfg(not(unix))]
            {
                let mut file = file;
                file.seek(SeekFrom::Start(offset))
                    .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
                while total < len {
                    let n = file
                        .read(&mut buf[total..])
                        .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
                    if n == 0 {
                        break;
                    }
                    total += n;
                }
            }
            buf.truncate(total);
            Ok(buf)
        })
        .await
        .map_err(|e| EngineError::Io(format!("disk read task failed: {e}")))?
    }

    /// Streams `path` in 64 KiB blocks to compute lowercase hex MD5 (for `InputFile` `<= 10 MiB`).
    pub async fn stream_md5_hex(path: &Path) -> Result<String, EngineError> {
        let p = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let p_str = p.display().to_string();
            let mut file = File::open(&p).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
            let mut hasher = md5::Context::new();
            let mut buf = [0u8; 65_536];
            loop {
                let n = file
                    .read(&mut buf)
                    .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
                if n == 0 {
                    break;
                }
                hasher.consume(&buf[..n]);
            }
            let digest = hasher.finalize();
            let mut hex = String::with_capacity(32);
            for b in digest.0 {
                use std::fmt::Write as _;
                let _ = write!(hex, "{b:02x}");
            }
            Ok(hex)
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
    async fn bounded_disk_writer_writes_crc_and_finalizes_atomically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tid = TransferId::new();
        let paths = resolve_download_paths(dir.path(), Path::new("sub/out.bin"), tid, false)
            .expect("resolve");
        let cfg = DiskIoConfig {
            write_queue_chunks: 2,
            max_buffered_bytes: 524_288,
            ..DiskIoConfig::default()
        };
        let writer = BoundedDiskWriter::open(paths.clone(), 8192, false, &cfg)
            .await
            .expect("open writer");
        let first = vec![0x11u8; 4096];
        let second = vec![0x22u8; 4096];
        let crc1 = writer
            .write_chunk(0, Bytes::from(first.clone()))
            .await
            .expect("write 1");
        assert_eq!(crc1, Some(compute_part_header_crc32(&first)));
        let _ = writer
            .write_chunk(4096, Bytes::from(second.clone()))
            .await
            .expect("write 2");
        let final_p = writer
            .finalize(false, Some(1_700_000_000), true)
            .await
            .expect("finalize");
        assert!(!paths.part_path.as_path().exists());
        let on_disk = std::fs::read(&final_p).expect("read");
        assert_eq!(&on_disk[..4096], first.as_slice());
        assert_eq!(&on_disk[4096..], second.as_slice());
    }
}
