use http::HeaderValue;
use tdl_core::is_bidi_control;

const MAX_DISPOSITION_FILENAME_BYTES: usize = 255;

/// RFC 5987 §3.2.1 `attr-char`: ASCII alphanumerics plus `!#$&+-.^_`|~`.
fn is_rfc5987_attr_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

fn encode_rfc5987(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if is_rfc5987_attr_char(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn cap_filename_utf8(name: String, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name;
    }
    if let Some(dot_idx) = name.rfind('.') {
        let ext = &name[dot_idx..];
        if dot_idx > 0 && ext.len() > 1 && ext.len() <= 16 && ext.len() < max_bytes {
            let stem_budget = max_bytes - ext.len();
            let raw_stem = &name[..dot_idx];
            let stem = &raw_stem[..raw_stem.floor_char_boundary(stem_budget)];
            if !stem.is_empty() {
                return format!("{stem}{ext}");
            }
        }
    }
    let truncated = name[..name.floor_char_boundary(max_bytes)].trim();
    if truncated.is_empty() || truncated == "." || truncated == ".." {
        "download.bin".to_string()
    } else {
        truncated.to_string()
    }
}

/// Sanitizes a raw filename before embedding into `Content-Disposition` or `filename*=`.
///
/// Discards anything starting at `\r`, `\n`, or `\0` (preventing CRLF response splitting and
/// injected header names), strips Unicode Bidi format controls (`\u{200E}`, `\u{200F}`,
/// `\u{202A}..=\u{202E}`, `\u{2066}..=\u{2069}`), replaces remaining controls, `/`, `\`, `"`,
/// and `;` with `_`, neutralizes embedded `filename=` tokens, caps length at `<= 255` UTF-8 bytes,
/// and falls back to `"download.bin"` for empty/`.`/`..`.
pub(crate) fn sanitize_disposition_filename(raw_name: &str) -> String {
    let head = raw_name.split(['\r', '\n', '\0']).next().unwrap_or("");
    let mut cleaned = String::with_capacity(head.len().min(MAX_DISPOSITION_FILENAME_BYTES + 16));
    for ch in head.chars() {
        if is_bidi_control(ch) {
            continue;
        }
        if ch.is_control() || matches!(ch, '/' | '\\' | '"' | ';') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "download.bin".to_string();
    }
    let capped = cap_filename_utf8(trimmed.to_string(), MAX_DISPOSITION_FILENAME_BYTES);
    neutralize_filename_param(&capped)
}

fn neutralize_filename_param(input: &str) -> String {
    const NEEDLE: &[u8] = b"filename=";
    let mut bytes = input.as_bytes().to_vec();
    let mut i = 0;
    while i + NEEDLE.len() <= bytes.len() {
        if bytes[i..i + NEEDLE.len()].eq_ignore_ascii_case(NEEDLE) {
            bytes[i + NEEDLE.len() - 1] = b'_';
            i += NEEDLE.len();
        } else {
            i += 1;
        }
    }
    String::from_utf8(bytes).unwrap_or_else(|_| "download.bin".to_string())
}

/// Builds a sanitized `Content-Disposition: attachment; filename="..."` (plus optional RFC 5987
/// `filename*=UTF-8''...` for non-ASCII names) guaranteed to contain zero CR/LF/NUL bytes and
/// at most one `filename=` parameter.
pub(crate) fn content_disposition_attachment(raw_name: &str) -> HeaderValue {
    let clean_utf8 = sanitize_disposition_filename(raw_name);
    let header_str = if clean_utf8.is_ascii() {
        format!("attachment; filename=\"{clean_utf8}\"")
    } else {
        let ascii_safe: String = clean_utf8
            .chars()
            .map(|ch| if ch.is_ascii() { ch } else { '_' })
            .collect();
        let encoded = encode_rfc5987(&clean_utf8);
        format!("attachment; filename=\"{ascii_safe}\"; filename*=UTF-8''{encoded}")
    };

    HeaderValue::from_str(&header_str)
        .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"download.bin\""))
}

fn is_rfc9110_tchar(b: u8) -> bool {
    is_rfc5987_attr_char(b) || matches!(b, b'%' | b'\'' | b'*')
}

fn is_rfc9110_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(is_rfc9110_tchar)
}

fn is_valid_rfc9110_quoted_string(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return false;
    }
    let mut i = 1;
    let end = bytes.len() - 1;
    while i < end {
        let b = bytes[i];
        if b == b'\\' {
            i += 1;
            if i >= end {
                return false;
            }
            let esc = bytes[i];
            if !(esc == b'\t' || (0x20..=0x7E).contains(&esc)) {
                return false;
            }
        } else if b == b'"' || !(b == b'\t' || (0x20..=0x7E).contains(&b)) {
            return false;
        }
        i += 1;
    }
    true
}

/// Splits `;`-delimited HTTP header parameters while ignoring semicolons inside quoted strings.
fn split_params_unquoted(raw: &str) -> Vec<&str> {
    let bytes = raw.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_quotes => {
                i += 2;
                continue;
            }
            b'"' => in_quotes = !in_quotes,
            b';' if !in_quotes => {
                parts.push(&raw[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&raw[start..]);
    parts
}

/// Sanitizes an untrusted MIME string per RFC 9110 §8.3.1 (`type "/" subtype *( OWS ";" OWS parameter )`),
/// falling back to `application/octet-stream`.
pub(crate) fn sanitize_content_type(raw_mime: &str) -> HeaderValue {
    let fallback = || HeaderValue::from_static("application/octet-stream");
    let head = raw_mime.split(['\r', '\n', '\0']).next().unwrap_or("");
    if !head
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7E).contains(&b))
    {
        return fallback();
    }
    let trimmed = head.trim();
    let (essence_raw, params_opt) = match trimmed.split_once(';') {
        Some((e, p)) => (e.trim_end(), Some(p)),
        None => (trimmed, None),
    };
    let Some((ty, sub)) = essence_raw.split_once('/') else {
        return fallback();
    };
    if !is_rfc9110_token(ty) || !is_rfc9110_token(sub) {
        return fallback();
    }
    if let Some(params_raw) = params_opt {
        for seg in split_params_unquoted(params_raw) {
            let p = seg.trim();
            if p.is_empty() {
                return fallback();
            }
            let Some((pname, pval)) = p.split_once('=') else {
                return fallback();
            };
            if !is_rfc9110_token(pname)
                || !(is_rfc9110_token(pval) || is_valid_rfc9110_quoted_string(pval))
            {
                return fallback();
            }
        }
    }
    HeaderValue::from_str(trimmed).unwrap_or_else(|_| fallback())
}

/// Escapes HTML special characters (`&`, `<`, `>`, `"`, `'`) and strips Unicode Bidi format
/// controls for safe rendering in the `/` index.
pub(crate) fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if is_bidi_control(ch) {
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn rfc9110_content_type_rejects_malformed_tokens_and_allows_valid_params() {
        assert_eq!(sanitize_content_type("text/plain"), "text/plain");
        assert_eq!(
            sanitize_content_type("text/plain\r\nX-Evil: 1"),
            "text/plain"
        );
        assert_eq!(
            sanitize_content_type("text/html; charset=utf-8"),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            sanitize_content_type(r#"text/plain; note="a;b"; charset="utf-8""#),
            r#"text/plain; note="a;b"; charset="utf-8""#
        );
        assert_eq!(
            sanitize_content_type("text / html"),
            "application/octet-stream"
        );
        assert_eq!(
            sanitize_content_type("text/plain/extra"),
            "application/octet-stream"
        );
        assert_eq!(
            sanitize_content_type("text/plain; bad param"),
            "application/octet-stream"
        );
    }

    #[test]
    fn disposition_filename_caps_to_255_utf8_bytes_preserving_extension() {
        let long_ascii = format!("{}.mp4", "a".repeat(400));
        let clean_ascii = sanitize_disposition_filename(&long_ascii);
        assert!(clean_ascii.len() <= 255);
        assert!(clean_ascii.ends_with(".mp4"));

        let long_cjk = format!("{}.mkv", "日本語".repeat(60));
        let clean_cjk = sanitize_disposition_filename(&long_cjk);
        assert!(clean_cjk.len() <= 255);
        assert!(clean_cjk.ends_with(".mkv"));
    }

    #[test]
    fn headers_sanitize_injection_vectors_and_html_escapes() {
        let vectors = [
            r#"evil"; filename="pwned.exe"#,
            "evil\"; filename=\"pwn.exe\r\nX-Inject: 1",
            "evil\"\r\nX-Injected: pwn\r\n.bin",
            "report\"\r\nX-Evil: 1.bin",
            "a\x00b/..\\c;d.bin",
            "",
            ".",
            "..",
            "测试视频.mp4",
        ];

        for raw in vectors {
            let cd = content_disposition_attachment(raw);
            let s = cd.to_str().expect("valid ascii HeaderValue");
            assert!(!s.contains('\r') && !s.contains('\n') && !s.contains('\0'));
            assert!(!s.to_ascii_lowercase().contains("x-inject"));
            assert!(!s.to_ascii_lowercase().contains("x-evil"));
            assert!(
                s.to_ascii_lowercase().matches("filename=").count() <= 1,
                "multiple filename= in {s:?} from {raw:?}"
            );
        }

        assert_eq!(
            content_disposition_attachment("..")
                .to_str()
                .expect("valid HeaderValue"),
            "attachment; filename=\"download.bin\""
        );
        assert_eq!(
            content_disposition_attachment("")
                .to_str()
                .expect("valid HeaderValue"),
            "attachment; filename=\"download.bin\""
        );
        let cjk = content_disposition_attachment("测试视频.mp4");
        assert!(
            cjk.to_str()
                .expect("valid HeaderValue")
                .contains("filename*=UTF-8''")
        );

        let repeated = "FILENAME=".repeat(5_000);
        let cd = content_disposition_attachment(&repeated);
        let cd_str = cd.to_str().expect("valid HeaderValue");
        assert_eq!(cd_str.to_ascii_lowercase().matches("filename=").count(), 1);
        assert!(cd_str.len() <= 300);

        assert_eq!(
            sanitize_content_type("text/plain\r\nX-Evil: 1")
                .to_str()
                .expect("valid HeaderValue"),
            "text/plain"
        );
        assert_eq!(
            sanitize_content_type("\r\nX-Evil: 1")
                .to_str()
                .expect("valid HeaderValue"),
            "application/octet-stream"
        );
        assert_eq!(
            sanitize_content_type("not-a-mime")
                .to_str()
                .expect("valid HeaderValue"),
            "application/octet-stream"
        );

        assert_eq!(
            escape_html(r#"<script>"alert"&'1'</script>"#),
            "&lt;script&gt;&quot;alert&quot;&amp;&#x27;1&#x27;&lt;/script&gt;"
        );
    }

    #[test]
    fn headers_strip_unicode_bidi_controls() {
        let bidi_ascii = "bidi_\u{202E}gpj.exe";
        assert_eq!(sanitize_disposition_filename(bidi_ascii), "bidi_gpj.exe");
        let cd_ascii = content_disposition_attachment(bidi_ascii);
        let cd_ascii_str = cd_ascii.to_str().expect("valid HeaderValue");
        assert_eq!(cd_ascii_str, "attachment; filename=\"bidi_gpj.exe\"");
        assert!(!cd_ascii_str.contains("%E2%80%AE"));

        let bidi_utf8 = "测试\u{200E}\u{200F}\u{202A}\u{202E}\u{2066}\u{2069}视频.mp4";
        assert_eq!(sanitize_disposition_filename(bidi_utf8), "测试视频.mp4");
        let cd_utf8 = content_disposition_attachment(bidi_utf8);
        let cd_utf8_str = cd_utf8.to_str().expect("valid HeaderValue");
        for encoded_bidi in [
            "%E2%80%8E",
            "%E2%80%8F",
            "%E2%80%AA",
            "%E2%80%AE",
            "%E2%81%A6",
            "%E2%81%A9",
        ] {
            assert!(
                !cd_utf8_str.contains(encoded_bidi),
                "bidi control leaked as {encoded_bidi} in {cd_utf8_str:?}"
            );
        }

        assert_eq!(
            sanitize_disposition_filename("\u{202E}\u{2066}"),
            "download.bin"
        );
        assert_eq!(escape_html("a\u{202E}<b>\u{2066}c"), "a&lt;b&gt;c");
    }

    proptest! {
        #[test]
        fn prop_content_disposition_and_content_type_are_injection_safe(
            raw_name in ".*",
            raw_mime in ".*",
        ) {
            let cd = content_disposition_attachment(&raw_name);
            let cd_str = cd.to_str().expect("valid HeaderValue");
            prop_assert!(!cd_str.contains('\r'));
            prop_assert!(!cd_str.contains('\n'));
            prop_assert!(!cd_str.contains('\0'));
            prop_assert!(!cd_str.contains("%E2%80%AE"));
            prop_assert!(!cd_str.contains("%E2%80%8E"));
            prop_assert!(!cd_str.contains("%E2%80%8F"));
            prop_assert!(cd_str.to_ascii_lowercase().matches("filename=").count() <= 1);

            let ct = sanitize_content_type(&raw_mime);
            let ct_str = ct.to_str().expect("valid HeaderValue");
            prop_assert!(!ct_str.contains('\r'));
            prop_assert!(!ct_str.contains('\n'));
            prop_assert!(!ct_str.contains('\0'));
            prop_assert!(ct_str.contains('/'));
        }
    }
}
