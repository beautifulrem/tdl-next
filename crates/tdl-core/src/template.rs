use std::borrow::Cow;

use jiff::{Timestamp, fmt::strtime, tz::TimeZone};

use crate::error::CoreError;
use crate::path::{is_windows_reserved_name, truncate_utf8_floor};

/// Formats a byte size in binary units (`B`, `KB`, `MB`, `GB`, `TB`).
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

/// Context fields available to download filename templates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTemplateContext {
    pub dialog_id: i64,
    /// Filled in only for a template that [uses it](CompiledTemplate::uses_dialog_title).
    pub dialog_title: String,
    pub message_id: i32,
    pub message_date: i64,
    pub file_name: String,
    pub file_caption: String,
    pub file_size: String,
    pub download_date: i64,
}

impl FileTemplateContext {
    /// Builds a `FileTemplateContext`, formatting `file_size_bytes` via [`format_binary_bytes`].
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
            dialog_title: String::new(),
            message_id,
            message_date,
            file_name: file_name.into(),
            file_caption: file_caption.into(),
            file_size: format_binary_bytes(file_size_bytes),
            download_date,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemplateField {
    DialogID,
    DialogTitle,
    MessageID,
    MessageDate,
    FileName,
    FileCaption,
    FileSize,
    DownloadDate,
}

impl TemplateField {
    fn parse(token: &str) -> Result<Self, CoreError> {
        match token {
            ".DialogID" => Ok(Self::DialogID),
            ".DialogTitle" => Ok(Self::DialogTitle),
            ".MessageID" => Ok(Self::MessageID),
            ".MessageDate" => Ok(Self::MessageDate),
            ".FileName" => Ok(Self::FileName),
            ".FileCaption" => Ok(Self::FileCaption),
            ".FileSize" => Ok(Self::FileSize),
            ".DownloadDate" => Ok(Self::DownloadDate),
            _ => Err(CoreError::TemplateError(format!(
                "unknown template field '{token}'"
            ))),
        }
    }

    fn resolve(self, ctx: &FileTemplateContext) -> Cow<'_, str> {
        match self {
            Self::DialogID => Cow::Owned(ctx.dialog_id.to_string()),
            Self::DialogTitle => Cow::Borrowed(&ctx.dialog_title),
            Self::MessageID => Cow::Owned(ctx.message_id.to_string()),
            Self::MessageDate => Cow::Owned(ctx.message_date.to_string()),
            Self::FileName => Cow::Borrowed(&ctx.file_name),
            Self::FileCaption => Cow::Borrowed(&ctx.file_caption),
            Self::FileSize => Cow::Borrowed(&ctx.file_size),
            Self::DownloadDate => Cow::Owned(ctx.download_date.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemplateTransform {
    Identity,
    Filenamify,
    Lower,
    Upper,
}

impl TemplateTransform {
    fn parse(helper: &str) -> Result<Self, CoreError> {
        match helper {
            "filenamify" => Ok(Self::Filenamify),
            "lower" => Ok(Self::Lower),
            "upper" => Ok(Self::Upper),
            _ => Err(CoreError::TemplateError(format!(
                "unsupported template helper '{helper}'"
            ))),
        }
    }

    fn apply<'a>(self, val: Cow<'a, str>) -> Cow<'a, str> {
        match self {
            Self::Identity => val,
            Self::Filenamify => Cow::Owned(tpl_filenamify(&val, None)),
            Self::Lower => Cow::Owned(val.to_lowercase()),
            Self::Upper => Cow::Owned(val.to_uppercase()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplateSegment {
    Literal(String),
    Placeholder {
        field: TemplateField,
        transform: TemplateTransform,
    },
    Date {
        field: TemplateField,
        format: String,
    },
}

/// Compiled safe download filename template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledTemplate {
    segments: Vec<TemplateSegment>,
    default_download: bool,
}

impl CompiledTemplate {
    /// Whether rendering needs the chat title, which takes a request to look up.
    pub fn uses_dialog_title(&self) -> bool {
        self.segments.iter().any(|segment| {
            matches!(
                segment,
                TemplateSegment::Placeholder {
                    field: TemplateField::DialogTitle,
                    ..
                }
            )
        })
    }

    /// Renders the compiled template against a [`FileTemplateContext`].
    pub fn render(&self, ctx: &FileTemplateContext) -> String {
        let mut out = String::new();
        for seg in &self.segments {
            match seg {
                TemplateSegment::Literal(text) => out.push_str(text),
                TemplateSegment::Placeholder { field, transform } => {
                    // The default template budgets the filename against the whole rendered
                    // path so its numeric ID prefix always survives. Custom paths still go
                    // through normal per-component validation.
                    if self.default_download && *field == TemplateField::FileName {
                        let name = clean_filename(&ctx.file_name);
                        let short = shorten_filename(&name, name.rfind('.'), 100, 255 - out.len());
                        out.push_str(&short);
                    } else {
                        out.push_str(&transform.apply(field.resolve(ctx)));
                    }
                }
                TemplateSegment::Date { field, format } => {
                    let secs = match field {
                        TemplateField::DownloadDate => ctx.download_date,
                        _ => ctx.message_date,
                    };
                    // The format was checked when the template was compiled.
                    out.push_str(
                        &format_date(secs, format, TimeZone::system()).unwrap_or_default(),
                    );
                }
            }
        }
        out
    }
}

/// Safe, non-Turing-complete placeholder template compiler and renderer.
///
/// Supports `{{ .DialogID }}`, `{{ .DialogTitle }}`, `{{ .MessageID }}`, `{{ .MessageDate }}`,
/// `{{ .FileName }}`, `{{ .FileCaption }}`, `{{ .FileSize }}`, `{{ .DownloadDate }}`,
/// single-argument helpers `filenamify`, `lower`, `upper`, the date helper
/// `formatDate .MessageDate "%Y-%m-%d"`, and `{{- ... -}}` whitespace-trimming markers.
#[derive(Debug, Clone, Copy, Default)]
pub struct TemplateRenderer;

impl TemplateRenderer {
    /// Parses and validates a filename template into a [`CompiledTemplate`].
    pub fn compile(source: &str) -> Result<CompiledTemplate, CoreError> {
        let mut segments = Vec::new();
        let mut i = 0usize;
        let mut trim_next_leading = false;

        while i < source.len() {
            let Some(rel_open) = source[i..].find("{{") else {
                let mut tail = &source[i..];
                if trim_next_leading {
                    tail = tail.trim_start();
                }
                if !tail.is_empty() {
                    segments.push(TemplateSegment::Literal(tail.to_string()));
                }
                break;
            };

            let open = i + rel_open;
            let mut literal = &source[i..open];
            if trim_next_leading {
                literal = literal.trim_start();
                trim_next_leading = false;
            }

            let mut after_open = open + 2;
            let trim_prev = source[after_open..]
                .strip_prefix('-')
                .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace));
            if trim_prev {
                literal = literal.trim_end();
                after_open += 1;
            }
            if !literal.is_empty() {
                segments.push(TemplateSegment::Literal(literal.to_string()));
            }

            let rel_close = source[after_open..].find("}}").ok_or_else(|| {
                CoreError::TemplateError("unterminated template action '{{'".to_string())
            })?;
            let close = after_open + rel_close;
            let mut raw_body = &source[after_open..close];
            if raw_body.contains("{{") {
                return Err(CoreError::TemplateError(
                    "unexpected '{{' inside template action".to_string(),
                ));
            }
            if raw_body.ends_with('-')
                && raw_body[..raw_body.len() - 1]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace)
            {
                trim_next_leading = true;
                raw_body = &raw_body[..raw_body.len() - 1];
            }

            segments.push(parse_action(raw_body.trim())?);
            i = close + 2;
        }

        Ok(CompiledTemplate {
            segments,
            default_download: source == crate::DEFAULT_DL_TEMPLATE,
        })
    }
}

fn parse_action(body: &str) -> Result<TemplateSegment, CoreError> {
    if body.is_empty() {
        return Err(CoreError::TemplateError(
            "empty template action".to_string(),
        ));
    }
    if let Some(args) = body.strip_prefix("formatDate")
        && args.starts_with(char::is_whitespace)
    {
        return parse_date(args.trim());
    }
    let mut tokens = body.split_whitespace();
    match (tokens.next(), tokens.next(), tokens.next()) {
        (Some(tok), None, None) => {
            if matches!(tok, "filenamify" | "lower" | "upper" | "formatDate") {
                return Err(CoreError::TemplateError(format!(
                    "template helper '{tok}' requires 1 field argument"
                )));
            }
            Ok(TemplateSegment::Placeholder {
                field: TemplateField::parse(tok)?,
                transform: TemplateTransform::Identity,
            })
        }
        (Some(helper), Some(field), None) => Ok(TemplateSegment::Placeholder {
            field: TemplateField::parse(field)?,
            transform: TemplateTransform::parse(helper)?,
        }),
        _ => Err(CoreError::TemplateError(format!(
            "unsupported template action '{body}'"
        ))),
    }
}

/// Parses the arguments of `formatDate`: a date field and an optional quoted format.
fn parse_date(args: &str) -> Result<TemplateSegment, CoreError> {
    let (field, format) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let field = TemplateField::parse(field)?;
    if !matches!(
        field,
        TemplateField::MessageDate | TemplateField::DownloadDate
    ) {
        return Err(CoreError::TemplateError(
            "formatDate needs .MessageDate or .DownloadDate".to_string(),
        ));
    }
    let format = match format.trim() {
        "" => "%Y%m%d%H%M%S",
        quoted => ['"', '\'']
            .into_iter()
            .find_map(|quote| quoted.strip_prefix(quote)?.strip_suffix(quote))
            .ok_or_else(|| {
                CoreError::TemplateError(format!("formatDate needs a quoted format, not {quoted}"))
            })?,
    };
    // A Go layout such as "2006-01-02" would otherwise give every file the same date.
    if !format.contains('%') {
        return Err(CoreError::TemplateError(format!(
            "formatDate format '{format}' has no codes such as %Y-%m-%d"
        )));
    }
    format_date(0, format, TimeZone::UTC)
        .map_err(|e| CoreError::TemplateError(format!("formatDate format '{format}': {e}")))?;
    Ok(TemplateSegment::Date {
        field,
        format: format.to_string(),
    })
}

fn format_date(secs: i64, format: &str, zone: TimeZone) -> Result<String, jiff::Error> {
    strtime::format(
        format,
        &Timestamp::from_second(secs)?.to_zoned_datetime(zone),
    )
}

/// Prefix length fitting `s` into both `chars` Unicode scalars and `bytes` UTF-8 bytes.
fn prefix_len(s: &str, chars: usize, bytes: usize) -> usize {
    s.char_indices()
        .nth(chars)
        .map_or(s.len(), |(pos, _)| pos)
        .min(s.floor_char_boundary(bytes))
}

/// Shortens a file name to both limits, cutting the stem so that the extension from `dot`
/// survives when it fits.
fn shorten_filename(name: &str, dot: Option<usize>, chars: usize, bytes: usize) -> String {
    let end = prefix_len(name, chars, bytes);
    if end < name.len()
        && let Some((stem, ext)) = dot.map(|dot| name.split_at(dot))
    {
        let extension_chars = ext.chars().count();
        if extension_chars < chars && ext.len() < bytes {
            let keep = prefix_len(stem, chars - extension_chars, bytes - ext.len());
            if keep > 0 {
                return format!("{}{ext}", &stem[..keep]);
            }
        }
    }
    name[..end].trim_end_matches(['.', ' ']).to_string()
}

/// The sanitizing portion of [`tpl_filenamify`] before length truncation: bidi-control
/// stripping, reserved-char folding, and Windows reserved-name mangling.
fn clean_filename(input: &str) -> String {
    // Single pass: strip Unicode bidi controls, replace reserved/control chars with '!',
    // fold leading dots (`^\.+`) to '!', and collapse consecutive '!' runs.
    let mut collapsed = String::with_capacity(input.len());
    let mut leading_dots = true;
    let mut prev_bang = false;
    let push_bang = |out: &mut String, prev: &mut bool| {
        if !*prev {
            out.push('!');
            *prev = true;
        }
    };
    for ch in input.chars() {
        if crate::text::is_bidi_control(ch) {
            continue;
        }
        if crate::path::is_reserved_filename_char(ch) || ch == '\0' || ch.is_control() {
            leading_dots = false;
            push_bang(&mut collapsed, &mut prev_bang);
        } else if leading_dots && ch == '.' {
            push_bang(&mut collapsed, &mut prev_bang);
        } else {
            leading_dots = false;
            if ch == '!' {
                push_bang(&mut collapsed, &mut prev_bang);
            } else {
                collapsed.push(ch);
                prev_bang = false;
            }
        }
    }

    // Strip leading/trailing '!' when longer than 1 char, then trailing dots/spaces.
    let trimmed = if collapsed.chars().count() > 1 {
        collapsed.trim_matches('!')
    } else {
        collapsed.as_str()
    };
    let mut s = trimmed.trim_end_matches(['.', ' ']).to_string();
    if s.is_empty() || s == "." || s == ".." {
        s = "invalid-filename".to_string();
    }

    // Step 6: Windows reserved filenames / stems (case-insensitive, e.g. "CON", "CON.txt")
    if is_windows_reserved_name(&s) {
        mangle_windows_reserved(&mut s);
    }
    s
}

/// Hardened `filenamify` implementation guaranteeing every output satisfies
/// [`crate::path::validate_path_segment`].
pub fn tpl_filenamify(input: &str, max_length: Option<i64>) -> String {
    let max_len: usize = match max_length {
        Some(n) if n > 0 => usize::try_from(n).unwrap_or(255).min(255),
        _ => 100,
    };

    // Step 7: truncate to max_len Unicode scalar values and <= 255 UTF-8 bytes
    let name = clean_filename(input);
    // The last dot of a caption usually ends a sentence instead.
    let dot = name
        .rfind('.')
        .filter(|&dot| !name[dot..].contains(char::is_whitespace));
    let mut res = shorten_filename(&name, dot, max_len, 255);

    if is_windows_reserved_name(&res) {
        if res.chars().count() < max_len && res.len() < 255 {
            mangle_windows_reserved(&mut res);
        } else {
            let prefixed = format!("_{res}");
            let capped: String = prefixed.chars().take(max_len).collect();
            res = truncate_utf8_floor(&capped, 255)
                .trim_end_matches(['.', ' '])
                .to_string();
        }
    }

    if res.is_empty() || res == "." || res == ".." {
        "invalid-filename".chars().take(max_len).collect()
    } else {
        res
    }
}

fn mangle_windows_reserved(s: &mut String) {
    if let Some(dot_idx) = s.find('.') {
        s.insert(dot_idx, '!');
    } else {
        s.push('!');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_DL_TEMPLATE;

    fn sample_ctx() -> FileTemplateContext {
        FileTemplateContext::from_raw(
            123_456,
            789,
            1_700_000_000,
            "My:Report/2026?.PDF",
            "Release Notes",
            1_572_864,
            1_700_000_999,
        )
    }

    #[test]
    fn format_binary_bytes_formats_all_units() {
        assert_eq!(format_binary_bytes(0), "0 B");
        assert_eq!(format_binary_bytes(512), "512 B");
        assert_eq!(format_binary_bytes(1024), "1.00 KB");
        assert_eq!(format_binary_bytes(1_572_864), "1.50 MB");
        assert_eq!(format_binary_bytes(1_073_741_824), "1.00 GB");
        assert_eq!(format_binary_bytes(1_099_511_627_776), "1.00 TB");
    }

    fn render(source: &str, ctx: &FileTemplateContext) -> String {
        TemplateRenderer::compile(source)
            .expect("compile template")
            .render(ctx)
    }

    #[test]
    fn renders_default_template_and_all_fields() {
        let ctx = FileTemplateContext {
            dialog_title: "My Chat".to_string(),
            ..sample_ctx()
        };
        let default_rendered = render(DEFAULT_DL_TEMPLATE, &ctx);
        assert_eq!(default_rendered, "123456_789_My!Report!2026!.PDF");

        let all_fields = "{{ .DialogID }}|{{ .DialogTitle }}|{{ .MessageID }}|{{ .MessageDate }}|{{ .FileName }}|{{ .FileCaption }}|{{ .FileSize }}|{{ .DownloadDate }}";
        let rendered = render(all_fields, &ctx);
        assert_eq!(
            rendered,
            "123456|My Chat|789|1700000000|My:Report/2026?.PDF|Release Notes|1.50 MB|1700000999"
        );
    }

    #[test]
    fn renders_helpers_and_whitespace_trimming() {
        let ctx = sample_ctx();
        let tpl = "  {{- lower .FileCaption -}}  _  {{- upper .FileName -}}  _  {{- filenamify .FileName -}}  ";
        let rendered = render(tpl, &ctx);
        assert_eq!(
            rendered,
            "release notes_MY:REPORT/2026?.PDF_My!Report!2026!.PDF"
        );

        let empty_ctx = FileTemplateContext::from_raw(-100, 1, 0, "", "", 0, 0);
        assert_eq!(
            render("{{ filenamify .FileName }}", &empty_ctx),
            "invalid-filename"
        );
        assert_eq!(render("plain_literal.bin", &empty_ctx), "plain_literal.bin");
    }

    #[test]
    fn default_template_never_truncates_numeric_prefix() {
        let mut ctx = sample_ctx();
        ctx.file_name = format!("a.{}", "界".repeat(84));
        let out = render(DEFAULT_DL_TEMPLATE, &ctx);
        assert!(out.starts_with("123456_789_a."), "{out}");
        assert!(
            crate::path::validate_path_segment(&out).is_ok(),
            "{out:?} fails path validation: {:?}",
            crate::path::validate_path_segment(&out)
        );

        // A normal short extension must survive the clamp (F13 `中×82+.bin` case).
        ctx.file_name = format!("{}.bin", "中".repeat(82));
        let out = render(DEFAULT_DL_TEMPLATE, &ctx);
        assert!(out.starts_with("123456_789_"), "{out}");
        assert!(out.ends_with(".bin"), "{out}");
        assert!(crate::path::validate_path_segment(&out).is_ok());

        // The 100-scalar filename limit must not eat a short extension either.
        ctx.file_name = format!("{}{}.mp4", "中".repeat(75), "a".repeat(25));
        let out = render(DEFAULT_DL_TEMPLATE, &ctx);
        assert!(out.ends_with(".mp4"), "{out}");
        assert!(out.len() <= 255, "{out}");
        assert!(
            out.strip_prefix("123456_789_")
                .expect("IDs")
                .chars()
                .count()
                <= 100,
            "{out}"
        );
        assert!(crate::path::validate_path_segment(&out).is_ok());

        // ASCII variant: stem truncated at the scalar budget, suffix retained.
        ctx.file_name = format!("{}.bin", "a".repeat(120));
        let out = render(DEFAULT_DL_TEMPLATE, &ctx);
        assert!(out.ends_with(".bin"), "{out}");
        assert!(out.len() <= 255, "{out}");
    }

    #[test]
    fn dates_use_the_requested_format_and_time_zone() {
        let secs = 1_700_000_000;
        let zone = TimeZone::fixed(jiff::tz::offset(2));
        assert_eq!(
            format_date(secs, "%Y/%m-%d %H%M", zone).expect("format"),
            "2023/11-15 0013"
        );

        let ctx = sample_ctx();
        let local = |secs, format| format_date(secs, format, TimeZone::system()).expect("format");
        assert_eq!(
            render(r#"{{ formatDate .MessageDate "%Y %m" }}"#, &ctx),
            local(ctx.message_date, "%Y %m")
        );
        assert_eq!(
            render("{{formatDate .DownloadDate '%F'}}", &ctx),
            local(ctx.download_date, "%F")
        );
        assert_eq!(
            render("{{ formatDate .DownloadDate }}", &ctx),
            local(ctx.download_date, "%Y%m%d%H%M%S")
        );
    }

    #[test]
    fn filenamify_keeps_the_extension_of_a_long_name() {
        let mut ctx = sample_ctx();
        let shortened = |ctx: &FileTemplateContext| render("{{ filenamify .FileName }}", ctx);

        ctx.file_name = format!("{}.mp4", "a".repeat(120));
        assert_eq!(shortened(&ctx), format!("{}.mp4", "a".repeat(96)));

        ctx.file_name = format!("{}.mp4", "界".repeat(90));
        assert_eq!(shortened(&ctx), format!("{}.mp4", "界".repeat(83)));

        // A sentence is cut at the end, not in the middle.
        ctx.file_name = format!("Done. {}", "word ".repeat(30));
        assert_eq!(shortened(&ctx), format!("Done. {}word", "word ".repeat(18)));
    }

    #[test]
    fn rejects_invalid_syntax_and_unsupported_actions() {
        let bad_templates = [
            "", // wait: empty template renders empty? No, let's check parse errors separately
            "{{",
            "{{-",
            "{{-x",
            "{{ .FileName",
            "{{ }}",
            "{{   }}",
            "{{ .Unknown }}",
            "{{ filenamify }}",
            "{{ lower }}",
            "{{ upper }}",
            "{{ snakecase .FileName }}",
            "{{ formatDate }}",
            "{{ formatDate .FileName }}",
            "{{ formatDate .MessageDate %Y }}",
            "{{ formatDate .MessageDate \"%Y }}",
            "{{ formatDate .MessageDate \"2006-01-02\" }}",
            "{{ formatDate .MessageDate \"%!\" }}",
            "{{ if .FileName }}x{{ end }}",
            "{{ range .FileName }}{{ end }}",
            "{{ printf \"%s\" .FileName }}",
            "{{ {{ .FileName }} }}",
            "{{ .FileName | lower }}",
            "{{ - }}",
            "{{- -}}",
        ];
        // Note: empty string "" is a valid literal-empty template; test the rest as errors.
        for bad in &bad_templates[1..] {
            let err = TemplateRenderer::compile(bad).expect_err(bad);
            assert!(matches!(err, CoreError::TemplateError(_)), "{bad}: {err}");
        }
        assert_eq!(render("", &sample_ctx()), "");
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
            "CON .txt",
            "NUL   .mp4",
            "CONIN$",
            "CONOUT$.log",
            "COM\u{00B9}.txt",
            "LPT\u{00B3}",
            "con.tar.gz",
            "PRN.doc",
            "AUX.",
            "NUL   ",
            "COM0.log",
            "COM1.log",
            "lpt0.bin",
            "lpt9.bin",
            "trailing... ",
            "foo. ",
            "bad\x00name.bin",
            "del\x7fname.bin",
            "\x01\x1f\x7f\u{0080}\u{009f}",
            "a<b>c:d\"e/f\\g|h?i*j.txt",
            "测试 文件名 (v1).txt",
            "invoice_\u{202E}fdp.exe",
            "a\u{2066}b\u{2069}.exe",
            "\u{202E}\u{2066}",
            "\u{202E}..\u{2066}",
            "CON\u{202E}.txt",
        ];

        assert!(!tpl_filenamify("invoice_\u{202E}fdp.exe", None).contains('\u{202E}'));
        assert_eq!(tpl_filenamify("\u{202E}\u{2066}", None), "invalid-filename");
        assert_eq!(tpl_filenamify("..\u{202E}", None), "!");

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
                if let Some(limit) = max_len {
                    let cap = usize::try_from(limit.clamp(1, 255)).expect("clamped positive");
                    assert!(
                        out.chars().count() <= cap,
                        "tpl_filenamify({raw:?}, {max_len:?}) = {out:?} exceeded max_len {limit}"
                    );
                }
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
}
