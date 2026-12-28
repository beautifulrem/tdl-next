//! Checksums for staged download ranges. Keep these in the bitmap transaction, using
//! task-scoped metadata so existing databases and legacy partial downloads still work.

use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::PathBuf;

use rusqlite::{Connection, params};
use tdl_core::{ChunkBitmap, TransferId};
use tdl_protocol::{MAX_DOWNLOAD_CHUNK_SIZE, MAX_PLANNED_CHUNKS};

use crate::fs_sec::{open_regular_file_verified_io, symlink_metadata_stable};
use crate::models::compute_part_header_crc32;
use crate::writer::ChunkDoneUpdate;
use crate::{StorageError, StorageHandle, open_regular_file_nofollow};

/// Errors returned by [`StorageHandle::validate_and_verify_download_part`], preserving
/// raw [`std::io::Error`] kinds (such as `PermissionDenied`) alongside storage and path errors.
#[derive(Debug)]
pub enum ResumePartError {
    Storage(StorageError),
    UnsafePath(String),
    Io(std::io::Error),
}

impl From<StorageError> for ResumePartError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err)
    }
}

pub(crate) fn valid_chunk_len(len: u64) -> bool {
    (1..=MAX_DOWNLOAD_CHUNK_SIZE as u64).contains(&len)
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct ChunkCheck {
    offset: u64,
    len: u64,
    crc32: u32,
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

fn load(conn: &Connection, id: TransferId) -> Result<Vec<ChunkCheck>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT value_json FROM app_metadata WHERE key >= ?1 AND key < ?2 ORDER BY key;",
    )?;
    let mut rows = stmt.query(bounds(id))?;
    let mut checks = Vec::new();
    while let Some(row) = rows.next()? {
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

impl StorageHandle {
    /// Verify the recorded chunks of an idle download before reusing its bytes. Older
    /// ranges without a checksum keep their length and header validation.
    pub async fn verify_download_chunks(
        &self,
        id: TransferId,
        path: PathBuf,
        bitmap: ChunkBitmap,
    ) -> Result<ChunkBitmap, StorageError> {
        let checks = self
            .inner
            .read_pool
            .query(move |conn| load(conn, id))
            .await?;
        if checks.is_empty() {
            return Ok(bitmap);
        }
        // Do not tie up a SQLite reader while scanning the staging file.
        tokio::task::spawn_blocking(move || {
            let (mut file, _) = open_regular_file_nofollow(&path)?;
            let mut buf = Vec::new();
            let mut damaged = ChunkBitmap::new(bitmap.total_size());
            let mut pos = 0;
            for check in checks {
                let ChunkCheck { offset, len, crc32 } = check;
                if len > bitmap.total_size().saturating_sub(offset)
                    || !bitmap.contains_range(offset, len)
                {
                    continue;
                }
                if pos != offset {
                    file.seek(SeekFrom::Start(offset))?;
                }
                buf.resize(len as usize, 0);
                file.read_exact(&mut buf)?;
                pos = offset + len;
                if crc32fast::hash(&buf) != crc32 {
                    damaged.mark_range_done(offset, len);
                }
            }
            if damaged.ranges().is_empty() {
                return Ok(bitmap);
            }
            for gap in bitmap.missing_ranges() {
                damaged.mark_range_done(gap.start, gap.len());
            }
            let mut valid = ChunkBitmap::new(bitmap.total_size());
            for range in damaged.missing_ranges() {
                valid.mark_range_done(range.start, range.len());
            }
            Ok(valid)
        })
        .await
        .map_err(|e| StorageError::Io(format!("download verification task failed: {e}")))?
    }

    /// Validates a `.part` staging file's size and header CRC-32 and verifies every recorded
    /// download chunk CRC-32 on a single open file handle.
    ///
    /// Returns `Ok(None)` when the `.part` file definitively does not match (missing, length
    /// mismatch, or header CRC-32 mismatch), `Ok(Some(verified_bitmap))` when valid (with any
    /// corrupted chunks cleared from the bitmap), or `Err(ResumePartError)` on unsafe paths,
    /// transient/permission I/O failures, or storage errors.
    pub async fn validate_and_verify_download_part(
        &self,
        id: TransferId,
        path: PathBuf,
        bitmap: ChunkBitmap,
        expected_crc: Option<u32>,
    ) -> Result<Option<ChunkBitmap>, ResumePartError> {
        let checks = self
            .inner
            .read_pool
            .query(move |conn| load(conn, id))
            .await?;
        // Do not tie up a SQLite reader while inspecting and scanning the staging file.
        tokio::task::spawn_blocking(move || {
            let meta = match symlink_metadata_stable(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(ResumePartError::Io(e)),
            };
            if !meta.is_file() {
                return Err(ResumePartError::UnsafePath(path.display().to_string()));
            }
            let total_size = bitmap.total_size();
            let Some(last) = bitmap.ranges().last() else {
                return Ok(None);
            };
            if meta.len() > total_size || meta.len() < last.end {
                return Ok(None);
            }
            let header_len = total_size.min(4096) as usize;
            let needs_header_check = header_len > 0 && bitmap.contains_range(0, header_len as u64);
            let expected_header_crc = if needs_header_check {
                match expected_crc {
                    Some(crc) => Some(crc),
                    None => return Ok(None),
                }
            } else {
                None
            };

            if !needs_header_check && checks.is_empty() {
                return Ok(Some(bitmap));
            }

            let (mut file, fd_meta) = match open_regular_file_verified_io(&path, &meta) {
                Ok(opened) => opened,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) if e.kind() == ErrorKind::InvalidInput => {
                    return Err(ResumePartError::UnsafePath(path.display().to_string()));
                }
                Err(e) => return Err(ResumePartError::Io(e)),
            };
            if fd_meta.len() > total_size || fd_meta.len() < last.end {
                return Ok(None);
            }

            // When the first applicable chunk check already covers [0..header_len), reuse its
            // buffer for header CRC-32 validation instead of issuing a separate 4 KiB read.
            let first_check_covers_header = expected_header_crc.is_some()
                && checks.first().is_some_and(|c| {
                    c.offset == 0
                        && c.len >= header_len as u64
                        && c.len <= total_size
                        && bitmap.contains_range(0, c.len)
                });

            let mut pos = 0u64;
            if let Some(expected_crc) = expected_header_crc
                && !first_check_covers_header
            {
                let mut header = [0u8; 4096];
                let header = &mut header[..header_len];
                match file.read_exact(header) {
                    Ok(()) if compute_part_header_crc32(header) == expected_crc => {
                        pos = header_len as u64;
                    }
                    Ok(()) => return Ok(None),
                    Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
                    Err(e) => return Err(ResumePartError::Io(e)),
                }
            }

            if checks.is_empty() {
                return Ok(Some(bitmap));
            }

            let mut buf = Vec::new();
            let mut damaged = ChunkBitmap::new(total_size);
            for (idx, check) in checks.into_iter().enumerate() {
                let ChunkCheck { offset, len, crc32 } = check;
                if len > total_size.saturating_sub(offset) || !bitmap.contains_range(offset, len) {
                    continue;
                }
                if pos != offset {
                    file.seek(SeekFrom::Start(offset))
                        .map_err(ResumePartError::Io)?;
                }
                buf.resize(len as usize, 0);
                if let Err(e) = file.read_exact(&mut buf) {
                    if idx == 0 && first_check_covers_header && e.kind() == ErrorKind::UnexpectedEof
                    {
                        return Ok(None);
                    }
                    return Err(ResumePartError::Io(e));
                }
                pos = offset + len;
                if idx == 0
                    && first_check_covers_header
                    && let Some(expected_crc) = expected_header_crc
                    && compute_part_header_crc32(&buf[..header_len]) != expected_crc
                {
                    return Ok(None);
                }
                if crc32fast::hash(&buf) != crc32 {
                    damaged.mark_range_done(offset, len);
                }
            }
            if damaged.ranges().is_empty() {
                return Ok(Some(bitmap));
            }
            for gap in bitmap.missing_ranges() {
                damaged.mark_range_done(gap.start, gap.len());
            }
            let mut valid = ChunkBitmap::new(total_size);
            for range in damaged.missing_ranges() {
                valid.mark_range_done(range.start, range.len());
            }
            Ok(Some(valid))
        })
        .await
        .map_err(|e| {
            ResumePartError::Storage(StorageError::Io(format!(
                "download verification task failed: {e}"
            )))
        })?
    }
}
