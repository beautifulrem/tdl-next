use std::io::Read;
use std::path::Path;

use crate::error::EngineError;

const SNIFF_LIMIT: usize = 4096;

/// Reads up to 4096 prefix bytes from `path` after verifying it is a regular non-symlink file.
pub(crate) fn sniff_file_prefix(path: &Path) -> Result<Vec<u8>, EngineError> {
    let p_str = path.display().to_string();
    let mut file = crate::disk::open_regular_file(path, "source")?;
    let mut buf = vec![0u8; SNIFF_LIMIT];
    let mut total = 0usize;
    while total < SNIFF_LIMIT {
        let n = match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(EngineError::from_io_with_path(&p_str, e)),
        };
        total += n;
    }
    buf.truncate(total);
    Ok(buf)
}

const MAGIC_PREFIXES: &[(&[u8], (&str, &str))] = &[
    (&[0xFF, 0xD8, 0xFF], ("image/jpeg", ".jpg")),
    (
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        ("image/png", ".png"),
    ),
    (b"GIF87a", ("image/gif", ".gif")),
    (b"GIF89a", ("image/gif", ".gif")),
    (b"II*\x00", ("image/tiff", ".tiff")),
    (b"MM\x00*", ("image/tiff", ".tiff")),
    (b"FLV\x01", ("video/x-flv", ".flv")),
    (b"OggS", ("audio/ogg", ".ogg")),
    (b"fLaC", ("audio/flac", ".flac")),
    (b"ID3", ("audio/mpeg", ".mp3")),
    (b"%PDF-", ("application/pdf", ".pdf")),
    (b"PK\x03\x04", ("application/zip", ".zip")),
    (b"PK\x05\x06", ("application/zip", ".zip")),
    (b"PK\x07\x08", ("application/zip", ".zip")),
    (&[0x1F, 0x8B], ("application/gzip", ".gz")),
    (&[0x28, 0xB5, 0x2F, 0xFD], ("application/zstd", ".zst")),
    (
        &[0xFD, b'7', b'z', b'X', b'Z', 0x00],
        ("application/x-xz", ".xz"),
    ),
    (
        &[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C],
        ("application/x-7z-compressed", ".7z"),
    ),
    (b"Rar!", ("application/vnd.rar", ".rar")),
];

/// Detects MIME type and preferred leading-dot file extension from magic bytes, falling back
/// to `file_name_hint` only when magic bytes are ambiguous or generic.
pub(crate) fn detect_mime_and_ext(
    prefix: &[u8],
    file_name_hint: Option<&str>,
) -> (&'static str, &'static str) {
    for &(magic, hit) in MAGIC_PREFIXES {
        if prefix.starts_with(magic) {
            return hit;
        }
    }
    if prefix.len() >= 12 && prefix.starts_with(b"RIFF") {
        match &prefix[8..12] {
            b"WEBP" => return ("image/webp", ".webp"),
            b"AVI " => return ("video/x-msvideo", ".avi"),
            b"WAVE" => return ("audio/wav", ".wav"),
            _ => {}
        }
    }
    if prefix.starts_with(b"BM") && is_plausible_bmp(prefix) {
        return ("image/bmp", ".bmp");
    }
    if prefix.len() >= 12 && &prefix[4..8] == b"ftyp" {
        return match &prefix[8..12] {
            b"avif" | b"avis" => ("image/avif", ".avif"),
            b"heic" | b"heix" | b"mif1" => ("image/heic", ".heic"),
            b"qt  " => ("video/quicktime", ".mov"),
            b"M4A " | b"M4B " | b"M4P " => ("audio/mp4", ".m4a"),
            b"M4V " => ("video/mp4", ".m4v"),
            _ => ("video/mp4", ".mp4"),
        };
    }
    if prefix.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return if contains_bytes(prefix, b"webm") {
            ("video/webm", ".webm")
        } else {
            ("video/x-matroska", ".mkv")
        };
    }
    if let [0xFF, b, ..] = prefix {
        match b {
            0xFB | 0xF3 | 0xF2 => return ("audio/mpeg", ".mp3"),
            0xF1 | 0xF9 => return ("audio/aac", ".aac"),
            _ => {}
        }
    }

    // Textual formats & hint fallback (reject NUL / binary control bytes).
    if is_likely_plain_text(prefix) {
        return text_type(file_name_hint, contains_bytes(prefix, b"<svg"));
    }

    ("application/octet-stream", "")
}

/// Maps a text payload's file-name hint to its detected `(mime, dot-ext)` pair; falls back to
/// generic plain text when the hint names no recognized text format.
pub(super) fn text_type(
    file_name_hint: Option<&str>,
    has_svg: bool,
) -> (&'static str, &'static str) {
    if let Some((_, ext)) = file_name_hint.and_then(|h| h.rsplit_once('.')) {
        match ext.to_ascii_lowercase().as_str() {
            "json" => return ("application/json", ".json"),
            "txt" => return ("text/plain", ".txt"),
            "log" => return ("text/plain", ".log"),
            "md" => return ("text/markdown", ".md"),
            "html" | "htm" => return ("text/html", ".html"),
            "svg" if has_svg => return ("image/svg+xml", ".svg"),
            _ => {}
        }
    }
    ("text/plain", ".txt")
}

/// Extensions that `detect_mime_and_ext` can produce, excluding the leading dot.
pub(super) fn is_rewrite_extension(ext: &str) -> bool {
    matches!(
        ext,
        "webp"
            | "avi"
            | "wav"
            | "bmp"
            | "avif"
            | "heic"
            | "mov"
            | "m4a"
            | "m4v"
            | "mp4"
            | "webm"
            | "mkv"
            | "aac"
            | "json"
            | "txt"
            | "log"
            | "md"
            | "html"
            | "svg"
    ) || MAGIC_PREFIXES
        .iter()
        .any(|(_, (_, suffix))| suffix.strip_prefix('.') == Some(ext))
}

/// Maps a known MIME type to a preferred leading-dot extension.
pub fn ext_for_mime(mime: &str) -> &'static str {
    let base = mime.split(';').next().unwrap_or(mime).trim();
    match base.to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/bmp" => ".bmp",
        "image/tiff" => ".tiff",
        "image/avif" => ".avif",
        "image/heic" => ".heic",
        "image/svg+xml" => ".svg",
        "video/mp4" => ".mp4",
        "video/quicktime" => ".mov",
        "video/webm" => ".webm",
        "video/x-matroska" => ".mkv",
        "video/x-msvideo" => ".avi",
        "video/x-flv" => ".flv",
        "audio/mp4" | "audio/x-m4a" => ".m4a",
        "audio/mpeg" => ".mp3",
        "audio/ogg" => ".ogg",
        "audio/flac" => ".flac",
        "audio/wav" | "audio/x-wav" => ".wav",
        "audio/aac" => ".aac",
        "application/pdf" => ".pdf",
        "application/zip" => ".zip",
        "application/gzip" => ".gz",
        "application/zstd" => ".zst",
        "application/x-xz" => ".xz",
        "application/x-7z-compressed" => ".7z",
        "application/vnd.rar" => ".rar",
        "application/json" => ".json",
        "text/plain" => ".txt",
        "text/html" => ".html",
        _ => "",
    }
}

fn mime_has_prefix(mime: &str, prefix: &str) -> bool {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
        .starts_with(prefix)
}

pub(crate) fn is_image_mime(mime: &str) -> bool {
    mime_has_prefix(mime, "image/")
}

pub(crate) fn is_video_mime(mime: &str) -> bool {
    mime_has_prefix(mime, "video/")
}

pub(crate) fn is_audio_mime(mime: &str) -> bool {
    mime_has_prefix(mime, "audio/")
}

fn is_plausible_bmp(prefix: &[u8]) -> bool {
    if prefix.len() < 14 {
        return false;
    }
    // BMP header bytes 6..10 are reserved (typically 0), pixel offset at 10..14 >= 14.
    let pixel_offset = u32::from_le_bytes([prefix[10], prefix[11], prefix[12], prefix[13]]);
    (14..4096).contains(&pixel_offset)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn utf8_sniff_slice(prefix: &[u8]) -> Option<&str> {
    match std::str::from_utf8(prefix) {
        Ok(s) => Some(s),
        Err(err) if prefix.len() == SNIFF_LIMIT && err.error_len().is_none() => {
            std::str::from_utf8(&prefix[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

fn is_likely_plain_text(prefix: &[u8]) -> bool {
    let Some(s) = utf8_sniff_slice(prefix) else {
        return false;
    };
    !s.is_empty()
        && !s
            .chars()
            .any(|c| c == '\0' || (c.is_control() && !matches!(c, '\n' | '\r' | '\t')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_media_and_archive_signatures() {
        assert_eq!(
            detect_mime_and_ext(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10], Some("photo.bin")),
            ("image/jpeg", ".jpg")
        );
        assert_eq!(
            detect_mime_and_ext(
                &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0],
                Some("photo.bin")
            ),
            ("image/png", ".png")
        );
        assert_eq!(
            detect_mime_and_ext(b"RIFF\x24\x00\x00\x00WEBP", None),
            ("image/webp", ".webp")
        );
        assert_eq!(
            detect_mime_and_ext(b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00", None),
            ("video/mp4", ".mp4")
        );
        assert_eq!(
            detect_mime_and_ext(b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00", None),
            ("audio/mp4", ".m4a")
        );
        assert_eq!(
            detect_mime_and_ext(b"%PDF-1.7\n", None),
            ("application/pdf", ".pdf")
        );
        assert_eq!(
            detect_mime_and_ext(b"ID3\x04\x00\x00", None),
            ("audio/mpeg", ".mp3")
        );
        assert_eq!(
            detect_mime_and_ext(b"hello world\n", Some("note.txt")),
            ("text/plain", ".txt")
        );
        assert_eq!(
            detect_mime_and_ext(&[0x00, 0x01, 0x02, 0x03], None),
            ("application/octet-stream", "")
        );
    }

    #[test]
    fn handles_utf8_split_at_sniff_limit_and_rejects_binary_json_hint() {
        // 3-byte CJK character '中' = [0xE4, 0xB8, 0xAD] straddling byte 4096
        let mut split_buf = vec![b'a'; SNIFF_LIMIT - 2];
        split_buf.extend_from_slice(&[0xE4, 0xB8]);
        assert_eq!(split_buf.len(), SNIFF_LIMIT);
        assert_eq!(
            detect_mime_and_ext(&split_buf, Some("notes.txt")),
            ("text/plain", ".txt")
        );
        assert_eq!(
            detect_mime_and_ext(&split_buf, None),
            ("text/plain", ".txt")
        );

        // Binary bytes with .json hint must NOT classify as application/json
        assert_eq!(
            detect_mime_and_ext(&[0x00, 0x01, 0x02, 0xFF, 0xFE], Some("evil.json")),
            ("application/octet-stream", "")
        );
        assert_eq!(
            detect_mime_and_ext(&[0x00, b'{', b'}'], Some("nul.json")),
            ("application/octet-stream", "")
        );
        assert_eq!(
            detect_mime_and_ext(br#"{"ok":true}"#, Some("good.json")),
            ("application/json", ".json")
        );
        // Binary/NUL bytes with .txt / .html hint must NOT classify as text
        assert_eq!(
            detect_mime_and_ext(b"abc\x00def", Some("binary.txt")),
            ("application/octet-stream", "")
        );
        assert_eq!(
            detect_mime_and_ext(b"<html>\x00</html>", Some("binary.html")),
            ("application/octet-stream", "")
        );
    }
}
