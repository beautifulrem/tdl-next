//! Checksums for staged download ranges. Keep these in the bitmap transaction, using
//! task-scoped metadata so existing databases and legacy partial downloads still work.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};
use tdl_core::{ChunkBitmap, TransferId};
use tdl_protocol::{MAX_DOWNLOAD_CHUNK_SIZE, MAX_PLANNED_CHUNKS};
use tokio_util::sync::CancellationToken;

use crate::error::check_cancel;
use crate::writer::ChunkDoneUpdate;
use crate::{DownloadPublication, StorageError, StorageHandle, open_regular_file_nofollow};

pub(crate) fn valid_chunk_len(len: u64) -> bool {
    (1..=MAX_DOWNLOAD_CHUNK_SIZE as u64).contains(&len)
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct ChunkCheck {
    offset: u64,
    len: u64,
    crc32: u32,
}

/// An unknown-size stream has no usable bitmap until EOF. Keep only its
/// range checks in memory, then commit them with the final size.
#[derive(Debug, Default)]
pub struct StreamChecks(pub(crate) Vec<ChunkCheck>);

impl StreamChecks {
    pub fn record(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        let len = bytes.len() as u64;
        if self.0.len() == MAX_PLANNED_CHUNKS || !valid_chunk_len(len) {
            return Err(tdl_core::CoreError::InvalidChunkSpec(format!(
                "invalid stream checksum range at {offset} with length {len}"
            ))
            .into());
        }
        self.0.push(ChunkCheck {
            offset,
            len,
            crc32: crc32fast::hash(bytes),
        });
        Ok(())
    }
}

impl ChunkDoneUpdate {
    pub(crate) fn check(&self) -> Option<ChunkCheck> {
        self.chunk_crc32.map(|crc32| ChunkCheck {
            offset: self.offset,
            len: self.len,
            crc32,
        })
    }
}

pub(crate) fn save(
    tx: &Connection,
    id: TransferId,
    checks: &[ChunkCheck],
    now_ms: i64,
) -> rusqlite::Result<()> {
    if checks.is_empty() {
        return Ok(());
    }
    let mut stmt = tx.prepare_cached(crate::writer::APP_METADATA_UPSERT_SQL)?;
    for check in checks {
        // Fixed-width offsets give sequential reads even when workers finished out of order.
        let key = format!("download_crc:{id}:{:016x}", check.offset);
        let value = serde_json::to_string(check)
            .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
        stmt.execute(params![key, value, now_ms])
            .and_then(crate::writer::require_one_row)?;
    }
    Ok(())
}

fn bounds(id: TransferId) -> [String; 2] {
    [format!("download_crc:{id}:"), format!("download_crc:{id};")]
}

pub(crate) fn clear(tx: &Connection, id: TransferId) -> rusqlite::Result<()> {
    let keys = bounds(id);
    tx.prepare_cached("DELETE FROM app_metadata WHERE key >= ?1 AND key < ?2;")?
        .execute(keys.each_ref())?;
    // An empty range is valid. A skipped deletion must roll back the new bitmap.
    if tx
        .prepare_cached("SELECT 1 FROM app_metadata WHERE key >= ?1 AND key < ?2;")?
        .exists(keys)?
    {
        return Err(rusqlite::Error::StatementChangedRows(0));
    }
    Ok(())
}

fn load(
    conn: &Connection,
    id: TransferId,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<ChunkCheck>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT value_json FROM app_metadata WHERE key >= ?1 AND key < ?2 ORDER BY key;",
    )?;
    let mut rows = stmt.query(bounds(id))?;
    let mut checks = Vec::new();
    while let Some(row) = rows.next()? {
        check_cancel(cancel)?;
        let check: ChunkCheck = serde_json::from_str(
            row.get_ref(0)?
                .as_str()
                .map_err(|e| StorageError::DatabaseCorrupted(e.to_string()))?,
        )
        .map_err(|e| StorageError::DatabaseCorrupted(e.to_string()))?;
        if checks.len() == MAX_PLANNED_CHUNKS || !valid_chunk_len(check.len) {
            return Err(StorageError::DatabaseCorrupted(
                "invalid download chunk checksum range".into(),
            ));
        }
        checks.push(check);
    }
    Ok(checks)
}

// Track coverage separately from damage. A paused download may contain
// disjoint completed ranges, and older files can have unchecked gaps.
fn check_ranges(
    file: &mut std::fs::File,
    bitmap: &ChunkBitmap,
    checks: Vec<ChunkCheck>,
    cancel: Option<&CancellationToken>,
) -> Result<(ChunkBitmap, u64), StorageError> {
    let mut buf = Vec::new();
    let mut damaged = ChunkBitmap::new(bitmap.total_size());
    let mut pos = 0;
    let mut covered = ChunkBitmap::new(bitmap.total_size());
    for check in checks {
        check_cancel(cancel)?;
        let ChunkCheck { offset, len, crc32 } = check;
        if len > bitmap.total_size().saturating_sub(offset) || !bitmap.contains_range(offset, len) {
            continue;
        }
        if pos != offset {
            file.seek(SeekFrom::Start(offset))?;
        }
        buf.resize(len as usize, 0);
        file.read_exact(&mut buf)?;
        pos = offset + len;
        covered.mark_range_done(offset, len);
        if crc32fast::hash(&buf) != crc32 {
            damaged.mark_range_done(offset, len);
        }
    }
    Ok((damaged, covered.completed_bytes()))
}

// The open handle can still read the old bytes after a name is replaced.
fn confirm_file(
    path: &Path,
    file: std::fs::File,
    before: &std::fs::Metadata,
    size: u64,
) -> Result<(), StorageError> {
    let current = crate::fs_sec::symlink_metadata_stable(path)?;
    #[cfg(unix)]
    let same = {
        use std::os::unix::fs::MetadataExt;
        crate::fs_sec::same_inode(&current, &file.metadata()?)
            && (current.ctime(), current.ctime_nsec()) == (before.ctime(), before.ctime_nsec())
    };
    #[cfg(windows)]
    let same = same_file::Handle::from_file(file)? == same_file::Handle::from_path(path)?;
    if !same
        || !current.is_file()
        || current.len() != size
        || current.modified()? != before.modified()?
    {
        return Err(StorageError::Io(
            "published file changed during verification".into(),
        ));
    }
    Ok(())
}

impl StorageHandle {
    async fn download_checks(
        &self,
        id: TransferId,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<ChunkCheck>, StorageError> {
        let cancel = cancel.cloned();
        self.inner
            .read_pool
            .query(move |conn| load(conn, id, cancel.as_ref()))
            .await
    }

    // The writer still holds the synced file during immediate recovery.
    // A later file-only retry must instead prove every byte from stored checks.
    pub(crate) async fn sync_verified_download(
        &self,
        task: &tdl_core::TransferTask,
        path: PathBuf,
        cancel: &CancellationToken,
        original: Option<std::fs::File>,
    ) -> Result<DownloadPublication, StorageError> {
        let checks = self.download_checks(task.id, Some(cancel)).await?;
        let cancel = cancel.clone();
        let bitmap = task.bitmap.clone();
        tokio::task::spawn_blocking(move || {
            let retry = original.is_none();
            let (mut file, meta) = if let Some(mut file) = original {
                file.rewind()?;
                let meta = file.metadata()?;
                (file, meta)
            } else {
                open_regular_file_nofollow(&path)?
            };
            let (damaged, covered) = check_ranges(&mut file, &bitmap, checks, Some(&cancel))?;
            check_cancel(Some(&cancel))?;
            if (retry && covered != bitmap.total_size()) || !damaged.ranges().is_empty() {
                return Err(StorageError::Io(
                    "cannot verify the entire published file".into(),
                ));
            }
            // An explicit retry has already attempted the directory flush.
            let sync = (!retry).then(|| crate::fs_sec::sync_recovered_publication(&path));
            let result = match sync {
                Some(Ok(())) => DownloadPublication::Complete,
                Some(Err(err)) if !crate::directory_sync_unavailable(&err) => {
                    return Err(err.into());
                }
                _ => {
                    check_cancel(Some(&cancel))?;
                    file.sync_all()?;
                    DownloadPublication::FileOnly
                }
            };
            confirm_file(&path, file, &meta, bitmap.total_size())?;
            Ok(result)
        })
        .await
        .map_err(|e| StorageError::Io(format!("download sync task failed: {e}")))?
    }

    /// Verify the recorded chunks of an idle download before reusing its bytes. Older
    /// ranges without a checksum keep their length and header validation.
    pub async fn verify_download_chunks(
        &self,
        id: TransferId,
        path: PathBuf,
        bitmap: ChunkBitmap,
    ) -> Result<ChunkBitmap, StorageError> {
        self.verify_chunks(id, path, bitmap, None)
            .await
            .map(|(valid, _)| valid)
    }

    /// Return reusable ranges and the number of original bytes with recorded checks.
    pub async fn verify_chunks(
        &self,
        id: TransferId,
        path: PathBuf,
        bitmap: ChunkBitmap,
        cancel: Option<&CancellationToken>,
    ) -> Result<(ChunkBitmap, u64), StorageError> {
        let checks = self.download_checks(id, cancel).await?;
        if checks.is_empty() {
            return Ok((bitmap, 0));
        }
        let cancel = cancel.cloned();
        // Do not tie up a SQLite reader while scanning the staging file.
        tokio::task::spawn_blocking(move || {
            let (mut file, meta) = open_regular_file_nofollow(&path)?;
            let (mut damaged, covered) = check_ranges(&mut file, &bitmap, checks, cancel.as_ref())?;
            if damaged.ranges().is_empty() {
                if bitmap.is_complete() {
                    confirm_file(&path, file, &meta, bitmap.total_size())?;
                }
                return Ok((bitmap, covered));
            }
            for gap in bitmap.missing_ranges() {
                damaged.mark_range_done(gap.start, gap.len());
            }
            let mut valid = ChunkBitmap::new(bitmap.total_size());
            for range in damaged.missing_ranges() {
                valid.mark_range_done(range.start, range.len());
            }
            Ok((valid, covered))
        })
        .await
        .map_err(|e| StorageError::Io(format!("download verification task failed: {e}")))?
    }
}
