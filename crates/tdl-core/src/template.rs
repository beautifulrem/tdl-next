use std::borrow::Cow;

use crate::error::CoreError;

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

    fn apply(self, val: Cow<'_, str>) -> String {
        match self {
            Self::Identity => val.into_owned(),
            Self::Filenamify => tpl_filenamify(&val, None),
            Self::Lower => val.to_lowercase(),
            Self::Upper => val.to_uppercase(),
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
}

/// Compiled safe download filename template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledTemplate {
    segments: Vec<TemplateSegment>,
}

impl CompiledTemplate {
    /// Renders the compiled template against a [`FileTemplateContext`].
    pub fn render(&self, ctx: &FileTemplateContext) -> Result<String, CoreError> {
        let mut out = String::new();
        for seg in &self.segments {
            match seg {
                TemplateSegment::Literal(text) => out.push_str(text),
                TemplateSegment::Placeholder { field, transform } => {
                    out.push_str(&transform.apply(field.resolve(ctx)));
                }
            }
        }
        Ok(out)
    }
}

/// Safe, non-Turing-complete placeholder template compiler and renderer.
///
/// Supports `{{ .DialogID }}`, `{{ .MessageID }}`, `{{ .MessageDate }}`,
/// `{{ .FileName }}`, `{{ .FileCaption }}`, `{{ .FileSize }}`, `{{ .DownloadDate }}`,
/// single-argument helpers `filenamify`, `lower`, `upper`, and `{{- ... -}}`
/// whitespace-trimming markers.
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
            let trim_prev = source[after_open..].starts_with('-')
                && source[after_open + 1..]
                    .chars()
                    .next()
                    .is_some_and(char::is_whitespace);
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

        Ok(CompiledTemplate { segments })
    }

    /// Compiles and renders `source` against `ctx`.
    pub fn render_file_template(
        source: &str,
        ctx: &FileTemplateContext,
    ) -> Result<String, CoreError> {
        Self::compile(source)?.render(ctx)
    }
}

fn parse_action(body: &str) -> Result<TemplateSegment, CoreError> {
    if body.is_empty() {
        return Err(CoreError::TemplateError(
            "empty template action".to_string(),
        ));
    }
    let tokens: Vec<&str> = body.split_whitespace().collect();
    match tokens.as_slice() {
        [tok] => {
            if matches!(*tok, "filenamify" | "lower" | "upper") {
                return Err(CoreError::TemplateError(format!(
                    "template helper '{tok}' requires 1 field argument"
                )));
            }
            Ok(TemplateSegment::Placeholder {
                field: TemplateField::parse(tok)?,
                transform: TemplateTransform::Identity,
            })
        }
        [helper, field] => Ok(TemplateSegment::Placeholder {
            field: TemplateField::parse(field)?,
            transform: TemplateTransform::parse(helper)?,
        }),
        _ => Err(CoreError::TemplateError(format!(
            "unsupported template action '{body}'"
        ))),
    }
}

/// Hardened `filenamify` implementation guaranteeing every output satisfies
/// [`crate::path::validate_path_segment`].
pub fn tpl_filenamify(input: &str, max_length: Option<i64>) -> String {
    let max_len: usize = match max_length {
        Some(n) if n > 0 => n as usize,
        _ => 100,
    };

    // Step 1 & 2: strip Unicode bidi controls and replace reserved / NUL / control chars with "!"
    let mut replaced = String::with_capacity(input.len());
    for ch in input.chars() {
        if crate::text::is_bidi_control(ch) {
            continue;
        }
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

    #[test]
    fn renders_default_template_and_all_fields() {
        let ctx = sample_ctx();
        let default_rendered =
            TemplateRenderer::render_file_template(DEFAULT_DL_TEMPLATE, &ctx).expect("default");
        assert_eq!(default_rendered, "123456_789_My!Report!2026!.PDF");

        let all_fields = "{{ .DialogID }}|{{ .MessageID }}|{{ .MessageDate }}|{{ .FileName }}|{{ .FileCaption }}|{{ .FileSize }}|{{ .DownloadDate }}";
        let rendered =
            TemplateRenderer::render_file_template(all_fields, &ctx).expect("all fields");
        assert_eq!(
            rendered,
            "123456|789|1700000000|My:Report/2026?.PDF|Release Notes|1.50 MB|1700000999"
        );
    }

    #[test]
    fn renders_helpers_and_whitespace_trimming() {
        let ctx = sample_ctx();
        let tpl = "  {{- lower .FileCaption -}}  _  {{- upper .FileName -}}  _  {{- filenamify .FileName -}}  ";
        let rendered = TemplateRenderer::render_file_template(tpl, &ctx).expect("helpers");
        assert_eq!(
            rendered,
            "release notes_MY:REPORT/2026?.PDF_My!Report!2026!.PDF"
        );

        let empty_ctx = FileTemplateContext::from_raw(-100, 1, 0, "", "", 0, 0);
        assert_eq!(
            TemplateRenderer::render_file_template("{{ filenamify .FileName }}", &empty_ctx)
                .expect("empty filenamify"),
            "invalid-filename"
        );
        assert_eq!(
            TemplateRenderer::render_file_template("plain_literal.bin", &empty_ctx)
                .expect("literal only"),
            "plain_literal.bin"
        );
    }

    #[test]
    fn rejects_invalid_syntax_and_unsupported_actions() {
        let bad_templates = [
            "", // wait: empty template renders empty? No, let's check parse errors separately
            "{{",
            "{{ .FileName",
            "{{ }}",
            "{{   }}",
            "{{ .Unknown }}",
            "{{ filenamify }}",
            "{{ lower }}",
            "{{ upper }}",
            "{{ snakecase .FileName }}",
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
        assert_eq!(
            TemplateRenderer::render_file_template("", &sample_ctx()).expect("empty literal"),
            ""
        );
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
