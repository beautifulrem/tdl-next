use std::collections::BTreeMap;
use std::fmt;

use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::error::CoreError;

/// Formats a byte size matching Go `pkg/utils/byte.go` (`FormatBinaryBytes`).
pub fn format_binary_bytes(n: u64) -> String {
    if n < 1024 {
        return format!("{n} B");
    }
    let f = n as f64;
    if n < 1024 * 1024 {
        return format!("{:.2} KB", f / 1024.0);
    }
    if n < 1024 * 1024 * 1024 {
        return format!("{:.2} MB", f / 1024.0 / 1024.0);
    }
    if n < 1024 * 1024 * 1024 * 1024 {
        return format!("{:.2} GB", f / 1024.0 / 1024.0 / 1024.0);
    }
    format!("{:.2} TB", f / 1024.0 / 1024.0 / 1024.0 / 1024.0)
}

/// Context struct matching Go `app/dl/iter.go`'s `fileTemplate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTemplateContext {
    pub dialog_id: i64,
    pub message_id: i32,
    pub message_date: i64,
    pub file_name: String,
    pub file_caption: String,
    pub file_size: String,
    pub download_date: i64,
}

impl FileTemplateContext {
    /// Builds a `FileTemplateContext` formatting `file_size_bytes` via [`format_binary_bytes`].
    pub fn from_raw(
        dialog_id: i64,
        message_id: i32,
        message_date: i64,
        file_name: impl Into<String>,
        file_caption: impl Into<String>,
        file_size_bytes: u64,
        download_date: i64,
    ) -> Self {
        Self {
            dialog_id,
            message_id,
            message_date,
            file_name: file_name.into(),
            file_caption: file_caption.into(),
            file_size: format_binary_bytes(file_size_bytes),
            download_date,
        }
    }

    /// Converts into a [`TemplateValue`] map with exact Go field names.
    pub fn to_value(&self) -> TemplateValue {
        let mut map = BTreeMap::new();
        map.insert("DialogID".to_string(), TemplateValue::Int(self.dialog_id));
        map.insert(
            "MessageID".to_string(),
            TemplateValue::Int(i64::from(self.message_id)),
        );
        map.insert(
            "MessageDate".to_string(),
            TemplateValue::Int(self.message_date),
        );
        map.insert(
            "FileName".to_string(),
            TemplateValue::String(self.file_name.clone()),
        );
        map.insert(
            "FileCaption".to_string(),
            TemplateValue::String(self.file_caption.clone()),
        );
        map.insert(
            "FileSize".to_string(),
            TemplateValue::String(self.file_size.clone()),
        );
        map.insert(
            "DownloadDate".to_string(),
            TemplateValue::Int(self.download_date),
        );
        TemplateValue::Map(map)
    }
}

/// Dynamic value model for Go `text/template` rendering.
#[derive(Debug, Clone, PartialEq)]
pub enum TemplateValue {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    List(Vec<TemplateValue>),
    Map(BTreeMap<String, TemplateValue>),
}

impl TemplateValue {
    /// Go `text/template` truthiness rules.
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Nil => false,
            Self::Bool(b) => *b,
            Self::Int(i) => *i != 0,
            Self::Float(f) => *f != 0.0,
            Self::String(s) => !s.is_empty(),
            Self::List(l) => !l.is_empty(),
            Self::Map(m) => !m.is_empty(),
        }
    }

    /// Go `fmt.Sprint`-equivalent formatting for template output.
    pub fn to_display_string(&self) -> String {
        match self {
            Self::Nil => "<no value>".to_string(),
            Self::Bool(b) => b.to_string(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => format!("{f}"),
            Self::String(s) => s.clone(),
            Self::List(l) => {
                let parts: Vec<String> = l.iter().map(Self::to_display_string).collect();
                format!("[{}]", parts.join(" "))
            }
            Self::Map(m) => {
                let parts: Vec<String> = m
                    .iter()
                    .map(|(k, v)| format!("{k}:{}", v.to_display_string()))
                    .collect();
                format!("map[{}]", parts.join(" "))
            }
        }
    }
}

impl fmt::Display for TemplateValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_display_string())
    }
}

/// Hardened `filenamify` V2 implementation matching Go `pkg/tplfunc/string.go:70-87`
/// while guaranteeing every output satisfies [`crate::path::validate_path_segment`].
pub fn tpl_filenamify(input: &str, max_length: Option<i64>) -> String {
    let max_len: usize = match max_length {
        Some(n) if n > 0 => n as usize,
        _ => 100,
    };

    // Step 1 & 2: replace reserved / NUL / control chars (including 0x7f DEL) with "!"
    let mut replaced = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || ch == '\0'
            || ch.is_control()
        {
            replaced.push('!');
        } else {
            replaced.push(ch);
        }
    }

    // Step 3: replace leading dots `^\.+` with "!"
    let without_leading_dots = replaced.trim_start_matches('.');
    let step3 = if without_leading_dots.len() < replaced.len() {
        format!("!{without_leading_dots}")
    } else {
        replaced
    };

    // Step 4: collapse consecutive "!" into single "!"
    let mut step4 = String::with_capacity(step3.len());
    let mut prev_bang = false;
    for ch in step3.chars() {
        if ch == '!' {
            if !prev_bang {
                step4.push('!');
                prev_bang = true;
            }
        } else {
            step4.push(ch);
            prev_bang = false;
        }
    }

    // Step 5: if char length > 1, strip leading or trailing "!"
    let step5 = if step4.chars().count() > 1 {
        step4.trim_matches('!').to_string()
    } else {
        step4
    };

    // Step 5b: strip trailing dots and spaces so output passes cross-platform path validation
    let mut s = step5.trim_end_matches(['.', ' ']).to_string();
    if s.is_empty() || s == "." || s == ".." {
        s = "invalid-filename".to_string();
    }

    // Step 6: Windows reserved filenames / stems (case-insensitive, e.g. "CON", "CON.txt")
    if is_filenamify_reserved_stem(&s) {
        if let Some(dot_idx) = s.find('.') {
            s.insert(dot_idx, '!');
        } else {
            s.push('!');
        }
    }

    // Step 7: truncate to max_len Unicode scalar values and <= 255 UTF-8 bytes
    let mut res: String = s.chars().take(max_len).collect();
    res = truncate_utf8_floor(&res, 255);
    res = res.trim_end_matches(['.', ' ']).to_string();

    if is_filenamify_reserved_stem(&res) {
        if res.chars().count() < max_len && res.len() < 255 {
            if let Some(dot_idx) = res.find('.') {
                res.insert(dot_idx, '!');
            } else {
                res.push('!');
            }
        } else {
            let prefixed = format!("_{res}");
            let mut capped: String = prefixed.chars().take(max_len).collect();
            capped = truncate_utf8_floor(&capped, 255);
            res = capped.trim_end_matches(['.', ' ']).to_string();
        }
    }

    if res.is_empty() || res == "." || res == ".." {
        "invalid-filename".to_string()
    } else {
        res
    }
}

fn truncate_utf8_floor(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn is_filenamify_reserved_stem(s: &str) -> bool {
    let trimmed = s.trim_end_matches(['.', ' ']);
    let stem = trimmed.split('.').next().unwrap_or("");
    is_filenamify_reserved(stem)
}

fn is_filenamify_reserved(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    if matches!(lower.as_str(), "con" | "prn" | "aux" | "nul") {
        return true;
    }
    if let Some(rest) = lower
        .strip_prefix("com")
        .or_else(|| lower.strip_prefix("lpt"))
    {
        return rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit();
    }
    false
}

/// Acronym-aware word splitter matching Go `iancoleman/strcase`.
fn split_strcase_words(input: &str) -> Vec<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();

    for i in 0..chars.len() {
        let ch = chars[i];
        if matches!(ch, ' ' | '_' | '-' | '.') {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }

        if ch.is_uppercase() && !current.is_empty() {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(|c| c.is_lowercase());
            if prev.is_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_uppercase() && next_is_lower)
            {
                words.push(std::mem::take(&mut current));
            }
        }
        current.push(ch);
    }

    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// `strcase.ToSnake` compatible helper.
pub fn tpl_snakecase(input: &str) -> String {
    split_strcase_words(input)
        .into_iter()
        .map(|w| w.to_lowercase())
        .collect::<Vec<_>>()
        .join("_")
}

/// `strcase.ToKebab` compatible helper.
pub fn tpl_kebabcase(input: &str) -> String {
    split_strcase_words(input)
        .into_iter()
        .map(|w| w.to_lowercase())
        .collect::<Vec<_>>()
        .join("-")
}

/// `strcase.ToCamel` (UpperCamelCase) compatible helper.
pub fn tpl_camelcase(input: &str) -> String {
    let mut out = String::new();
    for word in split_strcase_words(input) {
        let lower = word.to_lowercase();
        let mut chars = lower.chars();
        if let Some(first) = chars.next() {
            for up in first.to_uppercase() {
                out.push(up);
            }
            out.push_str(chars.as_str());
        }
    }
    out
}

/// Single-pass left-to-right non-overlapping multi-pair replacement matching Go `strings.NewReplacer`.
pub fn tpl_replace(s: &str, pairs: &[String]) -> Result<String, CoreError> {
    if !pairs.len().is_multiple_of(2) {
        return Err(CoreError::TemplateError(
            "replace() requires an even number of old/new pairs".to_string(),
        ));
    }
    if pairs.is_empty() {
        return Ok(s.to_string());
    }

    let mut out = String::with_capacity(s.len());
    let mut idx = 0usize;
    let mut prev_match_empty = false;
    while idx <= s.len() {
        let rest = &s[idx..];
        let mut matched: Option<(usize, &str)> = None;
        for pair in pairs.chunks_exact(2) {
            let old = &pair[0];
            let new = &pair[1];
            if old.is_empty() {
                if !prev_match_empty {
                    matched = Some((0, new.as_str()));
                    break;
                }
            } else if rest.starts_with(old.as_str()) {
                matched = Some((old.len(), new.as_str()));
                break;
            }
        }
        if let Some((advance, replacement)) = matched {
            out.push_str(replacement);
            prev_match_empty = advance == 0;
            idx += advance;
        } else {
            prev_match_empty = false;
            if idx == s.len() {
                break;
            }
            let ch = rest.chars().next().ok_or_else(|| {
                CoreError::TemplateError("invalid UTF-8 slice in replace()".to_string())
            })?;
            out.push(ch);
            idx += ch.len_utf8();
        }
    }
    Ok(out)
}

/// Formats a Unix timestamp in seconds using Go reference-time layout (`Mon Jan 2 15:04:05 MST 2006`).
pub fn format_go_date(unix_secs: i64, layout: &str, tz: &TimeZone) -> Result<String, CoreError> {
    let ts = Timestamp::from_second(unix_secs).map_err(|e| {
        CoreError::TemplateError(format!("invalid unix timestamp {unix_secs}: {e}"))
    })?;
    let zdt = ts.to_zoned(tz.clone());

    let year = i32::from(zdt.year());
    let month = zdt.month();
    let day = zdt.day();
    let hour24 = zdt.hour();
    let minute = zdt.minute();
    let second = zdt.second();
    let weekday = zdt.weekday();
    let offset_secs = zdt.offset().seconds();

    let (hour12, is_pm) = match hour24 {
        0 => (12, false),
        1..=11 => (hour24, false),
        12 => (12, true),
        _ => (hour24 - 12, true),
    };

    let month_short = match month {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        12 => "Dec",
        _ => "",
    };
    let month_full = match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "",
    };
    let (day_short, day_full) = match weekday {
        jiff::civil::Weekday::Monday => ("Mon", "Monday"),
        jiff::civil::Weekday::Tuesday => ("Tue", "Tuesday"),
        jiff::civil::Weekday::Wednesday => ("Wed", "Wednesday"),
        jiff::civil::Weekday::Thursday => ("Thu", "Thursday"),
        jiff::civil::Weekday::Friday => ("Fri", "Friday"),
        jiff::civil::Weekday::Saturday => ("Sat", "Saturday"),
        jiff::civil::Weekday::Sunday => ("Sun", "Sunday"),
    };

    let tz_abbrev = {
        let off = zdt.offset();
        if off == jiff::tz::Offset::UTC {
            "UTC".to_string()
        } else {
            format_tz_offset(offset_secs, true, false)
        }
    };

    // Match Go `time/format.go` longest tokens first
    let mut out = String::with_capacity(layout.len() + 8);
    let mut i = 0;
    while i < layout.len() {
        let rest = &layout[i..];
        if rest.starts_with("January") {
            out.push_str(month_full);
            i += 7;
        } else if rest.starts_with("Monday") {
            out.push_str(day_full);
            i += 6;
        } else if rest.starts_with("Z07:00") {
            if offset_secs == 0 {
                out.push('Z');
            } else {
                out.push_str(&format_tz_offset(offset_secs, true, true));
            }
            i += 6;
        } else if rest.starts_with("-07:00") {
            out.push_str(&format_tz_offset(offset_secs, true, true));
            i += 6;
        } else if rest.starts_with("Z0700") {
            if offset_secs == 0 {
                out.push('Z');
            } else {
                out.push_str(&format_tz_offset(offset_secs, false, true));
            }
            i += 5;
        } else if rest.starts_with("-0700") {
            out.push_str(&format_tz_offset(offset_secs, false, true));
            i += 5;
        } else if rest.starts_with("2006") {
            use std::fmt::Write as _;
            let _ = write!(out, "{year:04}");
            i += 4;
        } else if rest.starts_with(".000") {
            out.push_str(".000");
            i += 4;
        } else if rest.starts_with("Jan")
            && !rest[3..].starts_with(|c: char| c.is_ascii_lowercase())
        {
            out.push_str(month_short);
            i += 3;
        } else if rest.starts_with("Mon")
            && !rest[3..].starts_with(|c: char| c.is_ascii_lowercase())
        {
            out.push_str(day_short);
            i += 3;
        } else if rest.starts_with("MST") {
            out.push_str(&tz_abbrev);
            i += 3;
        } else if rest.starts_with("-07") {
            out.push_str(&format_tz_offset(offset_secs, false, false));
            i += 3;
        } else if rest.starts_with("06") {
            use std::fmt::Write as _;
            let _ = write!(out, "{:02}", year.rem_euclid(100));
            i += 2;
        } else if rest.starts_with("01") {
            use std::fmt::Write as _;
            let _ = write!(out, "{month:02}");
            i += 2;
        } else if rest.starts_with("02") {
            use std::fmt::Write as _;
            let _ = write!(out, "{day:02}");
            i += 2;
        } else if rest.starts_with("_2") && !rest.starts_with("_2006") {
            use std::fmt::Write as _;
            let _ = write!(out, "{day:>2}");
            i += 2;
        } else if rest.starts_with("15") {
            use std::fmt::Write as _;
            let _ = write!(out, "{hour24:02}");
            i += 2;
        } else if rest.starts_with("03") {
            use std::fmt::Write as _;
            let _ = write!(out, "{hour12:02}");
            i += 2;
        } else if rest.starts_with("04") {
            use std::fmt::Write as _;
            let _ = write!(out, "{minute:02}");
            i += 2;
        } else if rest.starts_with("05") {
            use std::fmt::Write as _;
            let _ = write!(out, "{second:02}");
            i += 2;
        } else if rest.starts_with("PM") {
            out.push_str(if is_pm { "PM" } else { "AM" });
            i += 2;
        } else if rest.starts_with("pm") {
            out.push_str(if is_pm { "pm" } else { "am" });
            i += 2;
        } else if rest.starts_with('1') {
            use std::fmt::Write as _;
            let _ = write!(out, "{month}");
            i += 1;
        } else if rest.starts_with('2') {
            use std::fmt::Write as _;
            let _ = write!(out, "{day}");
            i += 1;
        } else if rest.starts_with('3') {
            use std::fmt::Write as _;
            let _ = write!(out, "{hour12}");
            i += 1;
        } else if rest.starts_with('4') {
            use std::fmt::Write as _;
            let _ = write!(out, "{minute}");
            i += 1;
        } else if rest.starts_with('5') {
            use std::fmt::Write as _;
            let _ = write!(out, "{second}");
            i += 1;
        } else {
            let ch = rest.chars().next().ok_or_else(|| {
                CoreError::TemplateError("invalid UTF-8 in date layout".to_string())
            })?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    Ok(out)
}

fn format_tz_offset(offset_secs: i32, colon: bool, include_minutes: bool) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = offset_secs.unsigned_abs();
    let hrs = abs / 3600;
    let mins = (abs % 3600) / 60;
    if !include_minutes {
        format!("{sign}{hrs:02}")
    } else if colon {
        format!("{sign}{hrs:02}:{mins:02}")
    } else {
        format!("{sign}{hrs:02}{mins:02}")
    }
}

const MAX_TEMPLATE_DEPTH: usize = 128;

/// Compiled Go `text/template`-compatible template.
#[derive(Debug, Clone)]
pub struct CompiledTemplate {
    main: Vec<Node>,
    defines: BTreeMap<String, Vec<Node>>,
}

/// Clean-room Go `text/template` parser and renderer with all 11 `pkg/tplfunc` helpers.
#[derive(Debug, Clone, Copy, Default)]
pub struct TemplateRenderer;

impl TemplateRenderer {
    /// Parses a Go `text/template` string into a [`CompiledTemplate`].
    pub fn compile(source: &str) -> Result<CompiledTemplate, CoreError> {
        let items = lex_template(source)?;
        let mut parser = Parser {
            items: &items,
            pos: 0,
            defines: BTreeMap::new(),
            depth: 0,
        };
        let main = parser.parse_list(&[])?;
        Ok(CompiledTemplate {
            main,
            defines: parser.defines,
        })
    }

    /// Parses and renders `source` against `ctx`.
    pub fn render(source: &str, ctx: &TemplateValue) -> Result<String, CoreError> {
        let compiled = Self::compile(source)?;
        compiled.render(ctx)
    }

    /// Parses and renders `source` against a [`FileTemplateContext`].
    pub fn render_file_template(
        source: &str,
        ctx: &FileTemplateContext,
    ) -> Result<String, CoreError> {
        Self::render(source, &ctx.to_value())
    }
}

impl CompiledTemplate {
    /// Executes the compiled template against root value `ctx`.
    pub fn render(&self, ctx: &TemplateValue) -> Result<String, CoreError> {
        self.render_with_tz(ctx, &TimeZone::system())
    }

    /// Executes the compiled template using an explicit timezone (useful for deterministic UTC tests).
    pub fn render_with_tz(&self, ctx: &TemplateValue, tz: &TimeZone) -> Result<String, CoreError> {
        let mut out = String::new();
        let mut scopes = vec![BTreeMap::new()];
        let mut exec = Executor {
            root: ctx,
            defines: &self.defines,
            tz,
            depth: 0,
        };
        let flow = exec.eval_nodes(&self.main, ctx, &mut scopes, &mut out)?;
        match flow {
            Flow::Normal => Ok(out),
            Flow::Break => Err(CoreError::TemplateError(
                "'break' outside range block".to_string(),
            )),
            Flow::Continue => Err(CoreError::TemplateError(
                "'continue' outside range block".to_string(),
            )),
        }
    }
}

#[derive(Debug, Clone)]
enum TemplateItem {
    Text(String),
    Action(String),
}

fn lex_template(src: &str) -> Result<Vec<TemplateItem>, CoreError> {
    let mut items = Vec::new();
    let mut i = 0;
    let mut trim_next_leading = false;

    while i < src.len() {
        if let Some(rel_open) = src[i..].find("{{") {
            let open = i + rel_open;
            let mut text = &src[i..open];
            if trim_next_leading {
                text = text.trim_start();
                trim_next_leading = false;
            }

            let mut after_open = open + 2;
            let trim_prev = src[after_open..].starts_with("- ")
                || src[after_open..].starts_with("-\t")
                || src[after_open..].starts_with("-\n")
                || src[after_open..].starts_with("-\r")
                || src[after_open..].starts_with("-/*");
            if trim_prev {
                text = text.trim_end();
                after_open += 1;
            }
            if !text.is_empty() {
                items.push(TemplateItem::Text(text.to_string()));
            }

            let body_after_ws = src[after_open..].trim_start();
            if body_after_ws.starts_with("/*") {
                let comment_start = src.len() - body_after_ws.len() + 2;
                let end_comment = src[comment_start..].find("*/").ok_or_else(|| {
                    CoreError::TemplateError("unterminated template comment".to_string())
                })?;
                let after_comment = src[comment_start + end_comment + 2..].trim_start();
                if let Some(rest) = after_comment.strip_prefix("-}}") {
                    trim_next_leading = true;
                    i = src.len() - rest.len();
                } else if let Some(rest) = after_comment.strip_prefix("}}") {
                    i = src.len() - rest.len();
                } else {
                    return Err(CoreError::TemplateError(
                        "comment must be followed by '}}' or '-}}'".to_string(),
                    ));
                }
                continue;
            }

            let (action_body, next_pos, trim_following) = find_action_end(src, after_open)?;
            trim_next_leading = trim_following;
            items.push(TemplateItem::Action(action_body.trim().to_string()));
            i = next_pos;
        } else {
            let mut text = &src[i..];
            if trim_next_leading {
                text = text.trim_start();
            }
            if !text.is_empty() {
                items.push(TemplateItem::Text(text.to_string()));
            }
            break;
        }
    }

    Ok(items)
}

fn find_action_end(src: &str, start: usize) -> Result<(&str, usize, bool), CoreError> {
    let bytes = src.as_bytes();
    let mut i = start;
    let mut in_dq = false;
    let mut in_sq = false;
    let mut in_raw = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_dq {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if in_sq {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_raw {
            if b == b'`' {
                in_raw = false;
            }
            i += 1;
            continue;
        }

        match b {
            b'"' => in_dq = true,
            b'\'' => in_sq = true,
            b'`' => in_raw = true,
            b'-' if i + 2 < bytes.len()
                && bytes[i + 1] == b'}'
                && bytes[i + 2] == b'}'
                && (i == start || bytes[i - 1].is_ascii_whitespace()) =>
            {
                return Ok((&src[start..i], i + 3, true));
            }
            b'}' if i + 1 < bytes.len() && bytes[i + 1] == b'}' => {
                return Ok((&src[start..i], i + 2, false));
            }
            _ => {}
        }
        i += 1;
    }

    Err(CoreError::TemplateError(
        "unterminated template action '{{'".to_string(),
    ))
}

#[derive(Debug, Clone)]
enum Node {
    Text(String),
    Action(Pipeline),
    If {
        cond: Pipeline,
        then_body: Vec<Node>,
        else_body: Vec<Node>,
    },
    Range {
        key_var: Option<String>,
        val_var: Option<String>,
        seq: Pipeline,
        body: Vec<Node>,
        else_body: Vec<Node>,
    },
    With {
        expr: Pipeline,
        body: Vec<Node>,
        else_body: Vec<Node>,
    },
    TemplateCall {
        name: String,
        arg: Option<Pipeline>,
    },
    Break,
    Continue,
}

#[derive(Debug, Clone)]
struct Pipeline {
    decl_vars: Vec<String>,
    is_assign: bool,
    cmds: Vec<Command>,
}

#[derive(Debug, Clone)]
struct Command {
    terms: Vec<Term>,
}

#[derive(Debug, Clone)]
enum Term {
    Literal(TemplateValue),
    Dot,
    Root,
    Field(Vec<String>),
    Var(String, Vec<String>),
    Ident(String),
    Paren(Pipeline),
}

struct Parser<'a> {
    items: &'a [TemplateItem],
    pos: usize,
    defines: BTreeMap<String, Vec<Node>>,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn parse_list(&mut self, stop_keywords: &[&str]) -> Result<Vec<Node>, CoreError> {
        if self.depth >= MAX_TEMPLATE_DEPTH {
            return Err(CoreError::TemplateError(
                "template nesting depth exceeded".to_string(),
            ));
        }
        self.depth += 1;
        let res = self.parse_list_inner(stop_keywords);
        self.depth -= 1;
        res
    }

    fn parse_list_inner(&mut self, stop_keywords: &[&str]) -> Result<Vec<Node>, CoreError> {
        let mut nodes = Vec::new();
        while self.pos < self.items.len() {
            match &self.items[self.pos] {
                TemplateItem::Text(t) => {
                    nodes.push(Node::Text(t.clone()));
                    self.pos += 1;
                }
                TemplateItem::Action(raw) => {
                    let trimmed = raw.trim();
                    if let Some(kw) = extract_leading_keyword(trimmed)
                        && stop_keywords.contains(&kw)
                    {
                        return Ok(nodes);
                    }
                    self.pos += 1;
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Some(rest) = strip_keyword(trimmed, "if") {
                        nodes.push(self.parse_if(rest)?);
                    } else if let Some(rest) = strip_keyword(trimmed, "range") {
                        nodes.push(self.parse_range(rest)?);
                    } else if let Some(rest) = strip_keyword(trimmed, "with") {
                        nodes.push(self.parse_with(rest)?);
                    } else if let Some(rest) = strip_keyword(trimmed, "define") {
                        let name = parse_string_arg(rest.trim())?;
                        let body = self.parse_list(&["end"])?;
                        self.expect_end("define")?;
                        self.defines.insert(name, body);
                    } else if let Some(rest) = strip_keyword(trimmed, "block") {
                        let (name, arg) = parse_name_and_optional_pipeline(rest)?;
                        let default_body = self.parse_list(&["end"])?;
                        self.expect_end("block")?;
                        self.defines.insert(name.clone(), default_body);
                        nodes.push(Node::TemplateCall { name, arg });
                    } else if let Some(rest) = strip_keyword(trimmed, "template") {
                        let (name, arg) = parse_name_and_optional_pipeline(rest)?;
                        nodes.push(Node::TemplateCall { name, arg });
                    } else if trimmed == "break" {
                        nodes.push(Node::Break);
                    } else if trimmed == "continue" {
                        nodes.push(Node::Continue);
                    } else {
                        let pipe = parse_pipeline(trimmed)?;
                        nodes.push(Node::Action(pipe));
                    }
                }
            }
        }
        if !stop_keywords.is_empty() {
            return Err(CoreError::TemplateError(format!(
                "unexpected EOF waiting for {:?}",
                stop_keywords
            )));
        }
        Ok(nodes)
    }

    fn parse_if(&mut self, cond_src: &str) -> Result<Node, CoreError> {
        if self.depth >= MAX_TEMPLATE_DEPTH {
            return Err(CoreError::TemplateError(
                "template nesting depth exceeded".to_string(),
            ));
        }
        self.depth += 1;
        let res = self.parse_if_inner(cond_src);
        self.depth -= 1;
        res
    }

    fn parse_if_inner(&mut self, cond_src: &str) -> Result<Node, CoreError> {
        let cond = parse_pipeline(cond_src)?;
        let then_body = self.parse_list(&["else", "end"])?;
        let else_body = match self.peek_action().map(ToString::to_string) {
            Some(ref s) if s == "end" => {
                self.pos += 1;
                Vec::new()
            }
            Some(ref act) if strip_keyword(act, "else if").is_some() => {
                let rest = strip_keyword(act, "else if")
                    .unwrap_or_default()
                    .to_string();
                self.pos += 1;
                vec![self.parse_if(&rest)?]
            }
            Some(ref s) if s == "else" => {
                self.pos += 1;
                let body = self.parse_list(&["end"])?;
                self.expect_end("if")?;
                body
            }
            other => {
                return Err(CoreError::TemplateError(format!(
                    "expected 'else' or 'end' for if, got {other:?}"
                )));
            }
        };
        Ok(Node::If {
            cond,
            then_body,
            else_body,
        })
    }

    fn parse_range(&mut self, seq_src: &str) -> Result<Node, CoreError> {
        let seq = parse_pipeline(seq_src)?;
        let (key_var, val_var) = match seq.decl_vars.len() {
            0 => (None, None),
            1 => (None, Some(seq.decl_vars[0].clone())),
            2 => (
                Some(seq.decl_vars[0].clone()),
                Some(seq.decl_vars[1].clone()),
            ),
            _ => {
                return Err(CoreError::TemplateError(
                    "range supports at most two variables".to_string(),
                ));
            }
        };
        let body = self.parse_list(&["else", "end"])?;
        let else_body = self.parse_optional_else("range")?;
        Ok(Node::Range {
            key_var,
            val_var,
            seq,
            body,
            else_body,
        })
    }

    fn parse_with(&mut self, expr_src: &str) -> Result<Node, CoreError> {
        let expr = parse_pipeline(expr_src)?;
        let body = self.parse_list(&["else", "end"])?;
        let else_body = self.parse_optional_else("with")?;
        Ok(Node::With {
            expr,
            body,
            else_body,
        })
    }

    fn parse_optional_else(&mut self, block: &str) -> Result<Vec<Node>, CoreError> {
        match self.peek_action() {
            Some("end") => {
                self.pos += 1;
                Ok(Vec::new())
            }
            Some("else") => {
                self.pos += 1;
                let body = self.parse_list(&["end"])?;
                self.expect_end(block)?;
                Ok(body)
            }
            other => Err(CoreError::TemplateError(format!(
                "expected 'else' or 'end' for {block}, got {other:?}"
            ))),
        }
    }

    fn expect_end(&mut self, block: &str) -> Result<(), CoreError> {
        match self.peek_action() {
            Some("end") => {
                self.pos += 1;
                Ok(())
            }
            other => Err(CoreError::TemplateError(format!(
                "expected 'end' for {block}, got {other:?}"
            ))),
        }
    }

    fn peek_action(&self) -> Option<&str> {
        match self.items.get(self.pos) {
            Some(TemplateItem::Action(s)) => Some(s.trim()),
            _ => None,
        }
    }
}

fn extract_leading_keyword(s: &str) -> Option<&str> {
    if s == "else" || s == "end" || s == "break" || s == "continue" {
        return Some(s);
    }
    if strip_keyword(s, "else if").is_some() {
        return Some("else");
    }
    None
}

fn strip_keyword<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(kw)?;
    if rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace()) {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn parse_string_arg(s: &str) -> Result<String, CoreError> {
    let terms = tokenize_command(s)?;
    if terms.len() != 1 {
        return Err(CoreError::TemplateError(format!(
            "expected single string argument, got '{s}'"
        )));
    }
    match &terms[0] {
        Term::Literal(TemplateValue::String(v)) => Ok(v.clone()),
        _ => Err(CoreError::TemplateError(format!(
            "expected string literal, got '{s}'"
        ))),
    }
}

fn parse_name_and_optional_pipeline(s: &str) -> Result<(String, Option<Pipeline>), CoreError> {
    let trimmed = s.trim();
    let quote = trimmed
        .chars()
        .next()
        .ok_or_else(|| CoreError::TemplateError("missing template name".to_string()))?;
    if quote != '"' && quote != '`' {
        return Err(CoreError::TemplateError(format!(
            "template name must be a quoted string, got '{trimmed}'"
        )));
    }
    let (name, rest) = read_string_literal(trimmed, quote)?;
    let rest = rest.trim();
    let arg = if rest.is_empty() {
        None
    } else {
        Some(parse_pipeline(rest)?)
    };
    Ok((name, arg))
}

fn parse_pipeline(src: &str) -> Result<Pipeline, CoreError> {
    parse_pipeline_depth(src, 0)
}

fn parse_pipeline_depth(src: &str, depth: usize) -> Result<Pipeline, CoreError> {
    if depth >= MAX_TEMPLATE_DEPTH {
        return Err(CoreError::TemplateError(
            "template pipeline nesting depth exceeded".to_string(),
        ));
    }
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return Err(CoreError::TemplateError("empty pipeline".to_string()));
    }

    // Check optional `$var := ...` or `$a, $b := ...` or `$var = ...` outside quotes/parens
    let (decl_vars, is_assign, expr_src) = split_pipeline_decl(trimmed)?;

    let stages = split_top_level(expr_src, '|')?;
    let mut cmds = Vec::with_capacity(stages.len());
    for stage in stages {
        let terms = tokenize_command_depth(stage.trim(), depth)?;
        if terms.is_empty() {
            return Err(CoreError::TemplateError(format!(
                "empty command in pipeline '{src}'"
            )));
        }
        cmds.push(Command { terms });
    }

    Ok(Pipeline {
        decl_vars,
        is_assign,
        cmds,
    })
}

fn split_pipeline_decl(src: &str) -> Result<(Vec<String>, bool, &str), CoreError> {
    let bytes = src.as_bytes();
    let mut depth = 0usize;
    let mut in_dq = false;
    let mut in_sq = false;
    let mut in_raw = false;
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_dq || in_sq => i += 2,
            b'"' if !in_sq && !in_raw => {
                in_dq = !in_dq;
                i += 1;
            }
            b'\'' if !in_dq && !in_raw => {
                in_sq = !in_sq;
                i += 1;
            }
            b'`' if !in_dq && !in_sq => {
                in_raw = !in_raw;
                i += 1;
            }
            b'(' if !in_dq && !in_sq && !in_raw => {
                depth += 1;
                i += 1;
            }
            b')' if !in_dq && !in_sq && !in_raw => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b':' if !in_dq
                && !in_sq
                && !in_raw
                && depth == 0
                && bytes.get(i + 1) == Some(&b'=') =>
            {
                let lhs = src[..i].trim();
                let rhs = src[i + 2..].trim();
                let vars = parse_var_list(lhs)?;
                return Ok((vars, false, rhs));
            }
            b'=' if !in_dq && !in_sq && !in_raw && depth == 0 => {
                let lhs = src[..i].trim();
                let rhs = src[i + 1..].trim();
                let vars = parse_var_list(lhs)?;
                return Ok((vars, true, rhs));
            }
            b'|' if !in_dq && !in_sq && !in_raw && depth == 0 => break,
            _ => i += 1,
        }
    }
    Ok((Vec::new(), false, src))
}

fn parse_var_list(lhs: &str) -> Result<Vec<String>, CoreError> {
    let mut vars = Vec::new();
    for part in lhs.split(',') {
        let p = part.trim();
        let name = p.strip_prefix('$').ok_or_else(|| {
            CoreError::TemplateError(format!("expected '$var' in declaration, got '{p}'"))
        })?;
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(CoreError::TemplateError(format!(
                "invalid variable name '${name}'"
            )));
        }
        vars.push(name.to_string());
    }
    Ok(vars)
}

fn split_top_level(src: &str, sep: char) -> Result<Vec<&str>, CoreError> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut in_dq = false;
    let mut in_sq = false;
    let mut in_raw = false;
    let bytes = src.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if (in_dq || in_sq) && b == b'\\' {
            i += 2;
            continue;
        }
        match b {
            b'"' if !in_sq && !in_raw => in_dq = !in_dq,
            b'\'' if !in_dq && !in_raw => in_sq = !in_sq,
            b'`' if !in_dq && !in_sq => in_raw = !in_raw,
            b'(' if !in_dq && !in_sq && !in_raw => depth += 1,
            b')' if !in_dq && !in_sq && !in_raw => {
                if depth == 0 {
                    return Err(CoreError::TemplateError("unmatched ')'".to_string()));
                }
                depth -= 1;
            }
            _ if !in_dq && !in_sq && !in_raw && depth == 0 && src[i..].starts_with(sep) => {
                out.push(&src[start..i]);
                i += sep.len_utf8();
                start = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }

    if depth != 0 || in_dq || in_sq || in_raw {
        return Err(CoreError::TemplateError(format!(
            "unclosed delimiter in '{src}'"
        )));
    }
    out.push(&src[start..]);
    Ok(out)
}

fn tokenize_command(src: &str) -> Result<Vec<Term>, CoreError> {
    tokenize_command_depth(src, 0)
}

fn tokenize_command_depth(src: &str, depth: usize) -> Result<Vec<Term>, CoreError> {
    let mut terms = Vec::new();
    let mut rest = src.trim();

    while !rest.is_empty() {
        let ch = rest
            .chars()
            .next()
            .ok_or_else(|| CoreError::TemplateError("unexpected empty token".to_string()))?;
        match ch {
            '"' | '`' => {
                let (s, after) = read_string_literal(rest, ch)?;
                terms.push(Term::Literal(TemplateValue::String(s)));
                rest = after.trim_start();
            }
            '\'' => {
                let (ch_val, after) = read_rune_literal(rest)?;
                terms.push(Term::Literal(TemplateValue::Int(i64::from(ch_val as u32))));
                rest = after.trim_start();
            }
            '(' => {
                let (inner, after) = read_balanced_parens(rest)?;
                let sub = parse_pipeline_depth(inner, depth + 1)?;
                terms.push(Term::Paren(sub));
                rest = after.trim_start();
            }
            '.' => {
                let end = rest[1..]
                    .find(|c: char| c.is_whitespace() || c == ')' || c == '|')
                    .map(|idx| idx + 1)
                    .unwrap_or(rest.len());
                let tok = &rest[..end];
                if tok == "." {
                    terms.push(Term::Dot);
                } else {
                    let fields: Vec<String> =
                        tok[1..].split('.').map(ToString::to_string).collect();
                    if fields.iter().any(String::is_empty) {
                        return Err(CoreError::TemplateError(format!(
                            "invalid field path '{tok}'"
                        )));
                    }
                    terms.push(Term::Field(fields));
                }
                rest = rest[end..].trim_start();
            }
            '$' => {
                let end = rest[1..]
                    .find(|c: char| c.is_whitespace() || c == ')' || c == '|')
                    .map(|idx| idx + 1)
                    .unwrap_or(rest.len());
                let tok = &rest[..end];
                if tok == "$" {
                    terms.push(Term::Root);
                } else {
                    let parts: Vec<&str> = tok[1..].split('.').collect();
                    let var_name = parts[0].to_string();
                    let fields = parts[1..].iter().map(|s| (*s).to_string()).collect();
                    terms.push(Term::Var(var_name, fields));
                }
                rest = rest[end..].trim_start();
            }
            _ => {
                let end = rest
                    .find(|c: char| c.is_whitespace() || c == ')' || c == '|')
                    .unwrap_or(rest.len());
                let tok = &rest[..end];
                terms.push(parse_bare_term(tok)?);
                rest = rest[end..].trim_start();
            }
        }
    }

    Ok(terms)
}

fn read_string_literal(s: &str, quote: char) -> Result<(String, &str), CoreError> {
    let mut out = String::new();
    let mut chars = s[quote.len_utf8()..].char_indices();
    while let Some((idx, ch)) = chars.next() {
        if quote == '`' {
            if ch == '`' {
                let after = &s[1 + idx + 1..];
                return Ok((out, after));
            }
            out.push(ch);
            continue;
        }
        if ch == '"' {
            let after = &s[1 + idx + 1..];
            return Ok((out, after));
        }
        if ch == '\\' {
            let (_, esc) = chars.next().ok_or_else(|| {
                CoreError::TemplateError("unterminated escape in string literal".to_string())
            })?;
            match esc {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                other => out.push(other),
            }
        } else {
            out.push(ch);
        }
    }
    Err(CoreError::TemplateError(
        "unterminated string literal".to_string(),
    ))
}

fn read_rune_literal(s: &str) -> Result<(char, &str), CoreError> {
    let mut chars = s[1..].char_indices();
    let (_, first) = chars
        .next()
        .ok_or_else(|| CoreError::TemplateError("unterminated rune literal".to_string()))?;
    let ch = if first == '\\' {
        let (_, esc) = chars.next().ok_or_else(|| {
            CoreError::TemplateError("unterminated escape in rune literal".to_string())
        })?;
        match esc {
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            '\\' => '\\',
            '\'' => '\'',
            other => other,
        }
    } else {
        first
    };
    let (end_idx, close) = chars
        .next()
        .ok_or_else(|| CoreError::TemplateError("unterminated rune literal".to_string()))?;
    if close != '\'' {
        return Err(CoreError::TemplateError(
            "rune literal must contain one character".to_string(),
        ));
    }
    Ok((ch, &s[1 + end_idx + 1..]))
}

fn read_balanced_parens(s: &str) -> Result<(&str, &str), CoreError> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_dq = false;
    let mut in_sq = false;
    let mut in_raw = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if (in_dq || in_sq) && b == b'\\' {
            i += 2;
            continue;
        }
        match b {
            b'"' if !in_sq && !in_raw => in_dq = !in_dq,
            b'\'' if !in_dq && !in_raw => in_sq = !in_sq,
            b'`' if !in_dq && !in_sq => in_raw = !in_raw,
            b'(' if !in_dq && !in_sq && !in_raw => depth += 1,
            b')' if !in_dq && !in_sq && !in_raw => {
                depth -= 1;
                if depth == 0 {
                    return Ok((&s[1..i], &s[i + 1..]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    Err(CoreError::TemplateError(
        "unterminated '(' in template".to_string(),
    ))
}

fn parse_bare_term(tok: &str) -> Result<Term, CoreError> {
    match tok {
        "true" => return Ok(Term::Literal(TemplateValue::Bool(true))),
        "false" => return Ok(Term::Literal(TemplateValue::Bool(false))),
        "nil" => return Ok(Term::Literal(TemplateValue::Nil)),
        _ => {}
    }
    if tok.starts_with(|c: char| c.is_ascii_digit() || c == '+' || c == '-') {
        if let Ok(i) = parse_go_int(tok) {
            return Ok(Term::Literal(TemplateValue::Int(i)));
        }
        if let Ok(f) = tok.parse::<f64>() {
            return Ok(Term::Literal(TemplateValue::Float(f)));
        }
    }
    Ok(Term::Ident(tok.to_string()))
}

fn parse_go_int(tok: &str) -> Result<i64, std::num::ParseIntError> {
    let cleaned = tok.replace('_', "");
    if let Some(hex) = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
    {
        i64::from_str_radix(hex, 16)
    } else if let Some(oct) = cleaned
        .strip_prefix("0o")
        .or_else(|| cleaned.strip_prefix("0O"))
    {
        i64::from_str_radix(oct, 8)
    } else if let Some(bin) = cleaned
        .strip_prefix("0b")
        .or_else(|| cleaned.strip_prefix("0B"))
    {
        i64::from_str_radix(bin, 2)
    } else {
        cleaned.parse::<i64>()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Normal,
    Break,
    Continue,
}

struct Executor<'a> {
    root: &'a TemplateValue,
    defines: &'a BTreeMap<String, Vec<Node>>,
    tz: &'a TimeZone,
    depth: usize,
}

impl<'a> Executor<'a> {
    fn eval_nodes(
        &mut self,
        nodes: &[Node],
        dot: &TemplateValue,
        scopes: &mut Vec<BTreeMap<String, TemplateValue>>,
        out: &mut String,
    ) -> Result<Flow, CoreError> {
        if self.depth >= MAX_TEMPLATE_DEPTH {
            return Err(CoreError::TemplateError(
                "template recursion limit exceeded".to_string(),
            ));
        }
        self.depth += 1;
        let res = self.eval_nodes_inner(nodes, dot, scopes, out);
        self.depth -= 1;
        res
    }

    fn eval_nodes_inner(
        &mut self,
        nodes: &[Node],
        dot: &TemplateValue,
        scopes: &mut Vec<BTreeMap<String, TemplateValue>>,
        out: &mut String,
    ) -> Result<Flow, CoreError> {
        for node in nodes {
            match node {
                Node::Text(t) => out.push_str(t),
                Node::Action(pipe) => {
                    let val = self.eval_pipeline(pipe, dot, scopes)?;
                    if pipe.decl_vars.is_empty() {
                        out.push_str(&val.to_display_string());
                    }
                }
                Node::If {
                    cond,
                    then_body,
                    else_body,
                } => {
                    scopes.push(BTreeMap::new());
                    let cond_val = self.eval_pipeline(cond, dot, scopes)?;
                    let branch = if cond_val.is_truthy() {
                        then_body
                    } else {
                        else_body
                    };
                    let flow = self.eval_nodes(branch, dot, scopes, out)?;
                    scopes.pop();
                    if flow != Flow::Normal {
                        return Ok(flow);
                    }
                }
                Node::With {
                    expr,
                    body,
                    else_body,
                } => {
                    scopes.push(BTreeMap::new());
                    let val = self.eval_pipeline(expr, dot, scopes)?;
                    let flow = if val.is_truthy() {
                        self.eval_nodes(body, &val, scopes, out)?
                    } else {
                        self.eval_nodes(else_body, dot, scopes, out)?
                    };
                    scopes.pop();
                    if flow != Flow::Normal {
                        return Ok(flow);
                    }
                }
                Node::Range {
                    key_var,
                    val_var,
                    seq,
                    body,
                    else_body,
                } => {
                    let seq_val = self.eval_pipeline_raw(seq, dot, scopes)?;
                    let entries: Vec<(TemplateValue, TemplateValue)> = match seq_val {
                        TemplateValue::List(items) => items
                            .into_iter()
                            .enumerate()
                            .map(|(i, v)| (TemplateValue::Int(i as i64), v))
                            .collect(),
                        TemplateValue::Map(map) => map
                            .into_iter()
                            .map(|(k, v)| (TemplateValue::String(k), v))
                            .collect(),
                        TemplateValue::Int(n) if n >= 0 => {
                            if n > 1_000_000 {
                                return Err(CoreError::TemplateError(format!(
                                    "range over integer {n} exceeds safe limit"
                                )));
                            }
                            (0..n)
                                .map(|i| (TemplateValue::Int(i), TemplateValue::Int(i)))
                                .collect()
                        }
                        TemplateValue::Nil => Vec::new(),
                        other => {
                            return Err(CoreError::TemplateError(format!(
                                "cannot range over {}",
                                other.to_display_string()
                            )));
                        }
                    };
                    if entries.is_empty() {
                        scopes.push(BTreeMap::new());
                        let flow = self.eval_nodes(else_body, dot, scopes, out)?;
                        scopes.pop();
                        if flow != Flow::Normal {
                            return Ok(flow);
                        }
                    } else {
                        for (k, v) in entries {
                            let mut iter_scope = BTreeMap::new();
                            if let Some(kv) = key_var {
                                iter_scope.insert(kv.clone(), k);
                            }
                            if let Some(vv) = val_var {
                                iter_scope.insert(vv.clone(), v.clone());
                            }
                            scopes.push(iter_scope);
                            let flow = self.eval_nodes(body, &v, scopes, out)?;
                            scopes.pop();
                            match flow {
                                Flow::Normal | Flow::Continue => {}
                                Flow::Break => break,
                            }
                        }
                    }
                }
                Node::TemplateCall { name, arg } => {
                    if self.depth >= MAX_TEMPLATE_DEPTH {
                        return Err(CoreError::TemplateError(
                            "template recursion limit exceeded".to_string(),
                        ));
                    }
                    let body = self.defines.get(name).ok_or_else(|| {
                        CoreError::TemplateError(format!("undefined template '{name}'"))
                    })?;
                    let sub_dot = match arg {
                        Some(p) => self.eval_pipeline(p, dot, scopes)?,
                        None => TemplateValue::Nil,
                    };
                    self.depth += 1;
                    let mut sub_scopes = vec![BTreeMap::new()];
                    let res = self.eval_nodes(body, &sub_dot, &mut sub_scopes, out);
                    self.depth -= 1;
                    let _ = res?;
                }
                Node::Break => return Ok(Flow::Break),
                Node::Continue => return Ok(Flow::Continue),
            }
        }
        Ok(Flow::Normal)
    }

    fn eval_pipeline(
        &mut self,
        pipe: &Pipeline,
        dot: &TemplateValue,
        scopes: &mut [BTreeMap<String, TemplateValue>],
    ) -> Result<TemplateValue, CoreError> {
        let val = self.eval_pipeline_raw(pipe, dot, scopes)?;
        if let Some(var_name) = pipe.decl_vars.first() {
            if pipe.is_assign {
                assign_var(scopes, var_name, val.clone())?;
            } else if let Some(top) = scopes.last_mut() {
                top.insert(var_name.clone(), val.clone());
            }
        }
        Ok(val)
    }

    fn eval_pipeline_raw(
        &mut self,
        pipe: &Pipeline,
        dot: &TemplateValue,
        scopes: &mut [BTreeMap<String, TemplateValue>],
    ) -> Result<TemplateValue, CoreError> {
        let mut piped: Option<TemplateValue> = None;
        for cmd in &pipe.cmds {
            let val = self.eval_command(cmd, piped.take(), dot, scopes)?;
            piped = Some(val);
        }
        Ok(piped.unwrap_or(TemplateValue::Nil))
    }

    fn eval_command(
        &mut self,
        cmd: &Command,
        piped_arg: Option<TemplateValue>,
        dot: &TemplateValue,
        scopes: &mut [BTreeMap<String, TemplateValue>],
    ) -> Result<TemplateValue, CoreError> {
        let head = &cmd.terms[0];
        if let Term::Ident(fn_name) = head {
            let mut args = Vec::with_capacity(cmd.terms.len());
            for term in &cmd.terms[1..] {
                args.push(self.eval_term(term, dot, scopes)?);
            }
            if let Some(p) = piped_arg {
                args.push(p);
            }
            return self.call_builtin(fn_name, &args);
        }

        if cmd.terms.len() > 1 || piped_arg.is_some() {
            return Err(CoreError::TemplateError(
                "non-function term cannot accept arguments".to_string(),
            ));
        }
        self.eval_term(head, dot, scopes)
    }

    fn eval_term(
        &mut self,
        term: &Term,
        dot: &TemplateValue,
        scopes: &mut [BTreeMap<String, TemplateValue>],
    ) -> Result<TemplateValue, CoreError> {
        match term {
            Term::Literal(v) => Ok(v.clone()),
            Term::Dot => Ok(dot.clone()),
            Term::Root => Ok(self.root.clone()),
            Term::Field(path) => resolve_field_path(dot, path),
            Term::Var(name, path) => {
                let base = lookup_var(scopes, name).ok_or_else(|| {
                    CoreError::TemplateError(format!("undefined variable '${name}'"))
                })?;
                if path.is_empty() {
                    Ok(base)
                } else {
                    resolve_field_path(&base, path)
                }
            }
            Term::Paren(pipe) => {
                if self.depth >= MAX_TEMPLATE_DEPTH {
                    return Err(CoreError::TemplateError(
                        "template recursion limit exceeded".to_string(),
                    ));
                }
                self.depth += 1;
                let res = self.eval_pipeline(pipe, dot, scopes);
                self.depth -= 1;
                res
            }
            Term::Ident(name) => self.call_builtin(name, &[]),
        }
    }

    fn call_builtin(&self, name: &str, args: &[TemplateValue]) -> Result<TemplateValue, CoreError> {
        match name {
            // pkg/tplfunc functions
            "repeat" => {
                const MAX_REPEAT_BYTES: usize = 1024 * 1024;
                expect_arity(name, args, 2)?;
                let s = as_string(&args[0]);
                let n = as_i64(&args[1])?;
                if !(0..=100_000).contains(&n) {
                    return Err(CoreError::TemplateError(format!(
                        "repeat count {n} out of range 0..=100000"
                    )));
                }
                let out_bytes = s.len().saturating_mul(n as usize);
                if out_bytes > MAX_REPEAT_BYTES {
                    return Err(CoreError::TemplateError(format!(
                        "repeat output size {out_bytes} exceeds maximum {MAX_REPEAT_BYTES} bytes"
                    )));
                }
                Ok(TemplateValue::String(s.repeat(n as usize)))
            }
            "replace" => {
                if args.is_empty() {
                    return Err(CoreError::TemplateError(
                        "replace() requires at least 1 argument".to_string(),
                    ));
                }
                let s = as_string(&args[0]);
                let pairs: Vec<String> = args[1..].iter().map(as_string).collect();
                Ok(TemplateValue::String(tpl_replace(&s, &pairs)?))
            }
            "upper" => {
                expect_arity(name, args, 1)?;
                Ok(TemplateValue::String(as_string(&args[0]).to_uppercase()))
            }
            "lower" => {
                expect_arity(name, args, 1)?;
                Ok(TemplateValue::String(as_string(&args[0]).to_lowercase()))
            }
            "snakecase" => {
                expect_arity(name, args, 1)?;
                Ok(TemplateValue::String(tpl_snakecase(&as_string(&args[0]))))
            }
            "camelcase" => {
                expect_arity(name, args, 1)?;
                Ok(TemplateValue::String(tpl_camelcase(&as_string(&args[0]))))
            }
            "kebabcase" => {
                expect_arity(name, args, 1)?;
                Ok(TemplateValue::String(tpl_kebabcase(&as_string(&args[0]))))
            }
            "filenamify" => {
                if args.is_empty() {
                    return Err(CoreError::TemplateError(
                        "filenamify() requires at least 1 argument".to_string(),
                    ));
                }
                if args.len() > 2 {
                    return Ok(TemplateValue::String("invalid-MaxLength".to_string()));
                }
                let s = as_string(&args[0]);
                let max_len = if args.len() == 2 {
                    Some(as_i64(&args[1])?)
                } else {
                    None
                };
                Ok(TemplateValue::String(tpl_filenamify(&s, max_len)))
            }
            "rand" => {
                expect_arity(name, args, 2)?;
                let min = as_i64(&args[0])?;
                let max = as_i64(&args[1])?;
                if max <= min {
                    return Err(CoreError::TemplateError(format!(
                        "rand({min}, {max}) requires max > min"
                    )));
                }
                let span = (max as i128 - min as i128) as u64;
                let mut buf = [0u8; 8];
                getrandom::fill(&mut buf)
                    .map_err(|e| CoreError::TemplateError(format!("RNG failed in rand(): {e}")))?;
                let val = (u64::from_le_bytes(buf) % span) as i128 + (min as i128);
                Ok(TemplateValue::Int(val as i64))
            }
            "now" => {
                expect_arity(name, args, 0)?;
                Ok(TemplateValue::Int(Timestamp::now().as_second()))
            }
            "formatDate" => {
                if args.is_empty() || args.len() > 2 {
                    return Err(CoreError::TemplateError(
                        "formatDate() requires 1 or 2 arguments".to_string(),
                    ));
                }
                let unix = as_i64(&args[0])?;
                let layout = if args.len() == 2 {
                    as_string(&args[1])
                } else {
                    "20060102150405".to_string()
                };
                Ok(TemplateValue::String(format_go_date(
                    unix, &layout, self.tz,
                )?))
            }
            // Go text/template standard builtins
            "and" => {
                let mut last = TemplateValue::Bool(false);
                for a in args {
                    last = a.clone();
                    if !a.is_truthy() {
                        return Ok(last);
                    }
                }
                Ok(last)
            }
            "or" => {
                let mut last = TemplateValue::Bool(false);
                for a in args {
                    last = a.clone();
                    if a.is_truthy() {
                        return Ok(last);
                    }
                }
                Ok(last)
            }
            "not" => {
                expect_arity(name, args, 1)?;
                Ok(TemplateValue::Bool(!args[0].is_truthy()))
            }
            "eq" => {
                if args.len() < 2 {
                    return Err(CoreError::TemplateError(
                        "eq requires at least 2 arguments".to_string(),
                    ));
                }
                let first = &args[0];
                Ok(TemplateValue::Bool(
                    args[1..].iter().any(|other| values_eq(first, other)),
                ))
            }
            "ne" => {
                expect_arity(name, args, 2)?;
                Ok(TemplateValue::Bool(!values_eq(&args[0], &args[1])))
            }
            "lt" => {
                expect_arity(name, args, 2)?;
                Ok(TemplateValue::Bool(
                    compare_values(&args[0], &args[1])? == std::cmp::Ordering::Less,
                ))
            }
            "le" => {
                expect_arity(name, args, 2)?;
                Ok(TemplateValue::Bool(
                    compare_values(&args[0], &args[1])? != std::cmp::Ordering::Greater,
                ))
            }
            "gt" => {
                expect_arity(name, args, 2)?;
                Ok(TemplateValue::Bool(
                    compare_values(&args[0], &args[1])? == std::cmp::Ordering::Greater,
                ))
            }
            "ge" => {
                expect_arity(name, args, 2)?;
                Ok(TemplateValue::Bool(
                    compare_values(&args[0], &args[1])? != std::cmp::Ordering::Less,
                ))
            }
            "print" => {
                let out: String = args.iter().map(TemplateValue::to_display_string).collect();
                Ok(TemplateValue::String(out))
            }
            "println" => {
                let parts: Vec<String> =
                    args.iter().map(TemplateValue::to_display_string).collect();
                Ok(TemplateValue::String(format!("{}\n", parts.join(" "))))
            }
            "printf" => {
                if args.is_empty() {
                    return Err(CoreError::TemplateError(
                        "printf requires format string".to_string(),
                    ));
                }
                let fmt_str = as_string(&args[0]);
                Ok(TemplateValue::String(go_printf(&fmt_str, &args[1..])?))
            }
            "len" => {
                expect_arity(name, args, 1)?;
                let n = match &args[0] {
                    TemplateValue::String(s) => s.len(),
                    TemplateValue::List(l) => l.len(),
                    TemplateValue::Map(m) => m.len(),
                    TemplateValue::Nil => 0,
                    other => {
                        return Err(CoreError::TemplateError(format!(
                            "len of unsupported type {}",
                            other.to_display_string()
                        )));
                    }
                };
                Ok(TemplateValue::Int(n as i64))
            }
            "index" => {
                if args.is_empty() {
                    return Err(CoreError::TemplateError(
                        "index requires at least 1 argument".to_string(),
                    ));
                }
                let mut cur = args[0].clone();
                for key in &args[1..] {
                    cur = match (&cur, key) {
                        (TemplateValue::List(l), TemplateValue::Int(idx)) => {
                            let u = usize::try_from(*idx).map_err(|_| {
                                CoreError::TemplateError(format!("index {idx} out of range"))
                            })?;
                            l.get(u).cloned().ok_or_else(|| {
                                CoreError::TemplateError(format!("index {idx} out of range"))
                            })?
                        }
                        (TemplateValue::Map(m), TemplateValue::String(k)) => {
                            m.get(k).cloned().unwrap_or(TemplateValue::Nil)
                        }
                        (TemplateValue::String(s), TemplateValue::Int(idx)) => {
                            let u = usize::try_from(*idx).map_err(|_| {
                                CoreError::TemplateError(format!("index {idx} out of range"))
                            })?;
                            let byte = s.as_bytes().get(u).ok_or_else(|| {
                                CoreError::TemplateError(format!("index {idx} out of range"))
                            })?;
                            TemplateValue::Int(i64::from(*byte))
                        }
                        _ => {
                            return Err(CoreError::TemplateError(
                                "invalid index target/key".to_string(),
                            ));
                        }
                    };
                }
                Ok(cur)
            }
            "slice" => {
                if args.len() < 2 || args.len() > 3 {
                    return Err(CoreError::TemplateError(
                        "slice requires 2 or 3 arguments".to_string(),
                    ));
                }
                let start = as_i64(&args[1])?;
                let end = if args.len() == 3 {
                    Some(as_i64(&args[2])?)
                } else {
                    None
                };
                match &args[0] {
                    TemplateValue::List(l) => {
                        let s = usize::try_from(start).map_err(|_| {
                            CoreError::TemplateError(format!("slice index {start} out of range"))
                        })?;
                        if s > l.len() {
                            return Err(CoreError::TemplateError(format!(
                                "slice index {start} out of range"
                            )));
                        }
                        let e = match end {
                            Some(v) => {
                                let eu = usize::try_from(v).map_err(|_| {
                                    CoreError::TemplateError(format!(
                                        "slice index {v} out of range"
                                    ))
                                })?;
                                if eu > l.len() {
                                    return Err(CoreError::TemplateError(format!(
                                        "slice index {v} out of range"
                                    )));
                                }
                                eu
                            }
                            None => l.len(),
                        };
                        if s > e {
                            return Err(CoreError::TemplateError("invalid slice bounds".into()));
                        }
                        Ok(TemplateValue::List(l[s..e].to_vec()))
                    }
                    TemplateValue::String(str_val) => {
                        let s = usize::try_from(start).map_err(|_| {
                            CoreError::TemplateError(format!("slice index {start} out of range"))
                        })?;
                        if s > str_val.len() {
                            return Err(CoreError::TemplateError(format!(
                                "slice index {start} out of range"
                            )));
                        }
                        let e = match end {
                            Some(v) => {
                                let eu = usize::try_from(v).map_err(|_| {
                                    CoreError::TemplateError(format!(
                                        "slice index {v} out of range"
                                    ))
                                })?;
                                if eu > str_val.len() {
                                    return Err(CoreError::TemplateError(format!(
                                        "slice index {v} out of range"
                                    )));
                                }
                                eu
                            }
                            None => str_val.len(),
                        };
                        if s > e || !str_val.is_char_boundary(s) || !str_val.is_char_boundary(e) {
                            return Err(CoreError::TemplateError(
                                "invalid string slice bounds".into(),
                            ));
                        }
                        Ok(TemplateValue::String(str_val[s..e].to_string()))
                    }
                    _ => Err(CoreError::TemplateError(
                        "slice target must be list or string".into(),
                    )),
                }
            }
            "html" => {
                let s = args.iter().map(as_string).collect::<Vec<_>>().join("");
                let escaped = s
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('"', "&#34;")
                    .replace('\'', "&#39;");
                Ok(TemplateValue::String(escaped))
            }
            "urlquery" => {
                let s = args.iter().map(as_string).collect::<Vec<_>>().join("");
                let encoded: String = url::form_urlencoded::byte_serialize(s.as_bytes()).collect();
                Ok(TemplateValue::String(encoded))
            }
            _ => Err(CoreError::TemplateError(format!(
                "unknown template function '{name}'"
            ))),
        }
    }
}

fn expect_arity(name: &str, args: &[TemplateValue], expected: usize) -> Result<(), CoreError> {
    if args.len() != expected {
        return Err(CoreError::TemplateError(format!(
            "{name}() expected {expected} args, got {}",
            args.len()
        )));
    }
    Ok(())
}

fn as_string(val: &TemplateValue) -> String {
    match val {
        TemplateValue::String(s) => s.clone(),
        TemplateValue::Nil => String::new(),
        other => other.to_display_string(),
    }
}

fn as_i64(val: &TemplateValue) -> Result<i64, CoreError> {
    match val {
        TemplateValue::Int(i) => Ok(*i),
        TemplateValue::Float(f) => Ok(*f as i64),
        TemplateValue::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|e| CoreError::TemplateError(format!("cannot convert '{s}' to int: {e}"))),
        TemplateValue::Bool(b) => Ok(i64::from(*b)),
        other => Err(CoreError::TemplateError(format!(
            "cannot convert {} to int",
            other.to_display_string()
        ))),
    }
}

fn values_eq(a: &TemplateValue, b: &TemplateValue) -> bool {
    match (a, b) {
        (TemplateValue::Nil, TemplateValue::Nil) => true,
        (TemplateValue::Bool(x), TemplateValue::Bool(y)) => x == y,
        (TemplateValue::Int(x), TemplateValue::Int(y)) => x == y,
        (TemplateValue::Float(x), TemplateValue::Float(y)) => x == y,
        (TemplateValue::Int(x), TemplateValue::Float(y)) => (*x as f64) == *y,
        (TemplateValue::Float(x), TemplateValue::Int(y)) => *x == (*y as f64),
        (TemplateValue::String(x), TemplateValue::String(y)) => x == y,
        (TemplateValue::List(x), TemplateValue::List(y)) => x == y,
        (TemplateValue::Map(x), TemplateValue::Map(y)) => x == y,
        _ => false,
    }
}

fn compare_values(a: &TemplateValue, b: &TemplateValue) -> Result<std::cmp::Ordering, CoreError> {
    match (a, b) {
        (TemplateValue::Int(x), TemplateValue::Int(y)) => Ok(x.cmp(y)),
        (TemplateValue::Float(x), TemplateValue::Float(y)) => x
            .partial_cmp(y)
            .ok_or_else(|| CoreError::TemplateError("cannot compare NaN float".to_string())),
        (TemplateValue::Int(x), TemplateValue::Float(y)) => (*x as f64)
            .partial_cmp(y)
            .ok_or_else(|| CoreError::TemplateError("cannot compare NaN float".to_string())),
        (TemplateValue::Float(x), TemplateValue::Int(y)) => x
            .partial_cmp(&(*y as f64))
            .ok_or_else(|| CoreError::TemplateError("cannot compare NaN float".to_string())),
        (TemplateValue::String(x), TemplateValue::String(y)) => Ok(x.cmp(y)),
        _ => Err(CoreError::TemplateError(
            "incompatible types for comparison".to_string(),
        )),
    }
}

fn resolve_field_path(base: &TemplateValue, path: &[String]) -> Result<TemplateValue, CoreError> {
    let mut cur = base;
    for seg in path {
        match cur {
            TemplateValue::Map(map) => match map.get(seg) {
                Some(v) => cur = v,
                None => return Ok(TemplateValue::Nil),
            },
            TemplateValue::Nil => return Ok(TemplateValue::Nil),
            other => {
                return Err(CoreError::TemplateError(format!(
                    "cannot access field '.{seg}' on {}",
                    other.to_display_string()
                )));
            }
        }
    }
    Ok(cur.clone())
}

fn lookup_var(scopes: &[BTreeMap<String, TemplateValue>], name: &str) -> Option<TemplateValue> {
    for scope in scopes.iter().rev() {
        if let Some(val) = scope.get(name) {
            return Some(val.clone());
        }
    }
    None
}

fn assign_var(
    scopes: &mut [BTreeMap<String, TemplateValue>],
    name: &str,
    val: TemplateValue,
) -> Result<(), CoreError> {
    for scope in scopes.iter_mut().rev() {
        if let Some(slot) = scope.get_mut(name) {
            *slot = val;
            return Ok(());
        }
    }
    Err(CoreError::TemplateError(format!(
        "assignment to undefined variable '${name}'"
    )))
}

const MAX_PRINTF_WIDTH: usize = 1_000_000;

fn parse_printf_bound(digits: &str, kind: &str) -> Result<usize, CoreError> {
    if digits.is_empty() {
        return Ok(0);
    }
    let val: usize = digits.parse().map_err(|_| {
        CoreError::TemplateError(format!(
            "printf {kind} '{digits}' exceeds maximum {MAX_PRINTF_WIDTH}"
        ))
    })?;
    if val > MAX_PRINTF_WIDTH {
        return Err(CoreError::TemplateError(format!(
            "printf {kind} {val} exceeds maximum {MAX_PRINTF_WIDTH}"
        )));
    }
    Ok(val)
}

fn go_printf(fmt_str: &str, args: &[TemplateValue]) -> Result<String, CoreError> {
    let mut out = String::new();
    let mut arg_idx = 0usize;
    let chars: Vec<char> = fmt_str.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] != '%' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= chars.len() {
            return Err(CoreError::TemplateError(
                "dangling '%' in printf".to_string(),
            ));
        }
        if chars[i] == '%' {
            out.push('%');
            i += 1;
            continue;
        }

        // Parse optional flags ('0', '-', '+'), width, and precision
        let mut zero_pad = false;
        let mut left_align = false;
        while i < chars.len() && matches!(chars[i], '0' | '-' | '+' | ' ' | '#') {
            if chars[i] == '0' {
                zero_pad = true;
            }
            if chars[i] == '-' {
                left_align = true;
            }
            i += 1;
        }
        let mut width_str = String::new();
        while i < chars.len() && chars[i].is_ascii_digit() {
            width_str.push(chars[i]);
            i += 1;
        }
        let width = parse_printf_bound(&width_str, "width")?;

        let mut prec: Option<usize> = None;
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            let mut p_str = String::new();
            while i < chars.len() && chars[i].is_ascii_digit() {
                p_str.push(chars[i]);
                i += 1;
            }
            prec = Some(parse_printf_bound(&p_str, "precision")?);
        }

        if i >= chars.len() {
            return Err(CoreError::TemplateError(
                "incomplete format verb in printf".to_string(),
            ));
        }
        let verb = chars[i];
        i += 1;
        let val = args.get(arg_idx).ok_or_else(|| {
            CoreError::TemplateError("not enough arguments for printf".to_string())
        })?;
        arg_idx += 1;

        let formatted = match verb {
            's' | 'v' => val.to_display_string(),
            'q' => format!("{:?}", val.to_display_string()),
            'd' => format!("{}", as_i64(val)?),
            'x' | 'X' | 'o' | 'b' => format_signed_radix(as_i64(val)?, verb),
            't' => format!("{}", val.is_truthy()),
            'f' => {
                let f = match val {
                    TemplateValue::Float(x) => *x,
                    TemplateValue::Int(x) => *x as f64,
                    _ => {
                        return Err(CoreError::TemplateError(
                            "printf %f requires numeric arg".to_string(),
                        ));
                    }
                };
                match prec {
                    Some(p) => format!("{f:.p$}"),
                    None => format!("{f:.6}"),
                }
            }
            other => {
                return Err(CoreError::TemplateError(format!(
                    "unsupported printf verb '%{other}'"
                )));
            }
        };

        if width > formatted.len() {
            let pad_len = width - formatted.len();
            if left_align {
                out.push_str(&formatted);
                for _ in 0..pad_len {
                    out.push(' ');
                }
            } else if zero_pad {
                if let Some(rest) = formatted.strip_prefix('-') {
                    out.push('-');
                    for _ in 0..pad_len {
                        out.push('0');
                    }
                    out.push_str(rest);
                } else {
                    for _ in 0..pad_len {
                        out.push('0');
                    }
                    out.push_str(&formatted);
                }
            } else {
                for _ in 0..pad_len {
                    out.push(' ');
                }
                out.push_str(&formatted);
            }
        } else {
            out.push_str(&formatted);
        }
    }
    Ok(out)
}

fn format_signed_radix(n: i64, verb: char) -> String {
    let mag = n.unsigned_abs();
    let prefix = if n < 0 { "-" } else { "" };
    match verb {
        'x' => format!("{prefix}{mag:x}"),
        'X' => format!("{prefix}{mag:X}"),
        'o' => format!("{prefix}{mag:o}"),
        'b' => format!("{prefix}{mag:b}"),
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use crate::config::DEFAULT_DL_TEMPLATE;

    use super::*;

    #[test]
    fn renders_default_dl_template_and_binary_bytes() {
        assert_eq!(format_binary_bytes(512), "512 B");
        assert_eq!(format_binary_bytes(1536), "1.50 KB");
        assert_eq!(format_binary_bytes(5 * 1024 * 1024), "5.00 MB");

        let ctx = FileTemplateContext::from_raw(
            123456,
            789,
            1_700_000_000,
            "my:bad/file?.mp4",
            "caption",
            2_097_152,
            1_700_000_100,
        );
        let rendered = TemplateRenderer::render_file_template(DEFAULT_DL_TEMPLATE, &ctx)
            .expect("render default");
        assert_eq!(rendered, "123456_789_my!bad!file!.mp4");
        assert_eq!(ctx.file_size, "2.00 MB");
    }

    #[test]
    fn matches_pkg_tplfunc_string_and_math_tests() {
        let m = TemplateValue::Map(BTreeMap::from([
            ("S".into(), TemplateValue::String("test".into())),
            ("N".into(), TemplateValue::Int(2)),
        ]));
        assert_eq!(
            TemplateRenderer::render(r#"{{ repeat .S .N }}"#, &m).expect("repeat"),
            "testtest"
        );
        assert_eq!(
            TemplateRenderer::render(r#"{{ repeat .S 0 }}"#, &m).expect("repeat 0"),
            ""
        );

        assert_eq!(
            TemplateRenderer::render(r#"{{ replace .S "t" "T" "e" "E" "s" "S" }}"#, &m)
                .expect("replace"),
            "TEST"
        );
        assert!(TemplateRenderer::render(r#"{{ replace .S "t" "T" "e" }}"#, &m).is_err());

        assert_eq!(
            TemplateRenderer::render(r#"{{ upper .S }}"#, &m).expect("upper"),
            "TEST"
        );
        assert_eq!(
            TemplateRenderer::render(r#"{{ lower "TEST" }}"#, &m).expect("lower"),
            "test"
        );

        assert_eq!(tpl_snakecase(""), "");
        assert_eq!(tpl_snakecase("test"), "test");
        assert_eq!(tpl_snakecase("TEST"), "test");
        assert_eq!(tpl_snakecase("testTest"), "test_test");
        assert_eq!(tpl_snakecase("TestTest"), "test_test");
        assert_eq!(tpl_snakecase("JSONData"), "json_data");

        assert_eq!(tpl_camelcase(""), "");
        assert_eq!(tpl_camelcase("test"), "Test");
        assert_eq!(tpl_camelcase("TEST"), "Test");
        assert_eq!(tpl_camelcase("test_test"), "TestTest");
        assert_eq!(tpl_camelcase("TestTest"), "TestTest");

        assert_eq!(tpl_kebabcase(""), "");
        assert_eq!(tpl_kebabcase("test"), "test");
        assert_eq!(tpl_kebabcase("TEST"), "test");
        assert_eq!(tpl_kebabcase("testTest"), "test-test");
        assert_eq!(tpl_kebabcase("TestTest"), "test-test");

        assert_eq!(tpl_filenamify("CON", None), "CON!");
        assert_eq!(tpl_filenamify("...foo//bar??", None), "foo!bar");
        assert_eq!(tpl_filenamify("abcdef", Some(3)), "abc");
        assert_eq!(tpl_filenamify("///", None), "!");
        assert_eq!(tpl_filenamify("", None), "invalid-filename");
        assert_eq!(
            TemplateRenderer::render(r#"{{ filenamify "a" 1 2 }}"#, &m).expect("max args"),
            "invalid-MaxLength"
        );

        let r: i64 = TemplateRenderer::render(r#"{{ rand 95 100 }}"#, &m)
            .expect("rand")
            .parse()
            .expect("int");
        assert!((95..100).contains(&r));
        assert!(TemplateRenderer::render(r#"{{ rand 0 0 }}"#, &m).is_err());
    }

    #[test]
    fn matches_pkg_tplfunc_date_tests_in_utc() {
        let compiled = TemplateRenderer::compile(r#"{{ formatDate 0 }}"#).expect("compile");
        assert_eq!(
            compiled
                .render_with_tz(&TemplateValue::Nil, &TimeZone::UTC)
                .expect("render"),
            "19700101000000"
        );

        for (unix, layout, want) in [
            (0i64, "2006-01-02 15:04:05", "1970-01-01 00:00:00"),
            (1, "2006-01-02 15:04:05", "1970-01-01 00:00:01"),
            (1_000_000_000, "2006-01-02 15:04:05", "2001-09-09 01:46:40"),
            (
                0,
                "Mon, 02 Jan 2006 15:04:05 MST",
                "Thu, 01 Jan 1970 00:00:00 UTC",
            ),
            (
                1,
                "Mon, 02 Jan 2006 15:04:05 MST",
                "Thu, 01 Jan 1970 00:00:01 UTC",
            ),
            (
                1_000_000_000,
                "Mon, 02 Jan 2006 15:04:05 MST",
                "Sun, 09 Sep 2001 01:46:40 UTC",
            ),
            (1_000_000_000, "20060102150405", "20010909014640"),
            (10_000_000_000, "20060102150405", "22861120174640"),
        ] {
            let src = format!(r#"{{{{ formatDate {unix} "{layout}" }}}}"#);
            let tpl = TemplateRenderer::compile(&src).expect("compile");
            let got = tpl
                .render_with_tz(&TemplateValue::Nil, &TimeZone::UTC)
                .expect("render");
            assert_eq!(got, want);
        }
    }

    #[test]
    fn supports_pipelines_whitespace_trim_variables_control_and_define() {
        let ctx = FileTemplateContext::from_raw(
            7,
            42,
            1_700_000_000,
            "My File Name.txt",
            "hello",
            1024,
            1_700_000_050,
        );
        let tpl = r#"
{{- /* strip comments and whitespace */ -}}
{{ define "prefix" }}[{{ .DialogID }}]{{ end -}}
{{ template "prefix" . }}-
{{- $clean := replace .FileName " " "_" | lower -}}
{{ if gt .MessageID 10 }}{{ printf "%04d_%s" .MessageID $clean }}{{ else }}small{{ end -}}
"#;
        let out = TemplateRenderer::render_file_template(tpl, &ctx).expect("render");
        assert_eq!(out, "[7]-0042_my_file_name.txt");

        // range + else + with
        let list_ctx = TemplateValue::Map(BTreeMap::from([(
            "Items".into(),
            TemplateValue::List(vec![
                TemplateValue::String("a".into()),
                TemplateValue::String("b".into()),
            ]),
        )]));
        let ranged = TemplateRenderer::render(
            r#"{{ range $i, $v := .Items }}{{ $i }}:{{ $v }};{{ end }}"#,
            &list_ctx,
        )
        .expect("range");
        assert_eq!(ranged, "0:a;1:b;");

        let empty_with =
            TemplateRenderer::render(r#"{{ with .Missing }}yes{{ else }}no{{ end }}"#, &list_ctx)
                .expect("with");
        assert_eq!(empty_with, "no");

        let std_builtins = TemplateRenderer::render(
            r#"{{ block "hdr" . }}[{{ len .Items }}|{{ index .Items 1 }}|{{ slice .Items 0 1 | len }}|{{ if and (eq 1 1) (ne 1 2) (lt 1 2) (le 2 2) (gt 3 2) (ge 3 3) (not false) }}ok{{ else if true }}alt{{ end }}|{{ html "<a>" }}|{{ urlquery "a b" }}]{{ end }}"#,
            &list_ctx,
        )
        .expect("std builtins");
        assert_eq!(std_builtins, "[2|b|1|ok|&lt;a&gt;|a+b]");
    }

    #[test]
    fn hardening_depth_limits_and_go_template_parity_fixes() {
        // 1. Deeply nested control blocks and parenthesized pipelines hit depth limit cleanly
        let deep_if = format!(
            "{}{}",
            "{{ if true }}".repeat(5000),
            "{{ end }}".repeat(5000)
        );
        assert!(TemplateRenderer::compile(&deep_if).is_err());

        let deep_else_if = format!(
            "{{{{ if false }}}}a{}{}c{{{{ end }}}}",
            "{{ else if false }}b".repeat(500),
            "{{ else }}"
        );
        assert!(TemplateRenderer::compile(&deep_else_if).is_err());

        let deep_parens = format!("{{{{ {}1{} }}}}", "(".repeat(500), ")".repeat(500));
        assert!(TemplateRenderer::compile(&deep_parens).is_err());

        // 2. replace with empty old matches Go strings.NewReplacer
        assert_eq!(
            TemplateRenderer::render(r#"{{ replace "ab" "" "X" }}"#, &TemplateValue::Nil)
                .expect("replace empty old"),
            "XaXbX"
        );
        assert_eq!(
            TemplateRenderer::render(r#"{{ replace "" "" "X" }}"#, &TemplateValue::Nil)
                .expect("replace empty target"),
            "X"
        );
        assert_eq!(
            TemplateRenderer::render(r#"{{ replace "ab" "a" "Y" "" "X" }}"#, &TemplateValue::Nil)
                .expect("replace multi pair with empty"),
            "YXbX"
        );

        // 3. range 0 enters else branch; negative int returns error
        assert_eq!(
            TemplateRenderer::render(
                r#"{{ range 0 }}x{{ else }}empty{{ end }}"#,
                &TemplateValue::Nil
            )
            .expect("range 0"),
            "empty"
        );
        assert_eq!(
            TemplateRenderer::render(r#"{{ range 3 }}{{ . }}{{ end }}"#, &TemplateValue::Nil)
                .expect("range 3"),
            "012"
        );
        assert!(
            TemplateRenderer::render(r#"{{ range -1 }}x{{ end }}"#, &TemplateValue::Nil).is_err()
        );

        // 4. printf %x/%X/%o/%b on negative integers formats with '-' prefix
        assert_eq!(
            TemplateRenderer::render(
                r#"{{ printf "%x %X %o %b %04x" -1 -26 -9 -5 -1 }}"#,
                &TemplateValue::Nil
            )
            .expect("printf neg radix"),
            "-1 -1A -11 -101 -001"
        );

        // 5. slice rejects negative and out-of-range indices
        let list_ctx = TemplateValue::Map(BTreeMap::from([(
            "L".into(),
            TemplateValue::List(vec![
                TemplateValue::Int(1),
                TemplateValue::Int(2),
                TemplateValue::Int(3),
            ]),
        )]));
        assert!(TemplateRenderer::render(r#"{{ slice .L -1 1 }}"#, &list_ctx).is_err());
        assert!(TemplateRenderer::render(r#"{{ slice .L 0 10 }}"#, &list_ctx).is_err());
        assert!(TemplateRenderer::render(r#"{{ slice "abc" -1 2 }}"#, &list_ctx).is_err());

        // 6. formatDate stdChunk tokenization ("12" -> "99", "2006-1-2 3:4:5 PM")
        let tpl_12 = TemplateRenderer::compile(r#"{{ formatDate 1000000000 "12" }}"#).expect("12");
        assert_eq!(
            tpl_12
                .render_with_tz(&TemplateValue::Nil, &TimeZone::UTC)
                .expect("render 12"),
            "99"
        );
        let tpl_full =
            TemplateRenderer::compile(r#"{{ formatDate 1000000000 "2006-1-2 3:4:5 PM" }}"#)
                .expect("full");
        assert_eq!(
            tpl_full
                .render_with_tz(&TemplateValue::Nil, &TimeZone::UTC)
                .expect("render full"),
            "2001-9-9 1:46:40 AM"
        );
    }

    #[test]
    fn printf_caps_excessive_width_and_precision() {
        assert!(
            TemplateRenderer::render(r#"{{ printf "%50000000d" 1 }}"#, &TemplateValue::Nil)
                .is_err()
        );
        assert!(
            TemplateRenderer::render(r#"{{ printf "%.999999999f" 1.0 }}"#, &TemplateValue::Nil)
                .is_err()
        );
        assert!(
            TemplateRenderer::render(
                r#"{{ printf "%99999999999999999999999999d" 1 }}"#,
                &TemplateValue::Nil
            )
            .is_err()
        );
        assert!(
            TemplateRenderer::render(
                r#"{{ printf "%.99999999999999999999999999f" 1.0 }}"#,
                &TemplateValue::Nil
            )
            .is_err()
        );

        let normal = TemplateRenderer::render(
            r#"{{ printf "%10d %.2f %04x" 42 3.14159 255 }}"#,
            &TemplateValue::Nil,
        )
        .expect("normal printf widths");
        assert_eq!(normal, "        42 3.14 00ff");
    }

    #[test]
    fn tpl_filenamify_always_satisfies_validate_path_segment() {
        use crate::path::validate_path_segment;

        assert_eq!(tpl_filenamify("   ", None), "invalid-filename");
        assert_eq!(tpl_filenamify("...", None), "!");
        assert_eq!(tpl_filenamify("CON.txt", None), "CON!.txt");
        assert_eq!(tpl_filenamify("nul.tar.gz", None), "nul!.tar.gz");
        assert_eq!(tpl_filenamify("trailing... ", None), "trailing");
        assert_eq!(tpl_filenamify("bad\x00\x7fname.bin", None), "bad!name.bin");
        assert_eq!(tpl_filenamify("CON.txt", Some(3)), "_CO");

        let hostile_inputs = [
            "",
            " ",
            "   ",
            ".",
            "..",
            "...",
            ":..",
            ":..   ",
            "///",
            "CON",
            "con",
            "CON.txt",
            "con.tar.gz",
            "PRN.doc",
            "AUX.",
            "NUL   ",
            "COM1.log",
            "lpt9.bin",
            "trailing... ",
            "foo. ",
            "bad\x00name.bin",
            "del\x7fname.bin",
            "\x01\x1f\x7f\u{0080}\u{009f}",
            "a<b>c:d\"e/f\\g|h?i*j.txt",
            "测试 文件名 (v1).txt",
        ];

        for raw in hostile_inputs {
            for max_len in [
                None,
                Some(1),
                Some(2),
                Some(3),
                Some(5),
                Some(100),
                Some(300),
            ] {
                let out = tpl_filenamify(raw, max_len);
                assert!(
                    validate_path_segment(&out).is_ok(),
                    "tpl_filenamify({raw:?}, {max_len:?}) = {out:?} failed validate_path_segment: {:?}",
                    validate_path_segment(&out)
                );
            }
        }

        let emoji_long = "🎉".repeat(120);
        let out_emoji = tpl_filenamify(&emoji_long, Some(300));
        assert!(out_emoji.len() <= 255);
        assert!(validate_path_segment(&out_emoji).is_ok());

        let boundary_dots = format!("{}.txt", "a".repeat(254));
        let out_dots = tpl_filenamify(&boundary_dots, Some(300));
        assert!(out_dots.len() <= 255);
        assert!(validate_path_segment(&out_dots).is_ok());
    }

    #[test]
    fn repeat_caps_total_output_bytes() {
        let m = TemplateValue::Map(BTreeMap::from([
            ("S".into(), TemplateValue::String("a".repeat(2048))),
            ("N".into(), TemplateValue::Int(1000)),
        ]));
        let err = TemplateRenderer::render(r#"{{ repeat .S .N }}"#, &m)
            .expect_err("repeat > 1 MiB must fail");
        assert!(matches!(err, CoreError::TemplateError(_)));
    }
}
