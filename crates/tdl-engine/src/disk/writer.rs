use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use tdl_core::{ByteRange, ChunkBitmap};
use tdl_storage::compute_part_header_crc32;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use super::{RewriteTarget, StagingPaths};
use crate::config::DiskIoConfig;
use crate::error::EngineError;

enum DiskCmd {
    Write {
        offset: u64,
        data: Bytes,
        _permit: OwnedSemaphorePermit,
        reply: oneshot::Sender<Result<Option<u32>, EngineError>>,
    },
    SetTotalSize {
        total_size: u64,
        reset_header: bool,
        reply: oneshot::Sender<Result<Option<u32>, EngineError>>,
    },
    Finalize {
        overwrite: bool,
        mtime_unix: Option<i32>,
        target: Option<Box<RewriteTarget>>,
        reply: oneshot::Sender<Result<PathBuf, EngineError>>,
    },
}

struct HeaderTracker {
    header_len: usize,
    buf: Vec<u8>,
    bitmap: ChunkBitmap,
    computed_crc: Option<u32>,
}

impl HeaderTracker {
    fn new(total_size: u64) -> Self {
        let header_len = usize::try_from(total_size.min(4096)).unwrap_or(4096);
        Self {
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
            self.bitmap.mark_range_done(0, self.header_len as u64);
            self.computed_crc = Some(compute_part_header_crc32(&self.buf));
        }
    }

    fn seed_ranges_from_existing(
        &mut self,
        file: &mut File,
        part_str: &str,
        ranges: &[ByteRange],
    ) -> Result<(), EngineError> {
        if self.header_len == 0 || ranges.is_empty() {
            return Ok(());
        }
        let header_end = self.header_len as u64;
        for range in ranges {
            let start = range.start;
            let end = range.end.min(header_end);
            if start >= end {
                continue;
            }
            file.seek(SeekFrom::Start(start))
                .map_err(|e| EngineError::from_io_with_path(part_str, e))?;
            file.read_exact(&mut self.buf[start as usize..end as usize])
                .map_err(|e| EngineError::from_io_with_path(part_str, e))?;
            self.bitmap.mark_range_done(start, end - start);
        }
        if self.bitmap.is_complete() {
            self.computed_crc = Some(compute_part_header_crc32(&self.buf));
        }
        Ok(())
    }

    fn observe_write(&mut self, offset: u64, data: &[u8]) -> Option<u32> {
        if self.header_len == 0 || offset >= self.header_len as u64 || data.is_empty() {
            return self.computed_crc;
        }
        let start = offset as usize;
        let copy_len = data.len().min(self.header_len - start);
        self.buf[start..start + copy_len].copy_from_slice(&data[..copy_len]);
        self.bitmap.mark_range_done(offset, copy_len as u64);
        if self.bitmap.is_complete() {
            let crc = compute_part_header_crc32(&self.buf);
            self.computed_crc = Some(crc);
        }
        self.computed_crc
    }

    fn reconfigure_from_file(&mut self, file: &mut File, new_total: u64) -> Option<u32> {
        debug_assert_eq!(
            self.header_len, 0,
            "set_total_size is only used for unknown-size downloads"
        );
        let mut next = Self::new(new_total);
        // Unknown-size download: chunks were written while header_len was 0, so seed from disk.
        next.seed_from_existing(file);
        *self = next;
        self.computed_crc
    }
}

/// Bounded-memory, dedicated-thread `.part` writer with preallocation, header CRC-32 tracking,
/// `fsync`, `mtime`, TOCTOU reverification, and atomic rename.
#[derive(Debug)]
pub struct BoundedDiskWriter {
    tx: mpsc::Sender<DiskCmd>,
    bytes_sem: Arc<Semaphore>,
    max_buffered_bytes: usize,
    join: std::thread::JoinHandle<()>,
}

/// Controls whether [`BoundedDiskWriter`] opens an existing `.part` file for resume or creates
/// a fresh staging file.
#[derive(Debug, Clone)]
pub(crate) enum StagingOpenMode {
    Fresh,
    Resume {
        /// Completed byte ranges intersecting `[0..total_size.min(4096))`.
        header_ranges: Vec<ByteRange>,
        min_len: u64,
    },
}

impl BoundedDiskWriter {
    /// Opens or creates a `.part` staging file on a dedicated blocking thread.
    pub async fn open(
        paths: StagingPaths,
        total_size: u64,
        resume: bool,
        cfg: &DiskIoConfig,
    ) -> Result<Self, EngineError> {
        let mode = if resume {
            let header_end = total_size.min(4096);
            StagingOpenMode::Resume {
                header_ranges: if header_end > 0 {
                    vec![ByteRange {
                        start: 0,
                        end: header_end,
                    }]
                } else {
                    Vec::new()
                },
                min_len: header_end,
            }
        } else {
            StagingOpenMode::Fresh
        };
        Self::open_with_mode(paths, total_size, mode, cfg).await
    }

    /// Opens or creates a `.part` staging file according to `mode`.
    pub(crate) async fn open_with_mode(
        paths: StagingPaths,
        total_size: u64,
        mode: StagingOpenMode,
        cfg: &DiskIoConfig,
    ) -> Result<Self, EngineError> {
        let queue_cap = cfg.write_queue_chunks.max(1);
        let max_buffered_bytes = cfg.max_buffered_bytes.max(524_288);
        for (name, capacity) in [
            ("write_queue_chunks", queue_cap),
            ("max_buffered_bytes", max_buffered_bytes),
        ] {
            if capacity > Semaphore::MAX_PERMITS {
                return Err(EngineError::InvalidInput(format!(
                    "{name} must be <= {}, got {capacity}",
                    Semaphore::MAX_PERMITS
                )));
            }
        }
        let (tx, rx) = mpsc::channel::<DiskCmd>(queue_cap);
        let (init_tx, init_rx) = oneshot::channel::<Result<(), EngineError>>();

        let join = std::thread::Builder::new()
            .name("tdln-disk-writer".to_string())
            .spawn(move || {
                disk_writer_actor(paths, total_size, mode, rx, init_tx);
            })
            .map_err(|e| EngineError::Io(format!("failed to spawn disk writer thread: {e}")))?;

        match init_rx.await {
            Ok(Ok(())) => Ok(Self {
                tx,
                bytes_sem: Arc::new(Semaphore::new(max_buffered_bytes)),
                max_buffered_bytes,
                join,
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

    async fn request<T>(
        &self,
        make_cmd: impl FnOnce(oneshot::Sender<Result<T, EngineError>>) -> DiskCmd,
    ) -> Result<T, EngineError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(make_cmd(reply))
            .await
            .map_err(|_| EngineError::Io("disk writer channel closed".into()))?;
        rx.await
            .map_err(|_| EngineError::Io("disk writer actor dropped reply".into()))?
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

        self.request(|reply| DiskCmd::Write {
            offset,
            data,
            _permit: permit,
            reply,
        })
        .await
    }

    /// Updates file size after discovering total length (unknown-size streaming downloads)
    /// and returns the computed `part_header_crc32`.
    pub(crate) async fn set_total_size(&self, total_size: u64) -> Result<Option<u32>, EngineError> {
        self.request(|reply| DiskCmd::SetTotalSize {
            total_size,
            reset_header: false,
            reply,
        })
        .await
    }

    /// Resizes the `.part` file for a full restart (e.g., refreshed media changed size or payload)
    /// and clears tracked header bytes so stale pre-reset bytes cannot poison the header CRC.
    pub(crate) async fn reset_total_size(&self, total_size: u64) -> Result<(), EngineError> {
        self.request(|reply| DiskCmd::SetTotalSize {
            total_size,
            reset_header: true,
            reply,
        })
        .await?;
        Ok(())
    }

    /// Closes the `.part` file handle without renaming it, once every queued write has been
    /// applied and the dedicated writer thread has exited.
    pub async fn close(self) {
        let Self { tx, join, .. } = self;
        drop(tx);
        let _ = tokio::task::spawn_blocking(move || join.join()).await;
    }

    /// Finalizes the `.part` file (`fsync`, `mtime`, TOCTOU `reverify`, atomic `rename`).
    pub async fn finalize(
        self,
        overwrite: bool,
        mtime_unix: Option<i32>,
    ) -> Result<PathBuf, EngineError> {
        self.finalize_to(overwrite, mtime_unix, None).await
    }

    /// Like [`Self::finalize`], but publishes the staged bytes under a reserved `target`
    /// (`--rewrite-ext`): the destination is re-verified and the rename is atomic, while the
    /// target's reservation guards stay held inside the actor until the rename completes.
    pub(crate) async fn finalize_to(
        self,
        overwrite: bool,
        mtime_unix: Option<i32>,
        target: Option<Box<RewriteTarget>>,
    ) -> Result<PathBuf, EngineError> {
        let Self { tx, join, .. } = self;
        let (reply, rx) = oneshot::channel();
        tx.send(DiskCmd::Finalize {
            overwrite,
            mtime_unix,
            target,
            reply,
        })
        .await
        .map_err(|_| EngineError::Io("disk writer channel closed".into()))?;
        drop(tx);
        let res = rx
            .await
            .map_err(|_| EngineError::Io("disk writer actor dropped finalize reply".into()))?;
        let _ = tokio::task::spawn_blocking(move || join.join()).await;
        res
    }
}

fn disk_writer_actor(
    paths: StagingPaths,
    total_size: u64,
    mode: StagingOpenMode,
    mut rx: mpsc::Receiver<DiskCmd>,
    init_tx: oneshot::Sender<Result<(), EngineError>>,
) {
    let open_res = open_staging_file(&paths, total_size, mode);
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
    let mut expected_len = total_size;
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
                        use std::io::Write as _;
                        file.seek(SeekFrom::Start(offset))
                            .map_err(|e| EngineError::from_io_with_path(&part_display, e))?;
                        file.write_all(&data)
                            .map_err(|e| EngineError::from_io_with_path(&part_display, e))?;
                    }
                    expected_len = expected_len.max(offset.saturating_add(data.len() as u64));
                    Ok(header.observe_write(offset, &data))
                })();
                let _ = reply.send(res);
            }
            DiskCmd::SetTotalSize {
                total_size,
                reset_header,
                reply,
            } => {
                let res = (|| -> Result<Option<u32>, EngineError> {
                    file.set_len(total_size)
                        .map_err(|e| EngineError::from_io_with_path(&part_display, e))?;
                    expected_len = total_size;
                    if reset_header {
                        header = HeaderTracker::new(total_size);
                        Ok(None)
                    } else {
                        Ok(header.reconfigure_from_file(&mut file, total_size))
                    }
                })();
                let _ = reply.send(res);
            }
            DiskCmd::Finalize {
                overwrite,
                mtime_unix,
                target,
                reply,
            } => {
                let mut paths = paths;
                let _guards = target.map(|t| {
                    let (dest, guard, lock) = *t;
                    paths.final_path = dest;
                    (guard, lock)
                });
                let res = finalize_file(file, &paths, expected_len, overwrite, mtime_unix);
                let _ = reply.send(res);
                return;
            }
        }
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

fn create_and_preallocate_staging(
    paths: &StagingPaths,
    part_str: &str,
    total_size: u64,
) -> Result<File, EngineError> {
    let f = paths
        .part_path
        .open_staged_new()
        .map_err(|err| map_core_open_err(part_str, err))?;
    #[cfg(not(windows))]
    let created_meta = f.metadata().ok();
    #[cfg(windows)]
    let created_identity = f
        .try_clone()
        .ok()
        .and_then(|file| same_file::Handle::from_file(file).ok());
    if total_size > 0
        && let Err(e) = f.set_len(total_size)
    {
        drop(f);
        #[cfg(windows)]
        if let Some(expected) = created_identity
            && let Ok(actual) = same_file::Handle::from_path(paths.part_path.as_path())
            && actual == expected
        {
            let _ = paths.part_path.remove_existing_file_checked();
        }
        #[cfg(not(windows))]
        if let Some(meta) = created_meta {
            let _ = paths.part_path.remove_existing_file_if_same(&meta);
        }
        return Err(EngineError::from_io_with_path(part_str, e));
    }
    Ok(f)
}

fn open_staging_file(
    paths: &StagingPaths,
    total_size: u64,
    mode: StagingOpenMode,
) -> Result<(File, HeaderTracker), EngineError> {
    paths.part_path.create_parent_dirs_checked()?;
    paths.part_path.reverify()?;
    let part_p = paths.part_path.as_path();
    let part_str = part_p.display().to_string();

    let mut header = HeaderTracker::new(total_size);
    let file = match mode {
        StagingOpenMode::Resume {
            header_ranges,
            min_len,
        } => match std::fs::symlink_metadata(part_p) {
            Ok(meta) => {
                ensure_regular_staging_file(&meta, part_p)?;
                let (mut f, fd_meta) = tdl_storage::open_regular_file_rw_nofollow(part_p).map_err(
                    |err| match err {
                        tdl_storage::StorageError::UnsafePath(msg) => EngineError::UnsafePath(msg),
                        other => EngineError::from_io_with_path(
                            &part_str,
                            std::io::Error::other(other.to_string()),
                        ),
                    },
                )?;
                let fd_len = fd_meta.len();
                if fd_len < min_len {
                    return Err(EngineError::Integrity(format!(
                        "resume staging file '{part_str}' truncated ({fd_len} < {min_len} bytes)"
                    )));
                }
                if total_size > 0 && fd_len > total_size {
                    return Err(EngineError::Integrity(format!(
                        "resume staging file '{part_str}' exceeds expected size ({fd_len} > {total_size} bytes)"
                    )));
                }
                if total_size > 0 && fd_len < total_size {
                    f.set_len(total_size)
                        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
                }
                header.seed_ranges_from_existing(&mut f, &part_str, &header_ranges)?;
                f
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(EngineError::Integrity(format!(
                    "resume staging file '{part_str}' disappeared before open"
                )));
            }
            Err(e) => return Err(EngineError::from_io_with_path(&part_str, e)),
        },
        StagingOpenMode::Fresh => {
            paths
                .part_path
                .remove_existing_file_checked()
                .map_err(|err| map_core_open_err(&part_str, err))?;
            create_and_preallocate_staging(paths, &part_str, total_size)?
        }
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
    file: File,
    paths: &StagingPaths,
    expected_len: u64,
    overwrite: bool,
    mtime_unix: Option<i32>,
) -> Result<PathBuf, EngineError> {
    let part_p = paths.part_path.as_path();
    let final_p = paths.final_path.as_path();
    let part_str = part_p.display().to_string();

    if let Some(ts) = mtime_unix
        && ts >= 0
    {
        let mtime = UNIX_EPOCH + Duration::from_secs(ts as u64);
        file.set_modified(mtime)
            .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    }
    file.sync_all()
        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    paths.final_path.create_parent_dirs_checked()?;
    paths.final_path.reverify()?;
    paths.part_path.reverify()?;

    // The name we publish must still refer to the file we synced, including after
    // extension detection. Check identity while the original descriptor is live.
    let opened = file.metadata()?;
    let named = std::fs::symlink_metadata(part_p)?;
    ensure_regular_staging_file(&named, part_p)?;
    #[cfg(unix)]
    let same = {
        use std::os::unix::fs::MetadataExt as _;
        (opened.dev(), opened.ino()) == (named.dev(), named.ino())
    };
    #[cfg(windows)]
    let same =
        same_file::Handle::from_file(file.try_clone()?)? == same_file::Handle::from_path(part_p)?;
    #[cfg(any(unix, windows))]
    if !same {
        return Err(EngineError::UnsafePath(format!(
            "staging file '{part_str}' was replaced"
        )));
    }
    if opened.len() != expected_len || named.len() != expected_len {
        return Err(EngineError::Integrity(format!(
            "staging file '{part_str}' changed length before publication (expected {expected_len})"
        )));
    }
    drop(file);

    crate::disk::move_file_checked(part_p, final_p, overwrite, || {
        format!(
            "destination '{}' already exists and overwrite is disabled",
            final_p.display()
        )
    })?;

    if let Some(parent) = final_p.parent()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }

    Ok(final_p.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::resolve_download_paths;
    use tdl_core::TransferId;

    #[tokio::test]
    async fn oversized_disk_capacities_are_rejected_before_staging() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths =
            resolve_download_paths(dir.path(), Path::new("out.bin"), TransferId::new(), false)
                .expect("paths");
        for (name, cfg) in [
            (
                "write_queue_chunks",
                DiskIoConfig {
                    write_queue_chunks: Semaphore::MAX_PERMITS + 1,
                    ..DiskIoConfig::default()
                },
            ),
            (
                "max_buffered_bytes",
                DiskIoConfig {
                    max_buffered_bytes: Semaphore::MAX_PERMITS + 1,
                    ..DiskIoConfig::default()
                },
            ),
        ] {
            let err = BoundedDiskWriter::open(paths.clone(), 8192, false, &cfg)
                .await
                .expect_err("oversized capacity");
            assert!(matches!(err, EngineError::InvalidInput(message) if message.contains(name)));
            assert!(!paths.part_path.as_path().exists());
        }
    }

    #[tokio::test]
    async fn finalize_refuses_a_truncated_staging_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths =
            resolve_download_paths(dir.path(), Path::new("out.bin"), TransferId::new(), false)
                .expect("paths");
        let writer = BoundedDiskWriter::open(paths.clone(), 4096, false, &DiskIoConfig::default())
            .await
            .expect("open");
        writer
            .write_chunk(0, Bytes::from(vec![7; 4096]))
            .await
            .expect("write");
        std::fs::write(paths.part_path.as_path(), b"short").expect("truncate");
        assert!(matches!(
            writer.finalize(false, None).await,
            Err(EngineError::Integrity(_))
        ));
        assert!(!paths.final_path.as_path().exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn finalize_refuses_a_replaced_staging_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths =
            resolve_download_paths(dir.path(), Path::new("out.bin"), TransferId::new(), false)
                .expect("paths");
        let writer = BoundedDiskWriter::open(paths.clone(), 4096, false, &DiskIoConfig::default())
            .await
            .expect("open");
        writer
            .write_chunk(0, Bytes::from(vec![7; 4096]))
            .await
            .expect("write");
        let part = paths.part_path.as_path();
        std::fs::rename(part, dir.path().join("moved")).expect("move");
        std::fs::write(part, [4; 4096]).expect("replace");
        assert!(matches!(
            writer.finalize(true, None).await,
            Err(EngineError::UnsafePath(_))
        ));
        assert!(!paths.final_path.as_path().exists());
        assert_eq!(std::fs::read(part).expect("replacement"), [4; 4096]);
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
            .finalize(false, Some(1_700_000_000))
            .await
            .expect("finalize");
        assert!(!paths.part_path.as_path().exists());
        let on_disk = std::fs::read(&final_p).expect("read");
        assert_eq!(&on_disk[..4096], first.as_slice());
        assert_eq!(&on_disk[4096..], second.as_slice());
    }

    #[tokio::test]
    async fn resume_without_completed_header_does_not_seed_preallocated_zero_crc() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = resolve_download_paths(
            dir.path(),
            Path::new("prealloc.bin"),
            TransferId::new(),
            false,
        )
        .expect("resolve");
        let cfg = DiskIoConfig::default();

        // Simulate a preallocated `.part` where chunk 1 completed but chunk 0 (0..4096) did not.
        std::fs::write(paths.part_path.as_path(), vec![0u8; 8192]).expect("seed prealloc");
        let writer = BoundedDiskWriter::open_with_mode(
            paths,
            8192,
            StagingOpenMode::Resume {
                header_ranges: Vec::new(),
                min_len: 8192,
            },
            &cfg,
        )
        .await
        .expect("open resumed");
        let tail_crc = writer
            .write_chunk(4096, Bytes::from(vec![0xAB; 4096]))
            .await
            .expect("write tail");
        assert_eq!(
            tail_crc, None,
            "uncompleted preallocated header must not emit a zero-byte CRC"
        );
        let head = vec![0xCD; 4096];
        let head_crc = writer
            .write_chunk(0, Bytes::from(head.clone()))
            .await
            .expect("write head");
        assert_eq!(head_crc, Some(compute_part_header_crc32(&head)));
        writer.close().await;
    }

    #[tokio::test]
    async fn partial_header_resume_computes_crc_when_remaining_header_bytes_arrive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = resolve_download_paths(
            dir.path(),
            Path::new("precise_partial_header.bin"),
            TransferId::new(),
            false,
        )
        .expect("resolve");
        let cfg = DiskIoConfig::default();

        // Simulate Precise1KiB resume where [0..2048) is already on disk and [2048..4096) is missing.
        let mut disk_part = vec![0u8; 8192];
        disk_part[..2048].fill(0x11);
        std::fs::write(paths.part_path.as_path(), &disk_part).expect("seed partial header");

        let writer = BoundedDiskWriter::open_with_mode(
            paths,
            8192,
            StagingOpenMode::Resume {
                header_ranges: vec![ByteRange {
                    start: 0,
                    end: 2048,
                }],
                min_len: 2048,
            },
            &cfg,
        )
        .await
        .expect("open resumed");

        let tail_crc = writer
            .write_chunk(4096, Bytes::from(vec![0x99; 4096]))
            .await
            .expect("write tail");
        assert_eq!(
            tail_crc, None,
            "partial header must not emit a CRC until [2048..4096) arrives"
        );

        let second_half = vec![0x22; 2048];
        let completed_crc = writer
            .write_chunk(2048, Bytes::from(second_half.clone()))
            .await
            .expect("write second half of header");
        let mut expected_header = vec![0x11; 2048];
        expected_header.extend_from_slice(&second_half);
        assert_eq!(
            completed_crc,
            Some(compute_part_header_crc32(&expected_header))
        );
        writer.close().await;
    }

    #[tokio::test]
    async fn resume_open_fails_closed_when_part_is_missing_truncated_or_oversized() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = resolve_download_paths(
            dir.path(),
            Path::new("missing.bin"),
            TransferId::new(),
            false,
        )
        .expect("resolve");
        let cfg = DiskIoConfig::default();

        // Missing `.part` must fail closed instead of zero-creating a new file.
        let missing_err = BoundedDiskWriter::open_with_mode(
            paths.clone(),
            8192,
            StagingOpenMode::Resume {
                header_ranges: vec![ByteRange {
                    start: 0,
                    end: 4096,
                }],
                min_len: 4096,
            },
            &cfg,
        )
        .await
        .expect_err("missing .part must error on resume");
        assert!(matches!(missing_err, EngineError::Integrity(_)));
        assert!(!paths.part_path.as_path().exists());

        // Truncated `.part` shorter than min_len must also fail closed without zero-extending.
        std::fs::write(paths.part_path.as_path(), vec![0xAA; 1024]).expect("write truncated");
        let trunc_err = BoundedDiskWriter::open_with_mode(
            paths.clone(),
            8192,
            StagingOpenMode::Resume {
                header_ranges: vec![ByteRange {
                    start: 0,
                    end: 4096,
                }],
                min_len: 4096,
            },
            &cfg,
        )
        .await
        .expect_err("truncated .part must error on resume");
        assert!(matches!(trunc_err, EngineError::Integrity(_)));
        assert_eq!(
            std::fs::metadata(paths.part_path.as_path())
                .expect("meta")
                .len(),
            1024
        );

        // Oversized `.part` exceeding total_size must fail closed without silently truncating.
        std::fs::write(paths.part_path.as_path(), vec![0xBB; 12_288]).expect("write oversized");
        let oversized_err = BoundedDiskWriter::open_with_mode(
            paths.clone(),
            8192,
            StagingOpenMode::Resume {
                header_ranges: vec![ByteRange {
                    start: 0,
                    end: 4096,
                }],
                min_len: 4096,
            },
            &cfg,
        )
        .await
        .expect_err("oversized .part must error on resume");
        assert!(matches!(oversized_err, EngineError::Integrity(_)));
        assert_eq!(
            std::fs::metadata(paths.part_path.as_path())
                .expect("meta")
                .len(),
            12_288
        );
    }

    #[tokio::test]
    async fn reset_total_size_propagates_disk_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths =
            resolve_download_paths(dir.path(), Path::new("reset.bin"), TransferId::new(), false)
                .expect("paths");
        let writer = BoundedDiskWriter::open(paths.clone(), 1024, false, &DiskIoConfig::default())
            .await
            .expect("open writer");
        writer.reset_total_size(2048).await.expect("reset size");
        assert_eq!(
            std::fs::metadata(paths.part_path.as_path())
                .expect("metadata")
                .len(),
            2048
        );
        let err = writer
            .reset_total_size(u64::MAX)
            .await
            .expect_err("u64::MAX reset must report the disk error");
        assert!(matches!(
            err,
            EngineError::Io(_) | EngineError::DiskFull { .. }
        ));
        assert_eq!(
            std::fs::metadata(paths.part_path.as_path())
                .expect("metadata after failed reset")
                .len(),
            2048
        );
        writer.close().await;
    }

    #[tokio::test]
    async fn fresh_open_preserves_a_user_file_at_the_legacy_staging_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let legacy = dir.path().join("foo.part");
        std::fs::write(&legacy, b"sentinel").expect("write sentinel");
        let paths = resolve_download_paths(dir.path(), Path::new("foo"), TransferId::new(), false)
            .expect("paths");
        let writer = BoundedDiskWriter::open(paths.clone(), 1024, false, &DiskIoConfig::default())
            .await
            .expect("open writer");
        assert_eq!(std::fs::read(&legacy).expect("read sentinel"), b"sentinel");
        writer.close().await;
    }

    #[tokio::test]
    async fn preallocation_failure_removes_newly_created_staging_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = resolve_download_paths(
            dir.path(),
            Path::new("too_big.bin"),
            TransferId::new(),
            false,
        )
        .expect("paths");
        let err = BoundedDiskWriter::open(paths.clone(), u64::MAX, false, &DiskIoConfig::default())
            .await
            .expect_err("u64::MAX set_len must fail");
        assert!(matches!(
            err,
            EngineError::Io(_) | EngineError::DiskFull { .. }
        ));
        assert!(
            !paths.part_path.as_path().exists(),
            "failed preallocation must not leave an orphaned .part file behind"
        );
    }
}
