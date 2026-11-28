use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::error::EngineError;

const SNIFF_LIMIT: usize = 4096;

/// Reads up to 4096 prefix bytes from `path` after verifying it is a regular non-symlink file.
pub fn sniff_file_prefix(path: &Path) -> Result<Vec<u8>, EngineError> {
    let p_str = path.display().to_string();
    let meta =
        std::fs::symlink_metadata(path).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(EngineError::UnsafePath(format!(
            "source '{}' must be a regular non-symlink file",
            path.display()
        )));
    }
    let mut file = File::open(path).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
    let mut buf = vec![0u8; SNIFF_LIMIT];
    let mut total = 0usize;
    while total < SNIFF_LIMIT {
        let n = file
            .read(&mut buf[total..])
            .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
        if n == 0 {
            break;
        }
        total += n;
    }
    buf.truncate(total);
    Ok(buf)
}

/// Detects MIME type and preferred leading-dot file extension from magic bytes, falling back
/// to `file_name_hint` only when magic bytes are ambiguous or generic.
pub fn detect_mime_and_ext(
    prefix: &[u8],
    file_name_hint: Option<&str>,
) -> (&'static str, &'static str) {
    // Images
    if prefix.len() >= 3 && prefix[..3] == [0xFF, 0xD8, 0xFF] {
        return ("image/jpeg", ".jpg");
    }
    if prefix.len() >= 8 && prefix[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return ("image/png", ".png");
    }
    if prefix.len() >= 6 && (&prefix[..6] == b"GIF87a" || &prefix[..6] == b"GIF89a") {
        return ("image/gif", ".gif");
    }
    if prefix.len() >= 12 && &prefix[..4] == b"RIFF" && &prefix[8..12] == b"WEBP" {
        return ("image/webp", ".webp");
    }
    if prefix.len() >= 2 && &prefix[..2] == b"BM" && is_plausible_bmp(prefix) {
        return ("image/bmp", ".bmp");
    }
    if prefix.len() >= 4 && (&prefix[..4] == b"II*\x00" || &prefix[..4] == b"MM\x00*") {
        return ("image/tiff", ".tiff");
    }
    if prefix.len() >= 12 && &prefix[4..8] == b"ftyp" {
        let brand = &prefix[8..12];
        if brand == b"avif" || brand == b"avis" {
            return ("image/avif", ".avif");
        }
        if brand == b"heic" || brand == b"heix" || brand == b"mif1" {
            return ("image/heic", ".heic");
        }
        if brand == b"qt  " {
            return ("video/quicktime", ".mov");
        }
        if brand == b"M4A " || brand == b"M4B " || brand == b"M4P " {
            return ("audio/mp4", ".m4a");
        }
        if brand == b"M4V " {
            return ("video/mp4", ".m4v");
        }
        return ("video/mp4", ".mp4");
    }

    // Video / Audio containers
    if prefix.len() >= 4 && prefix[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        if contains_bytes(prefix, b"webm") {
            return ("video/webm", ".webm");
        }
        return ("video/x-matroska", ".mkv");
    }
    if prefix.len() >= 12 && &prefix[..4] == b"RIFF" && &prefix[8..12] == b"AVI " {
        return ("video/x-msvideo", ".avi");
    }
    if prefix.len() >= 12 && &prefix[..4] == b"RIFF" && &prefix[8..12] == b"WAVE" {
        return ("audio/wav", ".wav");
    }
    if prefix.len() >= 4 && &prefix[..4] == b"FLV\x01" {
        return ("video/x-flv", ".flv");
    }
    if prefix.len() >= 4 && &prefix[..4] == b"OggS" {
        return ("audio/ogg", ".ogg");
    }
    if prefix.len() >= 4 && &prefix[..4] == b"fLaC" {
        return ("audio/flac", ".flac");
    }
    if prefix.len() >= 3 && &prefix[..3] == b"ID3" {
        return ("audio/mpeg", ".mp3");
    }
    if prefix.len() >= 2
        && prefix[0] == 0xFF
        && (prefix[1] == 0xFB || prefix[1] == 0xF3 || prefix[1] == 0xF2)
    {
        return ("audio/mpeg", ".mp3");
    }
    if prefix.len() >= 2 && prefix[0] == 0xFF && (prefix[1] == 0xF1 || prefix[1] == 0xF9) {
        return ("audio/aac", ".aac");
    }

    // Documents & Archives
    if prefix.len() >= 5 && &prefix[..5] == b"%PDF-" {
        return ("application/pdf", ".pdf");
    }
    if prefix.len() >= 4
        && (&prefix[..4] == b"PK\x03\x04"
            || &prefix[..4] == b"PK\x05\x06"
            || &prefix[..4] == b"PK\x07\x08")
    {
        return ("application/zip", ".zip");
    }
    if prefix.len() >= 2 && prefix[..2] == [0x1F, 0x8B] {
        return ("application/gzip", ".gz");
    }
    if prefix.len() >= 4 && prefix[..4] == [0x28, 0xB5, 0x2F, 0xFD] {
        return ("application/zstd", ".zst");
    }
    if prefix.len() >= 6 && prefix[..6] == [0xFD, b'7', b'z', b'X', b'Z', 0x00] {
        return ("application/x-xz", ".xz");
    }
    if prefix.len() >= 6 && prefix[..6] == [b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C] {
        return ("application/x-7z-compressed", ".7z");
    }
    if prefix.len() >= 4 && &prefix[..4] == b"Rar!" {
        return ("application/vnd.rar", ".rar");
    }

    // Textual formats & hint fallback
    if let Some(hint) = file_name_hint
        && let Some(ext) = hint.rsplit('.').next()
        && hint.contains('.')
    {
        match ext.to_ascii_lowercase().as_str() {
            "json" => {
                if is_likely_plain_text(prefix) {
                    return ("application/json", ".json");
                }
            }
            "txt" | "log" | "md" => {
                if utf8_sniff_slice(prefix).is_some() {
                    return ("text/plain", ".txt");
                }
            }
            "html" | "htm" => {
                if utf8_sniff_slice(prefix).is_some() {
                    return ("text/html", ".html");
                }
            }
            "svg" if utf8_sniff_slice(prefix).is_some() && contains_bytes(prefix, b"<svg") => {
                return ("image/svg+xml", ".svg");
            }
            _ => {}
        }
    }

    if !prefix.is_empty() && is_likely_plain_text(prefix) {
        let trimmed = trim_ascii_start(prefix);
        if (trimmed.starts_with(b"{") || trimmed.starts_with(b"["))
            && file_name_hint.is_some_and(|h| h.to_ascii_lowercase().ends_with(".json"))
        {
            return ("application/json", ".json");
        }
        return ("text/plain", ".txt");
    }

    ("application/octet-stream", "")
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

pub fn is_image_mime(mime: &str) -> bool {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
        .starts_with("image/")
}

pub fn is_video_mime(mime: &str) -> bool {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
        .starts_with("video/")
}

pub fn is_audio_mime(mime: &str) -> bool {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
        .starts_with("audio/")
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

fn trim_ascii_start(mut b: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = b.split_first() {
        if first.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    b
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
    }
}
