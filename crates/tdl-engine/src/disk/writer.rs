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
use crate::CancelToken;
use crate::config::DiskIoConfig;
use crate::error::EngineError;

#[derive(Clone, Copy)]
enum HeaderReport {
    Current,
    Changed,
}

enum DiskCmd {
    Write {
        offset: u64,
        data: Bytes,
        report: HeaderReport,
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
        cancel: Option<CancelToken>,
        reply: oneshot::Sender<Result<PathBuf, EngineError>>,
    },
}

struct HeaderTracker {
    header_len: usize,
    buf: Vec<u8>,
    bitmap: ChunkBitmap,
    computed_crc: Option<u32>,
    crc_only: bool,
}

impl HeaderTracker {
    fn new(total_size: u64) -> Self {
        let header_len = usize::try_from(total_size.min(4096)).unwrap_or(4096);
        Self {
            header_len,
            buf: vec![0u8; header_len],
            bitmap: ChunkBitmap::new(header_len as u64),
            computed_crc: None,
            crc_only: false,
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

    #[cfg(unix)]
    fn seed_verified_crc(&mut self, crc: u32) {
        if self.header_len > 0 {
            self.bitmap.mark_range_done(0, self.header_len as u64);
        }
        self.computed_crc = Some(crc);
        self.crc_only = true;
    }

    fn observe_write(
        &mut self,
        file: &mut File,
        offset: u64,
        data: &[u8],
        report: HeaderReport,
    ) -> std::io::Result<Option<u32>> {
        let previous = self.computed_crc;
        if offset < self.header_len as u64 && !data.is_empty() {
            let start = offset as usize;
            let copy_len = data.len().min(self.header_len - start);
            // A verified resume initially knows only the checksum. A partial
            // rewrite needs the untouched bytes. Normal appends and complete
            // replacements still need no header read.
            if self.crc_only && copy_len < self.header_len {
                file.rewind()?;
                file.read_exact(&mut self.buf)?;
            }
            self.crc_only = false;
            self.buf[start..start + copy_len].copy_from_slice(&data[..copy_len]);
            self.bitmap.mark_range_done(offset, copy_len as u64);
            if self.bitmap.is_complete() {
                self.computed_crc = Some(compute_part_header_crc32(&self.buf));
            }
        }
        Ok(match report {
            HeaderReport::Changed if previous == self.computed_crc => None,
            _ => self.computed_crc,
        })
    }

    fn reconfigure_from_file(
        &mut self,
        file: &mut File,
        part: &str,
        total: u64,
    ) -> Result<Option<u32>, EngineError> {
        debug_assert_eq!(
            self.header_len, 0,
            "only unknown-size downloads need a final header"
        );
        let mut next = Self::new(total);
        // The complete stream is on disk. A header read error must not be
        // mistaken for an empty stream when persisting its resume record.
        next.seed_ranges_from_existing(
            file,
            part,
            &[ByteRange {
                start: 0,
                end: total,
            }],
        )?;
        *self = next;
        Ok(self.computed_crc)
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

/// Checksum of a complete header and, for private staging files, the
/// descriptor metadata observed by the chunk verifier before its scan.
#[derive(Debug, Clone)]
pub(crate) struct VerifiedHeader {
    pub crc: u32,
    pub source: Option<Box<std::fs::Metadata>>,
}

impl VerifiedHeader {
    fn seed(
        self,
        header: &mut HeaderTracker,
        file: &mut File,
        opened: &std::fs::Metadata,
        path: &str,
    ) -> Result<(), EngineError> {
        let changed = || {
            EngineError::Integrity(format!(
                "resume staging file '{path}' changed after verification"
            ))
        };
        if let Some(before) = self.source {
            if before.len() != opened.len() || before.modified().ok() != opened.modified().ok() {
                return Err(changed());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                if before.dev() != opened.dev()
                    || before.ino() != opened.ino()
                    || before.ctime() != opened.ctime()
                    || before.ctime_nsec() != opened.ctime_nsec()
                {
                    return Err(changed());
                }
                // Avoid relying on a whole-second change time on coarse filesystems.
                if opened.ctime_nsec() != 0 {
                    header.seed_verified_crc(self.crc);
                    return Ok(());
                }
            }
        }

        // Legacy files and platforms without a reliable identity/change stamp
        // need a bounded check on the writer's descriptor before any mutation.
        let full = ByteRange {
            start: 0,
            end: header.header_len as u64,
        };
        header.seed_ranges_from_existing(file, path, &[full])?;
        if header.computed_crc != Some(self.crc) {
            return Err(changed());
        }
        Ok(())
    }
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
        /// Reuse the full header checksum only if the reopened file still matches.
        verified_header: Option<VerifiedHeader>,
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
                verified_header: None,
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
        self.write_chunk_inner(offset, data, HeaderReport::Current)
            .await
    }

    /// Notify the scheduler only when the header CRC first becomes available or changes.
    pub(crate) async fn write_download_chunk(
        &self,
        offset: u64,
        data: Bytes,
    ) -> Result<Option<u32>, EngineError> {
        self.write_chunk_inner(offset, data, HeaderReport::Changed)
            .await
    }

    async fn write_chunk_inner(
        &self,
        offset: u64,
        data: Bytes,
        report: HeaderReport,
    ) -> Result<Option<u32>, EngineError> {
        let permit_cost =
            u32::try_from(data.len().clamp(1, self.max_buffered_bytes)).unwrap_or(u32::MAX);
        let permit = Arc::clone(&self.bytes_sem)
            .acquire_many_owned(permit_cost)
            .await
            .map_err(|_| EngineError::Io("disk writer semaphore closed".into()))?;

        self.request(|reply| DiskCmd::Write {
            offset,
            data,
            report,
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
        match tokio::task::spawn_blocking(move || join.join()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => tracing::warn!("disk writer thread panicked"),
            Err(error) => tracing::warn!(%error, "could not join disk writer thread"),
        }
    }

    /// Finalizes the `.part` file (`fsync`, `mtime`, TOCTOU `reverify`, atomic `rename`).
    pub async fn finalize(
        self,
        overwrite: bool,
        mtime_unix: Option<i32>,
    ) -> Result<PathBuf, EngineError> {
        self.finalize_to(overwrite, mtime_unix, None, None).await
    }

    /// Like [`Self::finalize`], but publishes the staged bytes under a reserved `target`
    /// (`--rewrite-ext`): the destination is re-verified and the rename is atomic, while the
    /// target's reservation guards stay held inside the actor until the rename completes.
    pub(crate) async fn finalize_to(
        self,
        overwrite: bool,
        mtime_unix: Option<i32>,
        target: Option<Box<RewriteTarget>>,
        cancel: Option<CancelToken>,
    ) -> Result<PathBuf, EngineError> {
        let result = self
            .request(|reply| DiskCmd::Finalize {
                overwrite,
                mtime_unix,
                target,
                cancel,
                reply,
            })
            .await;
        self.close().await;
        result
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
                report,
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
                    header
                        .observe_write(&mut file, offset, &data, report)
                        .map_err(|e| EngineError::from_io_with_path(&part_display, e))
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
                        header.reconfigure_from_file(&mut file, &part_display, total_size)
                    }
                })();
                let _ = reply.send(res);
            }
            DiskCmd::Finalize {
                overwrite,
                mtime_unix,
                target,
                cancel,
                reply,
            } => {
                let mut paths = paths;
                let _guards = target.map(|t| {
                    let (dest, guard, lock) = *t;
                    paths.final_path = dest;
                    (guard, lock)
                });
                let res = finalize_file(
                    file,
                    &paths,
                    expected_len,
                    overwrite,
                    mtime_unix,
                    cancel.as_ref(),
                );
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
            && let Err(error) = paths.part_path.remove_existing_file_checked()
        {
            tracing::warn!(%error, "could not clean up staging file after preallocation failed");
        }
        #[cfg(not(windows))]
        if let Some(meta) = created_meta
            && let Err(error) = paths.part_path.remove_existing_file_if_same(&meta)
        {
            tracing::warn!(%error, "could not clean up staging file after preallocation failed");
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
            verified_header,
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
                if let Some(verified) = verified_header {
                    verified.seed(&mut header, &mut f, &fd_meta, &part_str)?;
                } else {
                    header.seed_ranges_from_existing(&mut f, &part_str, &header_ranges)?;
                }
                if total_size > 0 && fd_len < total_size {
                    f.set_len(total_size)
                        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
                }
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
    cancel: Option<&CancelToken>,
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

    // A pause or cancellation can arrive during sync_all. Once the rename
    // succeeds, return the published path even if the caller cancels later.
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(EngineError::Canceled);
    }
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
mod tests;
