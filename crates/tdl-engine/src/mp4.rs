use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::EngineError;

const MAX_DEPTH: usize = 16;
const MAX_BOXES: usize = 4096;
const MAX_SMALL_BOX_BYTES: usize = 4 * 1024 * 1024;

const VISUAL_FOURCCS: &[[u8; 4]] = &[
    *b"avc1", *b"avc3", *b"hvc1", *b"hev1", *b"mp4v", *b"vp09", *b"av01", *b"dvhe", *b"dvh1",
];

/// Basic metadata extracted from an ISO-BMFF / MP4 video container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp4Info {
    pub duration_ms: u64,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Default)]
struct TrackAccum {
    tkhd_width: i32,
    tkhd_height: i32,
    stsd_width: i32,
    stsd_height: i32,
    is_video_handler: bool,
    has_visual_codec: bool,
    mdhd_duration_ms: Option<u64>,
}

impl TrackAccum {
    fn resolved_dims(&self) -> Option<(i32, i32)> {
        if self.tkhd_width > 0 && self.tkhd_height > 0 {
            Some((self.tkhd_width, self.tkhd_height))
        } else if self.stsd_width > 0 && self.stsd_height > 0 {
            Some((self.stsd_width, self.stsd_height))
        } else {
            None
        }
    }

    fn is_video(&self) -> bool {
        self.is_video_handler || self.has_visual_codec
    }
}

#[derive(Debug, Default)]
struct Mp4ParseState {
    boxes_visited: usize,
    mvhd_duration_ms: Option<u64>,
    tracks: Vec<TrackAccum>,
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
pub fn parse_mp4_info_path(path: &Path) -> Result<Mp4Info, EngineError> {
    let p_str = path.display().to_string();
    let meta =
        std::fs::symlink_metadata(path).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(EngineError::UnsafePath(format!(
            "MP4 source '{}' must be a regular non-symlink file",
            path.display()
        )));
    }
    let mut file = File::open(path).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
    parse_mp4_info(&mut file)
}

/// Parses ISO-BMFF/MP4 video duration and dimensions using streaming `Seek`-based box traversal.
pub fn parse_mp4_info<R: Read + Seek>(reader: &mut R) -> Result<Mp4Info, EngineError> {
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

    while pos < file_len {
        let Some(hdr) = read_box_header(reader, pos, file_len)? else {
            break;
        };
        state.step_box()?;

        if &hdr.box_type == b"moov" {
            found_moov = true;
            parse_moov(reader, hdr.payload_start, hdr.box_end, 1, &mut state)?;
            break;
        }

        pos = hdr.box_end;
    }

    if !found_moov {
        return Err(EngineError::InvalidInput(
            "MP4 container missing 'moov' atom".to_string(),
        ));
    }

    let video_track = state
        .tracks
        .iter()
        .find(|t| t.is_video() && t.resolved_dims().is_some())
        .ok_or_else(|| {
            EngineError::InvalidInput("MP4 container has no valid video track".to_string())
        })?;

    let (width, height) = video_track
        .resolved_dims()
        .ok_or_else(|| EngineError::InvalidInput("MP4 video track missing dimensions".into()))?;
    let duration_ms = state
        .mvhd_duration_ms
        .filter(|&d| d > 0)
        .or(video_track.mdhd_duration_ms)
        .unwrap_or(0);

    Ok(Mp4Info {
        duration_ms,
        width,
        height,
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

fn parse_moov<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    depth: usize,
    state: &mut Mp4ParseState,
) -> Result<(), EngineError> {
    if depth > MAX_DEPTH {
        return Err(EngineError::InvalidInput(
            "MP4 container exceeds maximum nesting depth".to_string(),
        ));
    }
    let mut pos = start;
    while pos < end {
        let Some(hdr) = read_box_header(reader, pos, end)? else {
            break;
        };
        state.step_box()?;

        match &hdr.box_type {
            b"mvhd" => {
                let payload = read_box_payload(reader, &hdr)?;
                if let Some(ms) = parse_mvhd_duration_ms(&payload)? {
                    state.mvhd_duration_ms = Some(ms);
                }
            }
            b"trak" => {
                let mut track = TrackAccum::default();
                parse_trak(
                    reader,
                    hdr.payload_start,
                    hdr.box_end,
                    depth + 1,
                    state,
                    &mut track,
                )?;
                state.tracks.push(track);
            }
            _ => {}
        }

        pos = hdr.box_end;
    }
    Ok(())
}

fn parse_trak<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    depth: usize,
    state: &mut Mp4ParseState,
    track: &mut TrackAccum,
) -> Result<(), EngineError> {
    if depth > MAX_DEPTH {
        return Err(EngineError::InvalidInput(
            "MP4 container exceeds maximum nesting depth".to_string(),
        ));
    }
    let mut pos = start;
    while pos < end {
        let Some(hdr) = read_box_header(reader, pos, end)? else {
            break;
        };
        state.step_box()?;

        match &hdr.box_type {
            b"tkhd" => {
                let payload = read_box_payload(reader, &hdr)?;
                if let Some((w, h)) = parse_tkhd_dimensions(&payload)? {
                    track.tkhd_width = w;
                    track.tkhd_height = h;
                }
            }
            b"mdia" => {
                parse_mdia(
                    reader,
                    hdr.payload_start,
                    hdr.box_end,
                    depth + 1,
                    state,
                    track,
                )?;
            }
            _ => {}
        }

        pos = hdr.box_end;
    }
    Ok(())
}

fn parse_mdia<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    depth: usize,
    state: &mut Mp4ParseState,
    track: &mut TrackAccum,
) -> Result<(), EngineError> {
    if depth > MAX_DEPTH {
        return Err(EngineError::InvalidInput(
            "MP4 container exceeds maximum nesting depth".to_string(),
        ));
    }
    let mut pos = start;
    while pos < end {
        let Some(hdr) = read_box_header(reader, pos, end)? else {
            break;
        };
        state.step_box()?;

        match &hdr.box_type {
            b"mdhd" => {
                let payload = read_box_payload(reader, &hdr)?;
                if let Some(ms) = parse_mvhd_duration_ms(&payload)? {
                    track.mdhd_duration_ms = Some(ms);
                }
            }
            b"hdlr" => {
                let payload = read_box_payload(reader, &hdr)?;
                if payload.len() >= 12 && &payload[8..12] == b"vide" {
                    track.is_video_handler = true;
                }
            }
            b"minf" => {
                parse_minf(
                    reader,
                    hdr.payload_start,
                    hdr.box_end,
                    depth + 1,
                    state,
                    track,
                )?;
            }
            _ => {}
        }

        pos = hdr.box_end;
    }
    Ok(())
}

fn parse_minf<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    depth: usize,
    state: &mut Mp4ParseState,
    track: &mut TrackAccum,
) -> Result<(), EngineError> {
    if depth > MAX_DEPTH {
        return Err(EngineError::InvalidInput(
            "MP4 container exceeds maximum nesting depth".to_string(),
        ));
    }
    let mut pos = start;
    while pos < end {
        let Some(hdr) = read_box_header(reader, pos, end)? else {
            break;
        };
        state.step_box()?;

        if &hdr.box_type == b"stbl" {
            parse_stbl(
                reader,
                hdr.payload_start,
                hdr.box_end,
                depth + 1,
                state,
                track,
            )?;
        }

        pos = hdr.box_end;
    }
    Ok(())
}

fn parse_stbl<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    depth: usize,
    state: &mut Mp4ParseState,
    track: &mut TrackAccum,
) -> Result<(), EngineError> {
    if depth > MAX_DEPTH {
        return Err(EngineError::InvalidInput(
            "MP4 container exceeds maximum nesting depth".to_string(),
        ));
    }
    let mut pos = start;
    while pos < end {
        let Some(hdr) = read_box_header(reader, pos, end)? else {
            break;
        };
        state.step_box()?;

        if &hdr.box_type == b"stsd" {
            let payload = read_box_payload(reader, &hdr)?;
            parse_stsd(&payload, track)?;
        }

        pos = hdr.box_end;
    }
    Ok(())
}

fn parse_mvhd_duration_ms(payload: &[u8]) -> Result<Option<u64>, EngineError> {
    if payload.len() < 4 {
        return Ok(None);
    }
    let version = payload[0];
    let (timescale, duration) = match version {
        0 => {
            if payload.len() < 20 {
                return Ok(None);
            }
            let ts = u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]);
            let dur = u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]);
            (u64::from(ts), u64::from(dur))
        }
        1 => {
            if payload.len() < 32 {
                return Ok(None);
            }
            let ts = u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]);
            let dur = u64::from_be_bytes([
                payload[24],
                payload[25],
                payload[26],
                payload[27],
                payload[28],
                payload[29],
                payload[30],
                payload[31],
            ]);
            (u64::from(ts), dur)
        }
        _ => return Ok(None),
    };

    if timescale == 0 {
        return Ok(None);
    }
    let ms = duration
        .checked_mul(1000)
        .map(|v| v / timescale)
        .unwrap_or_else(|| (duration / timescale).saturating_mul(1000));
    Ok(Some(ms))
}

fn parse_tkhd_dimensions(payload: &[u8]) -> Result<Option<(i32, i32)>, EngineError> {
    if payload.len() < 4 {
        return Ok(None);
    }
    let version = payload[0];
    let offset = match version {
        0 => 76usize,
        1 => 88usize,
        _ => return Ok(None),
    };
    if payload.len() < offset + 8 {
        return Ok(None);
    }
    let w_fixed = u32::from_be_bytes([
        payload[offset],
        payload[offset + 1],
        payload[offset + 2],
        payload[offset + 3],
    ]);
    let h_fixed = u32::from_be_bytes([
        payload[offset + 4],
        payload[offset + 5],
        payload[offset + 6],
        payload[offset + 7],
    ]);
    let w = i32::try_from(w_fixed >> 16).unwrap_or(0);
    let h = i32::try_from(h_fixed >> 16).unwrap_or(0);
    if w > 0 && h > 0 {
        Ok(Some((w, h)))
    } else {
        Ok(None)
    }
}

fn parse_stsd(payload: &[u8], track: &mut TrackAccum) -> Result<(), EngineError> {
    if payload.len() < 16 {
        return Ok(());
    }
    let entry_count = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    if entry_count == 0 {
        return Ok(());
    }
    let mut pos = 8usize;
    let max_entries = entry_count.min(16);
    for _ in 0..max_entries {
        if pos + 8 > payload.len() {
            break;
        }
        let entry_size = u32::from_be_bytes([
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ]) as usize;
        if entry_size < 8 || pos.saturating_add(entry_size) > payload.len() {
            break;
        }
        let fourcc = [
            payload[pos + 4],
            payload[pos + 5],
            payload[pos + 6],
            payload[pos + 7],
        ];
        if VISUAL_FOURCCS.contains(&fourcc) {
            track.has_visual_codec = true;
            if pos + 36 <= payload.len() {
                let w = u16::from_be_bytes([payload[pos + 32], payload[pos + 33]]);
                let h = u16::from_be_bytes([payload[pos + 34], payload[pos + 35]]);
                if w > 0 && h > 0 {
                    track.stsd_width = i32::from(w);
                    track.stsd_height = i32::from(h);
                }
            }
            break;
        }
        pos += entry_size;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use proptest::prelude::*;

    use super::*;

    fn make_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        out
    }

    pub(crate) fn build_synthetic_mp4(
        width: u16,
        height: u16,
        timescale: u32,
        duration: u32,
        fourcc: &[u8; 4],
    ) -> Vec<u8> {
        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2avc1mp41");

        // mvhd v0
        let mut mvhd_payload = vec![0u8; 100];
        mvhd_payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        mvhd_payload[16..20].copy_from_slice(&duration.to_be_bytes());
        let mvhd = make_box(b"mvhd", &mvhd_payload);

        // tkhd v0
        let mut tkhd_payload = vec![0u8; 84];
        tkhd_payload[76..80].copy_from_slice(&u32::from(width).wrapping_shl(16).to_be_bytes());
        tkhd_payload[80..84].copy_from_slice(&u32::from(height).wrapping_shl(16).to_be_bytes());
        let tkhd = make_box(b"tkhd", &tkhd_payload);

        // mdhd v0
        let mut mdhd_payload = vec![0u8; 24];
        mdhd_payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        mdhd_payload[16..20].copy_from_slice(&duration.to_be_bytes());
        let mdhd = make_box(b"mdhd", &mdhd_payload);

        // hdlr
        let mut hdlr_payload = vec![0u8; 24];
        hdlr_payload[8..12].copy_from_slice(b"vide");
        let hdlr = make_box(b"hdlr", &hdlr_payload);

        // stsd visual sample entry
        let mut sample_entry = vec![0u8; 78];
        sample_entry[24..26].copy_from_slice(&width.to_be_bytes());
        sample_entry[26..28].copy_from_slice(&height.to_be_bytes());
        let sample_box = make_box(fourcc, &sample_entry);
        let mut stsd_payload = vec![0u8; 8];
        stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_payload.extend_from_slice(&sample_box);
        let stsd = make_box(b"stsd", &stsd_payload);

        let stbl = make_box(b"stbl", &stsd);
        let minf = make_box(b"minf", &stbl);
        let mut mdia_inner = Vec::new();
        mdia_inner.extend_from_slice(&mdhd);
        mdia_inner.extend_from_slice(&hdlr);
        mdia_inner.extend_from_slice(&minf);
        let mdia = make_box(b"mdia", &mdia_inner);

        let mut trak_inner = Vec::new();
        trak_inner.extend_from_slice(&tkhd);
        trak_inner.extend_from_slice(&mdia);
        let trak = make_box(b"trak", &trak_inner);

        let mut moov_inner = Vec::new();
        moov_inner.extend_from_slice(&mvhd);
        moov_inner.extend_from_slice(&trak);
        let moov = make_box(b"moov", &moov_inner);

        let mdat = make_box(b"mdat", &[0xde, 0xad, 0xbe, 0xef]);

        let mut full = Vec::new();
        full.extend_from_slice(&ftyp);
        full.extend_from_slice(&mdat);
        full.extend_from_slice(&moov);
        full
    }

    #[test]
    fn parses_synthetic_h264_and_hevc_mp4_metadata() {
        let mp4 = build_synthetic_mp4(1920, 1080, 1000, 12_500, b"avc1");
        let mut cur = Cursor::new(mp4);
        let info = parse_mp4_info(&mut cur).expect("parse h264");
        assert_eq!(
            info,
            Mp4Info {
                duration_ms: 12_500,
                width: 1920,
                height: 1080,
            }
        );

        let hevc = build_synthetic_mp4(1280, 720, 90_000, 270_000, b"hvc1");
        let mut cur2 = Cursor::new(hevc);
        let info2 = parse_mp4_info(&mut cur2).expect("parse hevc");
        assert_eq!(
            info2,
            Mp4Info {
                duration_ms: 3000,
                width: 1280,
                height: 720,
            }
        );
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
        let info = parse_mp4_info(&mut Cursor::new(full)).expect("v1 mp4");
        assert_eq!(
            info,
            Mp4Info {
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
            let bytes = build_synthetic_mp4(w, h, 1000, secs * 1000, b"avc1");
            let info = parse_mp4_info(&mut Cursor::new(bytes)).expect("valid mp4");
            prop_assert_eq!(info.width, i32::from(w));
            prop_assert_eq!(info.height, i32::from(h));
            prop_assert_eq!(info.duration_ms, u64::from(secs) * 1000);
        }
    }
}
