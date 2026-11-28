use http::HeaderValue;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};

const MAX_DISPOSITION_FILENAME_BYTES: usize = 255;

/// RFC 5987 `attr-char` safe set: `NON_ALPHANUMERIC` excluding `!#$&+-.^_`|~`.
const RFC5987_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'%')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'{')
    .add(b'}');

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn floor_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn cap_filename_utf8(name: String, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name;
    }
    if let Some(dot_idx) = name.rfind('.') {
        let ext = &name[dot_idx..];
        if dot_idx > 0 && ext.len() > 1 && ext.len() <= 16 && ext.len() < max_bytes {
            let stem_budget = max_bytes - ext.len();
            let stem = floor_utf8_prefix(&name[..dot_idx], stem_budget);
            if !stem.is_empty() {
                return format!("{stem}{ext}");
            }
        }
    }
    let truncated = floor_utf8_prefix(&name, max_bytes).trim();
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
pub fn sanitize_disposition_filename(raw_name: &str) -> String {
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
    cap_filename_utf8(
        neutralize_filename_param(trimmed),
        MAX_DISPOSITION_FILENAME_BYTES,
    )
}

fn neutralize_filename_param(input: &str) -> String {
    let mut out = input.to_string();
    loop {
        let lower = out.to_ascii_lowercase();
        let Some(pos) = lower.find("filename=") else {
            break;
        };
        let eq_idx = pos + "filename".len();
        out.replace_range(eq_idx..=eq_idx, "_");
    }
    out
}

/// Builds a sanitized `Content-Disposition: attachment; filename="..."` (plus optional RFC 5987
/// `filename*=UTF-8''...` for non-ASCII names) guaranteed to contain zero CR/LF/NUL bytes and
/// at most one `filename=` parameter.
pub fn content_disposition_attachment(raw_name: &str) -> HeaderValue {
    let clean_utf8 = sanitize_disposition_filename(raw_name);
    let ascii_raw: String = clean_utf8
        .chars()
        .map(|ch| if ch.is_ascii() { ch } else { '_' })
        .collect();
    let ascii_trimmed = ascii_raw.trim();
    let ascii_safe = if ascii_trimmed.is_empty() || ascii_trimmed == "." || ascii_trimmed == ".." {
        "download.bin".to_string()
    } else {
        cap_filename_utf8(
            neutralize_filename_param(ascii_trimmed),
            MAX_DISPOSITION_FILENAME_BYTES,
        )
    };

    let header_str = if clean_utf8 == ascii_safe {
        format!("attachment; filename=\"{ascii_safe}\"")
    } else {
        let encoded = utf8_percent_encode(&clean_utf8, RFC5987_ENCODE_SET).to_string();
        format!("attachment; filename=\"{ascii_safe}\"; filename*=UTF-8''{encoded}")
    };

    HeaderValue::from_str(&header_str)
        .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"download.bin\""))
}

fn is_rfc9110_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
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

/// Sanitizes an untrusted MIME string per RFC 9110 §8.3.1 (`type "/" subtype *( OWS ";" OWS parameter )`),
/// falling back to `application/octet-stream`.
pub fn sanitize_content_type(raw_mime: &str) -> HeaderValue {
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
        for seg in params_raw.split(';') {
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
pub fn escape_html(input: &str) -> String {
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
}
