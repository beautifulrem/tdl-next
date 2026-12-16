//! Small ISO-BMFF fixtures shared by metadata and upload tests.

pub fn make_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let len = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(payload);
    out
}

pub fn synthetic_mp4(
    width: u16,
    height: u16,
    timescale: u32,
    duration: u32,
    fourcc: &[u8; 4],
    include_media_header: bool,
) -> Vec<u8> {
    let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2avc1mp41");

    let header = |len| {
        let mut data = vec![0; len];
        data[12..16].copy_from_slice(&timescale.to_be_bytes());
        data[16..20].copy_from_slice(&duration.to_be_bytes());
        data
    };
    let mvhd = make_box(b"mvhd", &header(100));

    // tkhd v0
    let mut tkhd_payload = vec![0u8; 84];
    tkhd_payload[76..80].copy_from_slice(&u32::from(width).wrapping_shl(16).to_be_bytes());
    tkhd_payload[80..84].copy_from_slice(&u32::from(height).wrapping_shl(16).to_be_bytes());
    let tkhd = make_box(b"tkhd", &tkhd_payload);

    let mdhd = if include_media_header {
        make_box(b"mdhd", &header(24))
    } else {
        Vec::new()
    };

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
    let mdia = make_box(b"mdia", &[mdhd, hdlr, minf].concat());
    let trak = make_box(b"trak", &[tkhd, mdia].concat());
    let moov = make_box(b"moov", &[mvhd, trak].concat());
    let mdat = make_box(b"mdat", &[0xde, 0xad, 0xbe, 0xef]);
    [ftyp, mdat, moov].concat()
}
