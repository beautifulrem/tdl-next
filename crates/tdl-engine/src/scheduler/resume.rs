use tdl_core::{ChunkAlign, ChunkBitmap, ChunkSpec, ONE_MIB, validate_download_chunk};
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
    Ok(tmp.missing_aligned_chunks(part_size, align)?)
}

pub(super) fn clamp_unknown_size_limit(offset: u64, part_size: i32) -> Result<i32, EngineError> {
    let cap = (part_size.clamp(0, MAX_DOWNLOAD_CHUNK_SIZE) as u64).min(ONE_MIB - offset % ONE_MIB);
    let limit = cap.checked_ilog2().map_or(0, |shift| 1i32 << shift);
    Ok(validate_download_chunk(offset, limit, false)?.limit)
}

/// Stable file identity (rendition included) for deciding whether recorded progress
/// describes the same payload as the new request. Access hashes, file references and
/// DC IDs are intentionally not identities.
pub(super) fn same_download_payload(previous: &FileLocation, next: &FileLocation) -> bool {
    match (previous, next) {
        (
            FileLocation::Document { id, thumb_size, .. },
            FileLocation::Document {
                id: next_id,
                thumb_size: next_thumb,
                ..
            },
        ) => {
            id == next_id
                && thumb_size.as_deref().unwrap_or_default()
                    == next_thumb.as_deref().unwrap_or_default()
        }
        (
            FileLocation::Photo { id, thumb_size, .. },
            FileLocation::Photo {
                id: next_id,
                thumb_size: next_thumb,
                ..
            },
        ) => id == next_id && thumb_size == next_thumb,
        (
            FileLocation::PeerPhoto {
                peer,
                photo_id,
                big,
                ..
            },
            FileLocation::PeerPhoto {
                peer: next_peer,
                photo_id: next_id,
                big: next_big,
                ..
            },
        ) => {
            photo_id == next_id
                && big == next_big
                && peer.id == next_peer.id
                && peer.kind == next_peer.kind
        }
        _ => false,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_size_limit_stays_within_mib_and_rejects_invalid_size() {
        assert_eq!(
            clamp_unknown_size_limit(ONE_MIB - 12_288, 524_288).expect("12k tail"),
            8192
        );
        assert_eq!(
            clamp_unknown_size_limit(ONE_MIB - 4096, 524_288).expect("4k tail"),
            4096
        );
        assert_eq!(
            clamp_unknown_size_limit(ONE_MIB, 524_288).expect("block start"),
            524_288
        );
        assert!(clamp_unknown_size_limit(0, 0).is_err());
        assert!(clamp_unknown_size_limit(0, -1).is_err());
    }
}
