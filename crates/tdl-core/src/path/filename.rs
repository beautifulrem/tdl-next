use crate::error::CoreError;

const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "CONIN$",
    "CONOUT$",
    "COM0",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{00B9}",
    "COM\u{00B2}",
    "COM\u{00B3}",
    "LPT0",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{00B9}",
    "LPT\u{00B2}",
    "LPT\u{00B3}",
];

/// Returns true if `segment`'s base stem (case-insensitive) is a Windows reserved DOS device name.
pub(crate) fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment
        .trim_end_matches(['.', ' '])
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ');
    WINDOWS_RESERVED_STEMS
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

/// Validates a single relative path segment (filename or directory name) for cross-platform safety.
pub fn validate_path_segment(seg: &str) -> Result<(), CoreError> {
    if seg.is_empty() {
        return Err(CoreError::UnsafePath(
            "path segment must not be empty".to_string(),
        ));
    }
    if seg == "." || seg == ".." {
        return Err(CoreError::UnsafePath(format!(
            "dot path segment '{seg}' is not allowed"
        )));
    }
    if seg.len() > 255 {
        return Err(CoreError::InvalidFilename(format!(
            "path segment exceeds 255 UTF-8 bytes ({})",
            seg.len()
        )));
    }
    if seg.ends_with('.') || seg.ends_with(' ') {
        return Err(CoreError::InvalidFilename(format!(
            "path segment '{seg}' must not end with '.' or space"
        )));
    }
    for ch in seg.chars() {
        if ch == '\0' || ch.is_control() {
            return Err(CoreError::InvalidFilename(
                "path segment contains NUL or control character".to_string(),
            ));
        }
        if crate::text::is_bidi_control(ch) {
            return Err(CoreError::InvalidFilename(
                "path segment contains Unicode bidirectional control character".to_string(),
            ));
        }
        if is_reserved_filename_char(ch) {
            return Err(CoreError::InvalidFilename(format!(
                "path segment '{seg}' contains illegal character '{ch}'"
            )));
        }
    }
    if is_windows_reserved_name(seg) {
        return Err(CoreError::InvalidFilename(format!(
            "path segment '{seg}' uses a Windows reserved device name"
        )));
    }
    Ok(())
}

/// Path separators and the characters Windows forbids in file names (`/ \ < > : " | ? *`),
/// rejected in every path segment on every platform.
pub(crate) fn is_reserved_filename_char(ch: char) -> bool {
    matches!(ch, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
}

/// Sanitizes a single filename component so it passes [`validate_path_segment`] and fits `max_bytes`.
///
/// Replaces illegal characters (`NUL`, controls, `< > : " / \ | ? *`) with `_`, trims outer
/// whitespace and trailing dots/spaces, prefixes Windows reserved device stems with `_`, and
/// truncates cleanly on a UTF-8 boundary (preserving extension when possible).
pub fn sanitize_filename_component(input: &str, max_bytes: usize) -> Result<String, CoreError> {
    let limit = max_bytes.min(255);
    if limit == 0 {
        return Err(CoreError::InvalidFilename(
            "max_bytes must be at least 1".to_string(),
        ));
    }

    let mut cleaned = String::with_capacity(input.len());
    for ch in input.chars() {
        if crate::text::is_bidi_control(ch) {
            continue;
        }
        if ch == '\0' || ch.is_control() || is_reserved_filename_char(ch) {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(CoreError::InvalidFilename(format!(
            "filename '{input}' is empty or invalid after sanitization"
        )));
    }

    let mut safe = if is_windows_reserved_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };

    if safe.len() > limit {
        safe = truncate_utf8_preserving_ext(&safe, limit);
        safe = safe.trim_end_matches(['.', ' ']).to_string();
        if safe.is_empty() || safe == "." || safe == ".." {
            return Err(CoreError::InvalidFilename(format!(
                "filename '{input}' cannot fit within {limit} bytes"
            )));
        }
        if is_windows_reserved_name(&safe) {
            safe = format!("_{safe}");
            if safe.len() > limit {
                safe = truncate_utf8_floor(&safe, limit)
                    .trim_end_matches(['.', ' '])
                    .to_string();
                debug_assert!(safe.starts_with('_'));
            }
        }
    }

    validate_path_segment(&safe)?;
    Ok(safe)
}

pub(crate) fn truncate_utf8_floor(s: &str, max_bytes: usize) -> &str {
    &s[..s.floor_char_boundary(max_bytes)]
}

fn truncate_utf8_preserving_ext(s: &str, max_bytes: usize) -> String {
    if let Some(dot_idx) = s.rfind('.') {
        let ext = &s[dot_idx..];
        if ext.len() > 1 && ext.len() < max_bytes {
            let stem_budget = max_bytes - ext.len();
            let stem = truncate_utf8_floor(&s[..dot_idx], stem_budget);
            if !stem.is_empty() {
                return format!("{stem}{ext}");
            }
        }
    }
    truncate_utf8_floor(s, max_bytes).to_string()
}
