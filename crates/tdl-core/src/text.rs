use crate::template::format_binary_bytes;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Returns `true` if `ch` is a Unicode bidirectional format control character
/// (`U+061C`, `U+200E`, `U+200F`, `U+202A..=U+202E`, `U+2066..=U+2069`).
pub const fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Sanitizes untrusted strings for single-line terminal/UI display by replacing `\r`, `\n`,
/// `\t`, and Unicode line/paragraph separators (`U+2028`, `U+2029`) with spaces and stripping
/// control and Unicode bidi format characters.
pub fn sanitize_single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\r' | '\n' | '\t' | '\u{2028}' | '\u{2029}' => out.push(' '),
            c if c.is_control() || is_bidi_control(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// Returns the terminal display width of `s` using Unicode East Asian Width rules.
pub fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Truncates `s` so its terminal display width is at most `max_width` columns,
/// appending `'…'` when truncated (if `max_width >= 1`) without ever splitting a
/// multi-byte UTF-8 codepoint, extended grapheme cluster (such as ZWJ emoji), or a
/// 2-column CJK glyph across the boundary.
pub fn truncate_to_width(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let clean = sanitize_single_line(s);
    let total_width = display_width(&clean);
    if total_width == 0 {
        return String::new();
    }
    if total_width <= max_width {
        return clean;
    }
    if max_width == 1 {
        for g in clean.graphemes(true) {
            let w = UnicodeWidthStr::width(g);
            if w == 0 {
                continue;
            }
            if w == 1 {
                let mut out = g.to_string();
                while out.ends_with('\u{200D}') {
                    out.pop();
                }
                return out;
            }
            break;
        }
        return "…".to_string();
    }

    let budget = max_width - 1;
    let mut out = String::with_capacity(clean.len().min(max_width.saturating_mul(4)));
    let mut used_width = 0usize;
    let mut has_base = false;

    for g in clean.graphemes(true) {
        let gw = UnicodeWidthStr::width(g);
        if gw == 0 && !has_base {
            continue;
        }
        if used_width + gw > budget {
            break;
        }
        out.push_str(g);
        used_width += gw;
        if gw > 0 {
            has_base = true;
        }
    }

    while out.ends_with('\u{200D}') {
        out.pop();
    }
    out.push('…');
    out
}

/// Truncates `s` to `target_width` and right-pads with ASCII spaces to reach exact
/// `target_width` display columns (safe for CJK/emoji table columns).
pub fn pad_to_width(s: &str, target_width: usize) -> String {
    let mut out = truncate_to_width(s, target_width);
    let current = display_width(&out);
    if current < target_width {
        out.extend(std::iter::repeat_n(' ', target_width - current));
    }
    out
}

/// Keeps the trailing portion of `s` within `max_width` display columns (prefixing `'…'`
/// when truncated on the left), without splitting UTF-8 codepoints, grapheme clusters,
/// or 2-column CJK glyphs. Ideal for active single-line text inputs so the cursor stays visible.
pub fn tail_to_width(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let clean = sanitize_single_line(s);
    if display_width(&clean) <= max_width {
        return clean;
    }
    if max_width == 1 {
        return "…".to_string();
    }

    let budget = max_width - 1;
    let mut start = clean.len();
    let mut used_width = 0usize;
    for (idx, g) in clean.grapheme_indices(true).rev() {
        let gw = UnicodeWidthStr::width(g);
        if used_width + gw > budget {
            break;
        }
        used_width += gw;
        if !g.starts_with('\u{200D}') {
            start = idx;
        }
    }

    let tail = &clean[start..];
    let mut out = String::with_capacity('…'.len_utf8() + tail.len());
    out.push('…');
    out.push_str(tail);
    out
}

/// Splits `s` into grapheme-safe lines whose terminal display width never exceeds `max_width`,
/// preserving full content (such as `tg://login?token=...` QR URLs) without ellipsis truncation.
pub fn wrap_to_width(s: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return Vec::new();
    }
    let clean = sanitize_single_line(s);
    if clean.is_empty() {
        return vec![String::new()];
    }

    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;

    for g in clean.graphemes(true) {
        let gw = UnicodeWidthStr::width(g);
        if gw > max_width {
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            lines.push("…".to_string());
            continue;
        }
        if cur_w + gw > max_width && !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        cur.push_str(g);
        cur_w += gw;
    }

    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Formats a duration in seconds as a compact human-readable string (`1h02m`, `3m05s`, `42s`).
pub fn format_duration_secs(secs: u64) -> String {
    if secs >= 3600 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h{m:02}m")
    } else if secs >= 60 {
        let m = secs / 60;
        let s = secs % 60;
        format!("{m}m{s:02}s")
    } else {
        format!("{secs}s")
    }
}

/// Formats a byte-per-second throughput rate using binary units.
pub fn format_rate(bytes_per_sec: u64) -> String {
    if bytes_per_sec == 0 {
        "0 B/s".to_string()
    } else {
        format!("{}/s", format_binary_bytes(bytes_per_sec))
    }
}

/// Whole percent of `done` out of `total`, rounded down so unfinished work never reads
/// `100%`, and capped at 100. With `total == 0` (size unknown) it is 100 once `complete`
/// and 0 before.
pub fn percent(done: u64, total: u64, complete: bool) -> u64 {
    if total == 0 {
        return if complete { 100 } else { 0 };
    }
    let pct = (u128::from(done) * 100) / u128::from(total);
    u64::try_from(pct.min(100)).unwrap_or(100)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_rounds_down_and_caps_at_100() {
        assert_eq!(percent(1, 3, false), 33);
        assert_eq!(percent(199, 200, false), 99);
        assert_eq!(percent(200, 200, false), 100);
        assert_eq!(percent(300, 200, false), 100);
        assert_eq!(percent(0, 0, false), 0);
        assert_eq!(percent(0, 0, true), 100);
        assert_eq!(percent(u64::MAX / 2, u64::MAX, false), 49);
        assert_eq!(percent(u64::MAX, u64::MAX, false), 100);
    }

    #[test]
    fn cjk_truncation_and_padding_respects_display_width() {
        let sample = "中文文件_テスト.mp4";
        assert_eq!(display_width("中"), 2);
        assert_eq!(display_width(sample), 19);

        for max_w in 0..=22 {
            let t = truncate_to_width(sample, max_w);
            assert!(
                display_width(&t) <= max_w,
                "width {} exceeded max {max_w} for '{t}'",
                display_width(&t)
            );
            assert!(!t.contains('\u{FFFD}'));
        }

        let padded = pad_to_width("测试", 8);
        assert_eq!(display_width(&padded), 8);
        assert_eq!(padded, "测试    ");
    }

    #[test]
    fn sanitize_strips_controls_and_newlines() {
        let raw = "hello\nworld\r\t\x1b[31mred\x07";
        let clean = sanitize_single_line(raw);
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\r'));
        assert!(!clean.contains('\t'));
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\x07'));
    }

    #[test]
    fn sanitize_strips_unicode_bidi_controls() {
        let raw = "\u{202E}txt.exe\u{202C}\u{2066}a\u{2069}\u{200E}\u{200F}\u{061C}\u{202A}b\u{202B}c\u{202D}d\u{2067}e\u{2068}f";
        let clean = sanitize_single_line(raw);
        assert_eq!(clean, "txt.exeabcdef");
        for ch in clean.chars() {
            assert!(
                !matches!(
                    ch,
                    '\u{061C}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                ),
                "bidi control {ch:?} survived sanitize_single_line"
            );
        }
    }

    #[test]
    fn zwj_emoji_and_zero_width_truncation_preserve_graphemes_and_width() {
        let emoji = "👨‍👩‍👧‍👦_family_🏳️‍🌈_👩🏽‍🔬";
        for w in 0..=30 {
            let t = truncate_to_width(emoji, w);
            assert!(
                display_width(&t) <= w,
                "width {} exceeded max {w} for {t:?}",
                display_width(&t)
            );
            assert!(!t.ends_with('\u{200D}'), "dangling ZWJ at w={w}: {t:?}");
            assert!(
                !t.ends_with("\u{200D}…"),
                "dangling ZWJ before ellipsis at w={w}: {t:?}"
            );
        }

        // Leading zero-width combining accent must not yield a 0-width result at max_width == 1.
        let lead = "\u{0301}abc";
        let t1 = truncate_to_width(lead, 1);
        assert_eq!(display_width(&t1), 1, "got {t1:?}");

        let lead_cjk = "\u{0301}中文";
        let t1_cjk = truncate_to_width(lead_cjk, 1);
        assert_eq!(t1_cjk, "…");
        assert_eq!(display_width(&t1_cjk), 1);

        // Purely zero-width sanitized input returns empty string.
        assert_eq!(truncate_to_width("\u{0301}", 1), "");
        assert_eq!(truncate_to_width("\u{202E}\u{0301}", 4), "");

        // Non-emoji ZWJ should never leave trailing '\u{200D}…'.
        let weird = "foo\u{200D}bar";
        for w in 0..=10 {
            let t = truncate_to_width(weird, w);
            assert!(display_width(&t) <= w);
            assert!(!t.ends_with('\u{200D}'));
            assert!(!t.ends_with("\u{200D}…"));
        }

        // Boundary ZWJ right after a 1-width leading glyph at max_width == 1 must be stripped.
        assert_eq!(truncate_to_width("a\u{200D}中", 1), "a");
        assert_eq!(truncate_to_width("a\u{200D}b", 1), "a");
        assert_eq!(truncate_to_width("a\u{200D}\u{200D}中", 1), "a");
    }

    #[test]
    fn tail_wrap_and_unicode_line_separators_preserve_width_invariants() {
        assert_eq!(sanitize_single_line("a\u{2028}b\u{2029}c"), "a b c");

        let long_path = "/Users/alice/Library/Application Support/Telegram Desktop/中文tdata";
        for w in 0..=40 {
            let tailed = tail_to_width(long_path, w);
            assert!(
                display_width(&tailed) <= w,
                "tail_to_width exceeded {w}: {tailed:?}"
            );
            if w >= 6 {
                assert!(tailed.ends_with("tdata"), "lost tail at w={w}: {tailed:?}");
            }
        }
        assert_eq!(tail_to_width("short", 10), "short");
        assert_eq!(tail_to_width("long 👩\u{200D}💻", 3), "…👩\u{200D}💻");
        assert_eq!(tail_to_width("long 🇨🇳🇫🇷", 3), "…🇫🇷");

        let url = "tg://login?token=ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefg";
        let wrapped = wrap_to_width(url, 32);
        assert!(wrapped.len() >= 2);
        for line in &wrapped {
            assert!(display_width(line) <= 32);
        }
        assert_eq!(wrapped.concat(), url);
    }
}
