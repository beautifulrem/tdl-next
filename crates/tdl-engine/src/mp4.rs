use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::EngineError;

const MAX_BOXES: usize = 4096;
const MAX_SMALL_BOX_BYTES: usize = 4 * 1024 * 1024;

const VISUAL_FOURCCS: &[[u8; 4]] = &[
    *b"avc1", *b"avc3", *b"hvc1", *b"hev1", *b"mp4v", *b"vp09", *b"av01", *b"dvhe", *b"dvh1",
];

/// Basic metadata extracted from an ISO-BMFF / MP4 video container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mp4Info {
    pub duration_ms: u64,
    pub width: i32,
    pub height: i32,
    pub supports_streaming: bool,
}

#[derive(Debug, Default)]
struct TrackAccum {
    track_dimensions: Option<(i32, i32)>,
    sample_dimensions: Option<(i32, i32)>,
    video: bool,
    mdhd_duration_ms: Option<u64>,
}

#[derive(Debug, Default)]
struct Mp4ParseState {
    boxes_visited: usize,
    mvhd_duration_ms: Option<u64>,
    /// Width, height and media duration of the first usable video track.
    first_video: Option<(i32, i32, u64)>,
}

impl Mp4ParseState {
    fn step_box(&mut self) -> Result<(), EngineError> {
        self.boxes_visited = self.boxes_visited.saturating_add(1);
        if self.boxes_visited > MAX_BOXES {
            return Err(EngineError::InvalidInput(
                "MP4 container exceeds maximum box limit".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct BoxHeader {
    box_type: [u8; 4],
    payload_start: u64,
    box_end: u64,
}

/// Parses ISO-BMFF/MP4 video duration and dimensions from a regular non-symlink file.
pub(crate) fn parse_mp4_info_path(path: &Path) -> Result<Mp4Info, EngineError> {
    let mut file = crate::disk::open_regular_file(path, "MP4 source")?;
    parse_mp4_info(&mut file)
}

/// Parses ISO-BMFF/MP4 video duration and dimensions using streaming `Seek`-based box traversal.
pub(crate) fn parse_mp4_info<R: Read + Seek>(reader: &mut R) -> Result<Mp4Info, EngineError> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    if file_len < 8 {
        return Err(EngineError::InvalidInput(
            "file too small to be a valid MP4 container".to_string(),
        ));
    }
    reader.seek(SeekFrom::Start(0))?;

    let mut state = Mp4ParseState::default();
    let mut pos = 0u64;
    let mut found_moov = false;
    let mut found_mdat = false;
    let mut supports_streaming = false;

    while pos < file_len {
        let Some(hdr) = read_box_header(reader, pos, file_len)? else {
            break;
        };
        state.step_box()?;

        if &hdr.box_type == b"moov" && !found_moov {
            parse_moov(reader, hdr, &mut state)?;
            found_moov = true;
        } else if &hdr.box_type == b"mdat" && hdr.payload_start < hdr.box_end {
            found_mdat = true;
            supports_streaming = found_moov;
        }
        if found_moov && found_mdat {
            break;
        }

        pos = hdr.box_end;
    }

    if !found_moov {
        return Err(EngineError::InvalidInput(
            "MP4 container missing 'moov' atom".to_string(),
        ));
    }

    let (width, height, track_duration_ms) = state.first_video.ok_or_else(|| {
        EngineError::InvalidInput("MP4 container has no valid video track".to_string())
    })?;
    let duration_ms = state
        .mvhd_duration_ms
        .filter(|&d| d > 0)
        .unwrap_or(track_duration_ms);

    Ok(Mp4Info {
        duration_ms,
        width,
        height,
        supports_streaming,
    })
}

fn read_box_header<R: Read + Seek>(
    reader: &mut R,
    pos: u64,
    limit_end: u64,
) -> Result<Option<BoxHeader>, EngineError> {
    let remaining = limit_end.saturating_sub(pos);
    if remaining < 8 {
        return Ok(None);
    }
    reader.seek(SeekFrom::Start(pos))?;
    let mut buf = [0u8; 8];
    reader.read_exact(&mut buf)?;

    let size32 = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let box_type = [buf[4], buf[5], buf[6], buf[7]];

    let (header_len, total_size) = if size32 == 1 {
        if remaining < 16 {
            return Err(EngineError::InvalidInput(
                "truncated extended MP4 box header".to_string(),
            ));
        }
        let mut ext = [0u8; 8];
        reader.read_exact(&mut ext)?;
        let large = u64::from_be_bytes(ext);
        if large < 16 {
            return Err(EngineError::InvalidInput(
                "invalid extended MP4 box size (< 16)".to_string(),
            ));
        }
        (16u64, large)
    } else if size32 == 0 {
        (8u64, remaining)
    } else {
        let sz = u64::from(size32);
        if sz < 8 {
            return Err(EngineError::InvalidInput(format!(
                "invalid MP4 box size {sz} (< 8)"
            )));
        }
        (8u64, sz)
    };

    let payload_start = pos
        .checked_add(header_len)
        .ok_or_else(|| EngineError::InvalidInput("MP4 box header offset overflow".to_string()))?;
    let box_end = pos
        .checked_add(total_size)
        .ok_or_else(|| EngineError::InvalidInput("MP4 box end offset overflow".to_string()))?;
    if box_end > limit_end || box_end < payload_start {
        return Err(EngineError::InvalidInput(
            "MP4 box extends past container boundary".to_string(),
        ));
    }

    Ok(Some(BoxHeader {
        box_type,
        payload_start,
        box_end,
    }))
}

fn read_box_payload<R: Read + Seek>(
    reader: &mut R,
    hdr: &BoxHeader,
) -> Result<Vec<u8>, EngineError> {
    let len_u64 = hdr.box_end.saturating_sub(hdr.payload_start);
    let len = usize::try_from(len_u64).map_err(|_| {
        EngineError::InvalidInput("MP4 metadata box exceeds platform address space".to_string())
    })?;
    if len > MAX_SMALL_BOX_BYTES {
        return Err(EngineError::InvalidInput(
            "MP4 metadata box exceeds safety size cap".to_string(),
        ));
    }
    reader.seek(SeekFrom::Start(hdr.payload_start))?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    Ok(buf)
}

fn walk_child_boxes<R: Read + Seek>(
    reader: &mut R,
    parent: BoxHeader,
    state: &mut Mp4ParseState,
    mut on_box: impl FnMut(&mut R, BoxHeader, &mut Mp4ParseState) -> Result<(), EngineError>,
) -> Result<(), EngineError> {
    let mut pos = parent.payload_start;
    while pos < parent.box_end {
        let Some(hdr) = read_box_header(reader, pos, parent.box_end)? else {
            break;
        };
        state.step_box()?;
        on_box(reader, hdr, state)?;
        pos = hdr.box_end;
    }
    Ok(())
}

fn parse_moov<R: Read + Seek>(
    reader: &mut R,
    parent: BoxHeader,
    state: &mut Mp4ParseState,
) -> Result<(), EngineError> {
    walk_child_boxes(reader, parent, state, |reader, hdr, state| {
        match &hdr.box_type {
            b"mvhd" => {
                let payload = read_box_payload(reader, &hdr)?;
                if let Some(ms) = parse_mvhd_duration_ms(&payload) {
                    state.mvhd_duration_ms = Some(ms);
                }
            }
            b"trak" => {
                let mut track = TrackAccum::default();
                parse_track(reader, hdr, state, &mut track)?;
                if state.first_video.is_none()
                    && track.video
                    && let Some((w, h)) = track.track_dimensions.or(track.sample_dimensions)
                {
                    state.first_video = Some((w, h, track.mdhd_duration_ms.unwrap_or(0)));
                }
            }
            _ => {}
        }
        Ok(())
    })
}

/// Descend only along trak / mdia / minf / stbl. The accepted parent-child
/// pairs bound recursion and prevent unrelated boxes from contributing metadata.
fn parse_track<R: Read + Seek>(
    reader: &mut R,
    parent: BoxHeader,
    state: &mut Mp4ParseState,
    track: &mut TrackAccum,
) -> Result<(), EngineError> {
    walk_child_boxes(reader, parent, state, |reader, hdr, state| {
        match (&parent.box_type, &hdr.box_type) {
            (b"trak", b"mdia") | (b"mdia", b"minf") | (b"minf", b"stbl") => {
                parse_track(reader, hdr, state, track)?;
            }
            (b"trak", b"tkhd") => {
                let data = read_box_payload(reader, &hdr)?;
                if let Some(dims) = parse_tkhd_dimensions(&data) {
                    track.track_dimensions = Some(dims);
                }
            }
            (b"mdia", b"mdhd") => {
                let data = read_box_payload(reader, &hdr)?;
                if let Some(ms) = parse_mvhd_duration_ms(&data) {
                    track.mdhd_duration_ms = Some(ms);
                }
            }
            (b"mdia", b"hdlr") => {
                let data = read_box_payload(reader, &hdr)?;
                track.video |= data.get(8..12) == Some(b"vide");
            }
            (b"stbl", b"stsd") => parse_stsd(&read_box_payload(reader, &hdr)?, track),
            _ => {}
        }
        Ok(())
    })
}

fn parse_mvhd_duration_ms(payload: &[u8]) -> Option<u64> {
    let (timescale, duration) = match payload.first()? {
        0 => {
            let ts = u32::from_be_bytes(payload.get(12..16)?.try_into().ok()?);
            let ticks = u32::from_be_bytes(payload.get(16..20)?.try_into().ok()?);
            if ticks == u32::MAX {
                return None;
            }
            (ts, u64::from(ticks))
        }
        1 => {
            let ts = u32::from_be_bytes(payload.get(20..24)?.try_into().ok()?);
            let ticks = u64::from_be_bytes(payload.get(24..32)?.try_into().ok()?);
            if ticks == u64::MAX {
                return None;
            }
            (ts, ticks)
        }
        _ => return None,
    };
    let ms = (u128::from(duration) * 1_000).checked_div(u128::from(timescale))?;
    Some(u64::try_from(ms).unwrap_or(u64::MAX))
}

fn dimensions(width: [u8; 2], height: [u8; 2]) -> Option<(i32, i32)> {
    let w = i32::from(u16::from_be_bytes(width));
    let h = i32::from(u16::from_be_bytes(height));
    (w > 0 && h > 0).then_some((w, h))
}

fn parse_tkhd_dimensions(payload: &[u8]) -> Option<(i32, i32)> {
    // Read the integer halves of two complete 16.16 fixed-point fields.
    let fields = match payload.first()? {
        0 => payload.get(76..84)?,
        1 => payload.get(88..96)?,
        _ => return None,
    };
    dimensions([fields[0], fields[1]], [fields[4], fields[5]])
}

fn parse_stsd(payload: &[u8], track: &mut TrackAccum) {
    let Some((header, mut entries)) = payload.split_first_chunk::<8>() else {
        return;
    };
    let entry_count = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    for _ in 0..entry_count.min(16) {
        let Some(header) = entries.first_chunk::<8>() else {
            break;
        };
        let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if size < 8 || size > entries.len() {
            break;
        }
        if VISUAL_FOURCCS.iter().any(|codec| codec == &header[4..]) {
            track.video = true;
            if let Some(&[w1, w2, h1, h2]) = entries[..size].get(32..36)
                && let Some(dims) = dimensions([w1, w2], [h1, h2])
            {
                track.sample_dimensions = Some(dims);
            }
            break;
        }
        entries = &entries[size..];
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use proptest::prelude::*;
    use tdl_testkit::mp4::{make_box, synthetic_mp4};

    use super::*;

    #[test]
    fn duration_scales_before_saturating_and_preserves_unknown_values() {
        let mut header = [0; 32];
        header[0] = 1;
        for (scale, duration, expected) in [
            (1000_u32, u64::MAX / 1000 + 1, Some(u64::MAX / 1000 + 1)),
            (1, u64::MAX - 1, Some(u64::MAX)),
            (1000, u64::MAX, None),
            (0, 10, None),
        ] {
            header[20..24].copy_from_slice(&scale.to_be_bytes());
            header[24..32].copy_from_slice(&duration.to_be_bytes());
            assert_eq!(parse_mvhd_duration_ms(&header), expected);
        }
    }

    #[test]
    fn missing_track_dimensions_use_the_visual_sample_in_the_correct_container() {
        let mut data = synthetic_mp4(640, 360, 1_000, 7_500, b"avc1", true);
        for (tag, len) in [(b"tkhd", 84), (b"mvhd", 100)] {
            let start = data.windows(4).position(|s| s == tag).expect("box") + 4;
            data[start..start + len].fill(0);
        }
        let info = parse_mp4_info(&mut Cursor::new(&data)).expect("stsd and mdhd");
        assert_eq!(
            (info.width, info.height, info.duration_ms),
            (640, 360, 7_500)
        );
        let pos = data.windows(4).position(|s| s == b"stbl").expect("stbl");
        data[pos..pos + 4].copy_from_slice(b"free");
        assert!(parse_mp4_info(&mut Cursor::new(data)).is_err());
    }

    #[test]
    fn parses_synthetic_h264_and_hevc_mp4_metadata() {
        for (width, height, timescale, duration, codec, duration_ms) in [
            (1920, 1080, 1000, 12_500, b"avc1", 12_500),
            (1280, 720, 90_000, 270_000, b"hvc1", 3000),
        ] {
            let data = synthetic_mp4(width, height, timescale, duration, codec, true);
            let info = parse_mp4_info(&mut Cursor::new(data)).expect("video");
            assert_eq!(
                info,
                Mp4Info {
                    supports_streaming: false,
                    duration_ms,
                    width: width.into(),
                    height: height.into(),
                }
            );
        }
    }

    #[test]
    fn parses_v1_64bit_mvhd_and_tkhd_and_rejects_audio_only_or_corrupt() {
        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isom");
        // mvhd v1
        let mut mvhd_v1 = vec![0u8; 32];
        mvhd_v1[0] = 1;
        mvhd_v1[20..24].copy_from_slice(&1000u32.to_be_bytes());
        mvhd_v1[24..32].copy_from_slice(&45_000u64.to_be_bytes());
        let mvhd = make_box(b"mvhd", &mvhd_v1);

        // tkhd v1
        let mut tkhd_v1 = vec![0u8; 96];
        tkhd_v1[0] = 1;
        tkhd_v1[88..92].copy_from_slice(&(640u32 << 16).to_be_bytes());
        tkhd_v1[92..96].copy_from_slice(&(480u32 << 16).to_be_bytes());
        let tkhd = make_box(b"tkhd", &tkhd_v1);

        let mut hdlr_p = vec![0u8; 24];
        hdlr_p[8..12].copy_from_slice(b"vide");
        let mdia = make_box(b"mdia", &make_box(b"hdlr", &hdlr_p));
        let trak = make_box(b"trak", &[tkhd, mdia].concat());
        let moov = make_box(b"moov", &[mvhd, trak].concat());
        let full = [ftyp.clone(), moov].concat();
        let fast_start = [full.clone(), make_box(b"mdat", &[1])].concat();
        assert!(
            parse_mp4_info(&mut Cursor::new(fast_start))
                .expect("fast start")
                .supports_streaming
        );
        let info = parse_mp4_info(&mut Cursor::new(full)).expect("v1 mp4");
        assert_eq!(
            info,
            Mp4Info {
                supports_streaming: false,
                duration_ms: 45_000,
                width: 640,
                height: 480
            }
        );

        // Audio-only (soun) should be rejected as non-video
        let mut soun_hdlr = vec![0u8; 24];
        soun_hdlr[8..12].copy_from_slice(b"soun");
        let audio_moov = make_box(
            b"moov",
            &make_box(b"trak", &make_box(b"mdia", &make_box(b"hdlr", &soun_hdlr))),
        );
        assert!(parse_mp4_info(&mut Cursor::new([ftyp, audio_moov].concat())).is_err());

        // Self-referential / zero-size loop box bounded
        let mut bad_box = vec![0u8; 16];
        bad_box[0..4].copy_from_slice(&4u32.to_be_bytes());
        bad_box[4..8].copy_from_slice(b"moov");
        assert!(parse_mp4_info(&mut Cursor::new(bad_box)).is_err());
    }

    proptest! {
        #[test]
        fn mp4_parser_never_panics_on_arbitrary_bytes(data in proptest::collection::vec(any::<u8>(), 0..2048)) {
            let mut cur = Cursor::new(data);
            let _ = parse_mp4_info(&mut cur);
        }

        #[test]
        fn mp4_parser_roundtrips_arbitrary_valid_dims(
            w in 16u16..3840,
            h in 16u16..2160,
            secs in 1u32..3600,
        ) {
            let bytes = synthetic_mp4(w, h, 1000, secs * 1000, b"avc1", true);
            let info = parse_mp4_info(&mut Cursor::new(bytes)).expect("valid mp4");
            prop_assert_eq!(info.width, i32::from(w));
            prop_assert_eq!(info.height, i32::from(h));
            prop_assert_eq!(info.duration_ms, u64::from(secs) * 1000);
        }
    }
}
