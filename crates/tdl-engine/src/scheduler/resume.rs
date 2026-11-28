use std::path::Path;

use tdl_core::{
    ChunkAlign, ChunkBitmap, ChunkSpec, ONE_MIB, validate_download_chunk,
};
use tdl_protocol::{FileLocation, MAX_DOWNLOAD_CHUNK_SIZE, MediaSummary};

use crate::error::EngineError;

/// Plans strictly protocol-compliant chunks covering `[gap_start, gap_end)`.
pub fn plan_gap_chunks(
    gap_start: u64,
    gap_end: u64,
    part_size: i32,
    align: ChunkAlign,
) -> Result<Vec<ChunkSpec>, EngineError> {
    if gap_start >= gap_end {
        return Ok(Vec::new());
    }
    let mut tmp = ChunkBitmap::new(gap_end);
    if gap_start > 0 {
        tmp.mark_range_done(0, gap_start)?;
    }
    let specs = tmp.missing_aligned_chunks(part_size, align)?;
    for s in &specs {
        validate_download_chunk(s.offset, s.limit, s.precise)?;
    }
    Ok(specs)
}

pub(super) fn clamp_unknown_size_limit(
    offset: u64,
    part_size: i32,
    precise: bool,
) -> Result<i32, EngineError> {
    let align = if precise { 1024u64 } else { 4096u64 };
    let max_in_mib = ONE_MIB - (offset % ONE_MIB);
    let cap = (part_size as u64).min(MAX_DOWNLOAD_CHUNK_SIZE as u64);
    let cand = if precise {
        ((cap.min(max_in_mib) / align) * align).max(align)
    } else {
        let mut p = ONE_MIB;
        while p > cap || p > max_in_mib {
            p /= 2;
        }
        p.max(align)
    };
    let lim = cand as i32;
    validate_download_chunk(offset, lim, precise)?;
    Ok(lim)
}

pub(super) fn validate_existing_part_for_resume(
    part_path: &Path,
    expected_total_size: u64,
    bitmap: &ChunkBitmap,
    expected_crc: Option<u32>,
) -> bool {
    if bitmap.completed_bytes() == 0 {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(part_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let disk_len = meta.len();
    let max_recorded_end = bitmap.ranges().last().map(|r| r.end).unwrap_or(0);
    if (expected_total_size > 0 && disk_len > expected_total_size) || disk_len < max_recorded_end {
        return false;
    }
    let header_len = 4096u64.min(bitmap.total_size());
    if header_len > 0 && bitmap.contains_range(0, header_len) {
        let Some(crc) = expected_crc else {
            return false;
        };
        use std::io::Read as _;
        let Ok(mut f) = std::fs::File::open(part_path) else {
            return false;
        };
        let mut buf = vec![0u8; header_len as usize];
        if f.read_exact(&mut buf).is_err() {
            return false;
        }
        if tdl_storage::compute_part_header_crc32(&buf) != crc {
            return false;
        }
    }
    true
}

pub(crate) fn select_matching_media(
    items: &[MediaSummary],
    current: &FileLocation,
) -> Option<MediaSummary> {
    match current {
        FileLocation::Document { id, .. } => items
            .iter()
            .find(|m| matches!(m.location, FileLocation::Document { id: mid, .. } if mid == *id))
            .cloned(),
        FileLocation::Photo { id, .. } => items
            .iter()
            .find(|m| matches!(m.location, FileLocation::Photo { id: mid, .. } if mid == *id))
            .cloned(),
        FileLocation::PeerPhoto { peer, .. } => items
            .iter()
            .find(|m| {
                matches!(
                    &m.location,
                    FileLocation::PeerPhoto { peer: mp, .. } if mp.id == peer.id && mp.kind == peer.kind
                )
            })
            .cloned(),
    }
}

pub(super) fn random_positive_i64() -> Result<i64, EngineError> {
    let mut buf = [0u8; 8];
    let mut attempts = 0;
    loop {
        attempts += 1;
        let u = uuid::Uuid::new_v4();
        buf.copy_from_slice(&u.as_bytes()[..8]);
        let val = i64::from_le_bytes(buf) & i64::MAX;
        if val > 0 || attempts > 8 {
            return Ok(val.max(1));
        }
    }
}

pub(crate) fn now_unix_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}
