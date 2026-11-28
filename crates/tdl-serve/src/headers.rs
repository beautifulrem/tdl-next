use http::HeaderValue;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};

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

/// Sanitizes a raw filename before embedding into `Content-Disposition` or `filename*=`.
///
/// Discards anything starting at `\r`, `\n`, or `\0` (preventing CRLF response splitting and
/// injected header names), strips Unicode Bidi format controls (`\u{200E}`, `\u{200F}`,
/// `\u{202A}..=\u{202E}`, `\u{2066}..=\u{2069}`), replaces remaining controls, `/`, `\`, `"`,
/// and `;` with `_`, neutralizes embedded `filename=` tokens, and falls back to `"download.bin"`
/// for empty/`.`/`..`.
pub fn sanitize_disposition_filename(raw_name: &str) -> String {
    let head = raw_name.split(['\r', '\n', '\0']).next().unwrap_or("");
    let mut cleaned = String::with_capacity(head.len());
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
    neutralize_filename_param(trimmed)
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
        neutralize_filename_param(ascii_trimmed)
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

/// Sanitizes an untrusted MIME string for `Content-Type`, falling back to `application/octet-stream`.
pub fn sanitize_content_type(raw_mime: &str) -> HeaderValue {
    let head = raw_mime.split(['\r', '\n', '\0']).next().unwrap_or("");
    let cleaned: String = head
        .chars()
        .filter(|ch| ch.is_ascii() && !ch.is_ascii_control())
        .collect();
    let trimmed = cleaned.trim();
    let Some((ty, sub)) = trimmed.split_once('/') else {
        return HeaderValue::from_static("application/octet-stream");
    };
    if ty.trim().is_empty() || sub.trim().is_empty() {
        return HeaderValue::from_static("application/octet-stream");
    }
    HeaderValue::from_str(trimmed)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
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
