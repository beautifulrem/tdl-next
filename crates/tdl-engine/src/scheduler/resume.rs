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
    plan_gap_in_file(gap_start, gap_end, gap_end, part_size, align)
}

pub(super) fn plan_gap_in_file(
    gap_start: u64,
    gap_end: u64,
    total_size: u64,
    part_size: i32,
    align: ChunkAlign,
) -> Result<Vec<ChunkSpec>, EngineError> {
    if gap_start >= gap_end {
        return Ok(Vec::new());
    }
    // A short response does not make the end of its request the end of the file.
    let mut tmp = ChunkBitmap::new(total_size);
    tmp.mark_range_done(0, gap_start);
    tmp.mark_range_done(gap_end, total_size - gap_end);
    Ok(tmp.missing_aligned_chunks(part_size, align)?)
}

pub(super) fn clamp_unknown_size_limit(offset: u64, part_size: i32) -> Result<i32, EngineError> {
    let cap = (part_size.clamp(0, MAX_DOWNLOAD_CHUNK_SIZE) as u64).min(ONE_MIB - offset % ONE_MIB);
    let limit = cap.checked_ilog2().map_or(0, |shift| 1i32 << shift);
    Ok(validate_download_chunk(offset, limit, false)?.limit)
}

/// Checked downloads may refresh routing credentials but must keep the
/// approved rendition and size. Reject changes before replacing task state.
pub(super) fn refreshed_download_media(
    items: &[MediaSummary],
    current: &FileLocation,
    size: Option<u64>,
    checked: bool,
) -> Result<MediaSummary, EngineError> {
    let chosen = select_matching_media(items, current);
    if checked
        && chosen.as_ref().is_none_or(|media| {
            media.location.payload_id() != current.payload_id() || media.size != size
        })
    {
        let identity =
            |location: &FileLocation| crate::services::plan::fingerprint(location.payload_id());
        return Err(EngineError::execution_change(serde_json::json!({
            "field": "media",
            "expected": {"media_id": identity(current), "total_bytes": size},
            "actual": chosen.map(|media| serde_json::json!({
                "media_id": identity(&media.location), "total_bytes": media.size
            })),
        })));
    }
    chosen
        .ok_or_else(|| EngineError::NotFound("refreshed origin returned no matching media".into()))
}

pub(crate) fn select_matching_media(
    items: &[MediaSummary],
    current: &FileLocation,
) -> Option<MediaSummary> {
    let id = current.payload_id();
    if let Some(exact) = items.iter().find(|m| m.location.payload_id() == id) {
        return Some(exact.clone());
    }
    match current {
        FileLocation::Document { id, .. } => items
            .iter()
            .find(|m| matches!(m.location, FileLocation::Document { id: mid, .. } if mid == *id))
            .cloned(),
        FileLocation::Photo { id, .. } => items
            .iter()
            .find(|m| matches!(m.location, FileLocation::Photo { id: mid, .. } if mid == *id))
            .cloned(),
        FileLocation::PeerPhoto { peer, big, .. } => items
            .iter()
            .find(|m| {
                matches!(
                    &m.location,
                    FileLocation::PeerPhoto { peer: mp, big: mbig, .. }
                        if mp.id == peer.id && mp.kind == peer.kind && *mbig == *big
                )
            })
            .cloned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_refresh_keeps_the_selected_photo_rendition() {
        let photo = |dc_id, thumb: &str| FileLocation::Photo {
            dc_id,
            id: 17,
            access_hash: i64::from(dc_id),
            file_reference: vec![dc_id as u8],
            thumb_size: thumb.into(),
        };
        let original = photo(2, "x");
        let mut fresh = MediaSummary {
            file_name: None,
            mime_type: None,
            size: None,
            location: photo(4, "x"),
            origin: tdl_protocol::OriginRef::Unknown,
            video_meta: None,
            audio_meta: None,
        };
        let refresh = |media: &MediaSummary, checked| {
            refreshed_download_media(std::slice::from_ref(media), &original, media.size, checked)
        };
        for size in [None, Some(4096)] {
            fresh.size = size;
            fresh.location = photo(4, "x");
            assert_eq!(refresh(&fresh, true).expect("new route"), fresh);
            fresh.location = photo(4, "y");
            assert!(matches!(
                refresh(&fresh, true),
                Err(EngineError::PlanChanged {
                    phase: "execution",
                    ..
                })
            ));
            assert_eq!(refresh(&fresh, false).expect("ordinary fallback"), fresh);
        }
    }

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
