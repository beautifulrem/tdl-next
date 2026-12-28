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
#[derive(Debug, thiserror::Error)]
pub enum ResumePartError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("unsafe staging file: {0}")]
    UnsafePath(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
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
            scan_download_chunks(&mut file, bitmap, checks, None)?
                .ok_or_else(|| StorageError::Io("staged download header changed".into()))
        })
        .await
        .map_err(|e| StorageError::Io(format!("download verification task failed: {e}")))?
    }

    /// Validates a `.part` staging file's size and header CRC-32 and verifies every recorded
    /// download chunk CRC-32 on a single open file handle.
    ///
    /// Returns `Ok(None)` when the `.part` file definitively does not match (absent at initial lookup, length
    /// mismatch, or header CRC-32 mismatch). Success includes the verified bitmap and the file
    /// metadata observed before scanning so a writer can check its reopened descriptor.
    /// Corrupted ranges are cleared. Returns `Err(ResumePartError)` on unsafe paths,
    /// transient/permission I/O failures, or storage errors.
    pub async fn validate_and_verify_download_part(
        &self,
        id: TransferId,
        path: PathBuf,
        bitmap: ChunkBitmap,
        expected_crc: Option<u32>,
    ) -> Result<Option<(ChunkBitmap, std::fs::Metadata)>, ResumePartError> {
        let checks = self.inner.read_pool.query(move |conn| load(conn, id)).await;
        // An absent or definitively mismatched part cannot reuse any old checks.
        // Defer a load error until we know whether those records are relevant.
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

            if !needs_header_check && checks.as_ref().is_ok_and(Vec::is_empty) {
                return Ok(Some((bitmap, meta)));
            }

            let (mut file, fd_meta) = open_checked_part(&path, &meta, last.end, total_size)?;

            let checks = match checks {
                Ok(checks) => checks,
                Err(err) => {
                    // A complete, mismatched header also rules out reuse. Never
                    // accept a valid header as a substitute for the missing checks.
                    if expected_header_crc.is_some()
                        && scan_download_chunks(&mut file, bitmap, Vec::new(), expected_header_crc)?
                            .is_none()
                    {
                        return Ok(None);
                    }
                    return Err(err.into());
                }
            };
            scan_download_chunks(&mut file, bitmap, checks, expected_header_crc)
                .map(|checked| checked.map(|bitmap| (bitmap, fd_meta)))
                .map_err(ResumePartError::Io)
        })
        .await
        .map_err(|e| {
            ResumePartError::Storage(StorageError::Io(format!(
                "download verification task failed: {e}"
            )))
        })?
    }
}

/// Once lookup found an in-bounds file, a disappearing path is a concurrent
/// change. Do not authorize a fresh claim that discards the stored checks.
fn open_checked_part(
    path: &std::path::Path,
    meta: &std::fs::Metadata,
    last_end: u64,
    total_size: u64,
) -> Result<(std::fs::File, std::fs::Metadata), ResumePartError> {
    let (file, opened) = open_regular_file_verified_io(path, meta).map_err(|err| {
        if err.kind() == ErrorKind::InvalidInput {
            ResumePartError::UnsafePath(path.display().to_string())
        } else {
            ResumePartError::Io(err)
        }
    })?;
    check_opened_part_len(opened.len(), last_end, total_size)?;
    Ok((file, opened))
}

/// After `symlink_metadata_stable` already confirmed `last_end <= meta.len() <= total_size`,
/// an out-of-bounds length on the verified open descriptor means the same file changed
/// concurrently during verification. Surface an I/O error so the caller preserves the partial
/// download rather than treating an interrupted verification as a definitive mismatch.
fn check_opened_part_len(fd_len: u64, last_end: u64, total_size: u64) -> std::io::Result<()> {
    if fd_len < last_end {
        return Err(std::io::Error::new(
            ErrorKind::UnexpectedEof,
            "staging file truncated during resume verification",
        ));
    }
    if fd_len > total_size {
        return Err(std::io::Error::other(
            "staging file grew past expected size during resume verification",
        ));
    }
    Ok(())
}

/// Read each recorded range once. Only a complete header with a different CRC
/// is a confirmed mismatch. A short read after the length check is an I/O
/// failure, so the caller must preserve the partial download.
fn scan_download_chunks(
    file: &mut (impl Read + Seek),
    bitmap: ChunkBitmap,
    checks: Vec<ChunkCheck>,
    expected_header_crc: Option<u32>,
) -> std::io::Result<Option<ChunkBitmap>> {
    let total_size = bitmap.total_size();
    let header_len = total_size.min(4096) as usize;
    let covered = |c: &ChunkCheck| {
        c.len <= total_size.saturating_sub(c.offset) && bitmap.contains_range(c.offset, c.len)
    };
    let mut checks = checks.into_iter().filter(covered).peekable();
    let mut pos = 0;
    let mut buf = Vec::new();
    let mut damaged = ChunkBitmap::new(total_size);
    let mut pending_crc = expected_header_crc;
    if let Some(expected) = pending_crc
        && !checks
            .peek()
            .is_some_and(|c| c.offset == 0 && c.len >= header_len as u64)
    {
        buf.resize(header_len, 0);
        file.read_exact(&mut buf)?;
        if compute_part_header_crc32(&buf) != expected {
            return Ok(None);
        }
        pending_crc = None;
        pos = header_len as u64;
    }
    for ChunkCheck { offset, len, crc32 } in checks {
        if pos != offset {
            file.seek(SeekFrom::Start(offset))?;
        }
        buf.resize(len as usize, 0);
        file.read_exact(&mut buf)?;
        pos = offset + len;
        if let Some(expected) = pending_crc.take()
            && compute_part_header_crc32(&buf[..header_len]) != expected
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn obsolete_chunk_records_only_block_reuse_of_a_viable_part() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = StorageHandle::open_in_dir(dir.path()).await.expect("open");
        let id = TransferId::new();
        let key = format!("download_crc:{id}:0000000000000000");
        store
            .save_app_metadata(&key, "{}", 1)
            .await
            .expect("seed incomplete record");
        let path = dir.path().join("idle.part");
        let mut bitmap = ChunkBitmap::new(16384);
        bitmap.mark_range_done(0, 8192);
        let crc = compute_part_header_crc32(&[0x5a; 4096]);
        let verify =
            || store.validate_and_verify_download_part(id, path.clone(), bitmap.clone(), Some(crc));

        assert!(verify().await.expect("missing partial").is_none());
        for (len, byte) in [(4096, 0x5a), (16385, 0x5a), (8192, 0x33)] {
            std::fs::write(&path, vec![byte; len]).expect("mismatched partial");
            assert!(verify().await.expect("confirmed mismatch").is_none());
        }

        std::fs::write(&path, [0x5a; 8192]).expect("viable partial");
        assert!(matches!(
            verify().await,
            Err(ResumePartError::Storage(StorageError::DatabaseCorrupted(_)))
        ));
        let mut sparse = ChunkBitmap::new(16384);
        sparse.mark_range_done(4096, 4096);
        assert!(matches!(
            store
                .validate_and_verify_download_part(id, path.clone(), sparse, None)
                .await,
            Err(ResumePartError::Storage(StorageError::DatabaseCorrupted(_)))
        ));
        assert_eq!(
            std::fs::read(path).expect("preserved partial"),
            [0x5a; 8192]
        );
        store.shutdown().await.expect("shutdown");
    }

    #[test]
    fn short_read_of_first_chunk_does_not_authorize_replacement() {
        let data = vec![0x5a; 8192];
        let header = &data[..4096];
        let expected = compute_part_header_crc32(header);
        let mut bitmap = ChunkBitmap::new(8192);
        bitmap.mark_range_done(0, 8192);
        let check = ChunkCheck {
            offset: 0,
            len: 8192,
            crc32: crc32fast::hash(&data),
        };
        // The length was valid at open but the rest of the first chunk is now unavailable.
        let result = scan_download_chunks(
            &mut Cursor::new(header),
            bitmap.clone(),
            vec![check],
            Some(expected),
        );
        assert_eq!(
            result.expect_err("short read").kind(),
            ErrorKind::UnexpectedEof
        );
        let result = scan_download_chunks(
            &mut Cursor::new(&data),
            bitmap,
            vec![check],
            Some(!expected),
        );
        assert!(result.expect("complete read").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn checked_part_opens_in_nonblocking_mode_before_descriptor_validation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("download.part");
        std::fs::write(&path, [0x5a; 4096]).expect("seed");
        let meta = symlink_metadata_stable(&path).expect("initial lookup");
        let (file, _) = open_checked_part(&path, &meta, 4096, 8192).expect("open regular file");
        let flags = rustix::fs::fcntl_getfl(&file).expect("open flags");
        assert!(flags.contains(rustix::fs::OFlags::NONBLOCK));
    }

    #[test]
    fn disappearance_after_lookup_is_not_a_confirmed_mismatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("download.part");
        let moved = dir.path().join("moved");
        std::fs::write(&path, [0x5a; 8192]).expect("seed");
        let meta = symlink_metadata_stable(&path).expect("initial lookup");
        std::fs::rename(&path, &moved).expect("move after lookup");
        assert!(matches!(
            open_checked_part(&path, &meta, 8192, 16384),
            Err(ResumePartError::Io(err)) if err.kind() == ErrorKind::NotFound
        ));
        std::fs::rename(&moved, &path).expect("restore");
        let (_, reopened) = open_checked_part(&path, &meta, 8192, 16384).expect("retry");
        assert_eq!(reopened.len(), 8192);
    }

    #[test]
    fn opened_descriptor_length_change_preserves_partial_as_io_error() {
        assert!(check_opened_part_len(8192, 8192, 16384).is_ok());
        assert!(check_opened_part_len(16384, 8192, 16384).is_ok());
        assert_eq!(
            check_opened_part_len(4096, 8192, 16384)
                .expect_err("truncated between lstat and open")
                .kind(),
            ErrorKind::UnexpectedEof
        );
        assert_eq!(
            check_opened_part_len(16385, 8192, 16384)
                .expect_err("grew between lstat and open")
                .kind(),
            ErrorKind::Other
        );
    }
}
