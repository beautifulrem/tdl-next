use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use tdl_core::{ByteRange, ChunkBitmap, DisplacedFile};
use tdl_storage::compute_part_header_crc32;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use super::{
    PublicationError, RewriteTarget, StagingPaths, ensure_regular_staging_file,
    verify_download_file,
};
use crate::CancelToken;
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
        cancel: Option<CancelToken>,
        synced: oneshot::Sender<Result<(), PublicationError>>,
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
        match tokio::task::spawn_blocking(move || join.join()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => tracing::warn!("disk writer thread panicked"),
            Err(error) => tracing::warn!(%error, "could not join disk writer thread"),
        }
    }

    /// Finalizes the `.part` file (`fsync`, `mtime`, TOCTOU `reverify`, atomic `rename`).
    /// Once renamed, return the published path even if the directory sync fails.
    pub async fn finalize(
        self,
        overwrite: bool,
        mtime_unix: Option<i32>,
    ) -> Result<PathBuf, EngineError> {
        let (path, sync) = self.finalize_to(overwrite, mtime_unix, None, None).await?;
        if let Some(Err(err)) = sync {
            if let PublicationError::Verification(error) = err {
                return Err(error);
            }
            tracing::warn!(%err, path = %path.display(), "could not sync published file");
        }
        Ok(path)
    }

    /// Like [`Self::finalize`], but publishes the staged bytes under a reserved `target`
    /// (`--rewrite-ext`): the destination is re-verified and the rename is atomic, while the
    /// target's reservation guards stay held inside the actor until the rename completes.
    /// Once published, keep the path and the original sync result. Only a
    /// cancellation that interrupts the wait leaves that result unknown.
    pub(crate) async fn finalize_to(
        self,
        overwrite: bool,
        mtime_unix: Option<i32>,
        target: Option<Box<RewriteTarget>>,
        cancel: Option<CancelToken>,
    ) -> Result<(PathBuf, Option<Result<(), PublicationError>>), EngineError> {
        let (synced, rx) = oneshot::channel();
        let result = self
            .request(|reply| DiskCmd::Finalize {
                overwrite,
                mtime_unix,
                target,
                cancel: cancel.clone(),
                synced,
                reply,
            })
            .await;
        // A failed or lost reply still requires a full close.
        if result.is_err() || cancel.is_none() {
            self.close().await;
        }
        let path = result?;
        let sync = async {
            rx.await.unwrap_or_else(|_| {
                Err(std::io::Error::other("disk writer dropped sync result").into())
            })
        };
        // Keep the cancellation budget for recording the published path.
        let status = if let Some(cancel) = cancel {
            tokio::select! {
                biased;
                status = sync => Some(status),
                () = cancel.cancelled() => None,
            }
        } else {
            Some(sync.await)
        };
        Ok((path, status))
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
                synced,
                reply,
            } => {
                let mut paths = paths;
                let guards = target.map(|t| {
                    let (dest, guard, lock) = *t;
                    paths.final_path = dest;
                    (guard, lock)
                });
                let res = finalize_file(
                    &file,
                    &paths,
                    expected_len,
                    overwrite,
                    mtime_unix,
                    cancel.as_ref(),
                );
                let saved = match res {
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        return;
                    }
                    Ok(saved) => saved,
                };
                let _ = reply.send(Ok(paths.final_path.as_path().to_owned()));
                let status = paths.sync_published(&file, saved, expected_len);
                drop(file);
                drop(guards);
                let _ = synced.send(status);
                return;
            }
        }
    }
}

fn create_and_preallocate_staging(
    paths: &StagingPaths,
    part_str: &str,
    total_size: u64,
) -> Result<File, EngineError> {
    let f = paths
        .part_path
        .open_staged_in_existing_dir()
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
    paths.prepare_staging_dir()?;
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
    file: &File,
    paths: &StagingPaths,
    expected_len: u64,
    overwrite: bool,
    mtime_unix: Option<i32>,
    cancel: Option<&CancelToken>,
) -> Result<Option<DisplacedFile>, EngineError> {
    let final_p = paths.final_path.as_path();
    let part_str = paths.part_path.as_path().display().to_string();

    if let Some(ts) = mtime_unix
        && ts >= 0
    {
        let mtime = UNIX_EPOCH + Duration::from_secs(ts as u64);
        file.set_modified(mtime)
            .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    }
    file.sync_all()
        .map_err(|e| EngineError::from_io_with_path(&part_str, e))?;
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(EngineError::Canceled);
    }

    let publish = || {
        paths.reverify()?;
        verify_download_file(file, paths.part_path.as_path(), expected_len)?;
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(EngineError::Canceled);
        }
        // A checked transfer always requires a free name for the final move.
        super::move_file_checked(
            &paths.part_path,
            final_p,
            overwrite && paths.reviewed.is_none(),
            || paths.overwrite_disabled(),
        )
    };
    if let Some(reviewed) = &paths.reviewed
        && overwrite
        && reviewed.allow_overwrite(final_p)?
    {
        paths.final_path.reverify()?;
        let saved = match paths.final_path.displace() {
            Ok(saved) => saved,
            Err(err) => {
                // A disappearing destination also invalidates the plan.
                reviewed.allow_overwrite(final_p)?;
                return Err(err.into());
            }
        };
        let result = saved
            .sync()
            .map_err(EngineError::from)
            .and_then(|()| reviewed.verify_displaced(&saved))
            .and_then(|()| publish());
        if let Err(err) = result {
            if let Err(restore) = saved.restore() {
                return Err(EngineError::execution_change(serde_json::json!({
                    "field": "destination_state", "destination": final_p.display().to_string(),
                    "recovery_path": saved.path().display().to_string(),
                    "reason": format!("{err}, rollback failed: {restore}")
                })));
            }
            // The displacement was durable. Flush both directories again
            // before reporting that the original name was restored.
            saved.sync().map_err(|sync| {
                EngineError::Storage(format!(
                    "{err}, restored the previous file at '{}' but could not sync rollback: {sync}",
                    final_p.display()
                ))
            })?;
            return Err(err);
        }
        return Ok(Some(saved));
    }
    publish().map(|()| None)
}

#[cfg(test)]
mod tests;
