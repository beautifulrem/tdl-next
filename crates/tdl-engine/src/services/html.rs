use std::collections::HashMap;

use tdl_protocol::{MessageEntityData, MessageEntityKind};

use crate::error::EngineError;

#[derive(Debug, Clone)]
enum OpenTag {
    Bold,
    Italic,
    Underline,
    Strike,
    Code,
    Pre { language: String },
    TextUrl { url: String },
    MentionName { user_id: i64 },
    Blockquote { collapsed: bool },
    Spoiler,
}

#[derive(Debug, Clone)]
struct StackFrame {
    tag_name: String,
    start_utf16: i32,
    open_seq: usize,
    kind: Option<OpenTag>,
}

/// Parses Telegram-flavored HTML into plain text and UTF-16 `MessageEntityData` spans.
///
/// Supports `<b>`/`<strong>`, `<i>`/`<em>`, `<u>`/`<ins>`, `<s>`/`<strike>`/`<del>`,
/// `<code>`, `<pre>` (including `<pre language="...">` and `<pre><code class="language-...">`),
/// `<a href="...">` (including `tg://user?id=<i64>`), `<blockquote>` / `<blockquote expandable>`,
/// `<tg-spoiler>` / `<span class="tg-spoiler">`, `<br>`, and standard HTML entities.
pub fn parse_telegram_html(input: &str) -> Result<(String, Vec<MessageEntityData>), EngineError> {
    let mut text = String::with_capacity(input.len());
    let mut utf16_len: usize = 0;
    let mut stack: Vec<StackFrame> = Vec::new();
    let mut open_counts: HashMap<String, usize> = HashMap::new();
    let mut entities_with_seq: Vec<(usize, MessageEntityData)> = Vec::new();
    let mut next_seq: usize = 0;

    let mut i = 0usize;
    let bytes = input.as_bytes();
    let last_gt = bytes.iter().rposition(|&b| b == b'>');
    let mut lazy_gt_table: Option<Vec<usize>> = None;

    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some((tag_end, raw_tag)) = scan_tag(input, i, last_gt, &mut lazy_gt_table)
        {
            i = tag_end;
            process_tag(
                raw_tag,
                &mut text,
                &mut utf16_len,
                &mut stack,
                &mut open_counts,
                &mut next_seq,
                &mut entities_with_seq,
            )?;
            continue;
        }

        if bytes[i] == b'&'
            && let Some((next_i, decoded)) = decode_html_entity(input, i)
        {
            push_char(&mut text, &mut utf16_len, decoded);
            i = next_i;
            continue;
        }

        let rest = &input[i..];
        let ch = rest
            .chars()
            .next()
            .ok_or_else(|| EngineError::InvalidInput("invalid UTF-8 in HTML".to_string()))?;
        push_char(&mut text, &mut utf16_len, ch);
        i += ch.len_utf8();
    }

    if let Some(frame) = stack.last() {
        return Err(EngineError::InvalidInput(format!(
            "can't find end tag corresponding to start tag <{}>",
            frame.tag_name
        )));
    }

    entities_with_seq.sort_by_key(|(seq, e)| (e.offset, *seq));
    let entities = entities_with_seq.into_iter().map(|(_, e)| e).collect();
    Ok((text, entities))
}

fn push_char(text: &mut String, utf16_len: &mut usize, ch: char) {
    text.push(ch);
    *utf16_len = utf16_len.saturating_add(ch.len_utf16());
}

fn build_next_unquoted_gt_table(bytes: &[u8]) -> Vec<usize> {
    let mut table = vec![usize::MAX; bytes.len()];
    // States: 0 = Normal, 1 = InDq, 2 = InSq
    let mut dp = [usize::MAX; 3];
    for (i, &b) in bytes.iter().enumerate().rev() {
        let next = match b {
            b'"' => [dp[1], dp[0], dp[2]],
            b'\'' => [dp[2], dp[1], dp[0]],
            b'>' => [i, dp[1], dp[2]],
            _ => dp,
        };
        dp = next;
        table[i] = dp[0];
    }
    table
}

fn scan_tag<'a>(
    input: &'a str,
    lt_pos: usize,
    last_gt: Option<usize>,
    lazy_gt_table: &mut Option<Vec<usize>>,
) -> Option<(usize, &'a str)> {
    let rest = &input[lt_pos + 1..];
    let first = rest.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '/' || first == '!') {
        return None;
    }
    let max_gt = last_gt?;
    if lt_pos + 1 > max_gt {
        return None;
    }

    if let Some(table) = lazy_gt_table.as_ref() {
        let gt_pos = table[lt_pos + 1];
        if gt_pos == usize::MAX {
            return None;
        }
        return Some((gt_pos + 1, &input[lt_pos + 1..gt_pos]));
    }

    let bytes = input.as_bytes();
    let mut in_dq = false;
    let mut in_sq = false;
    for (idx, &b) in bytes.iter().enumerate().take(max_gt + 1).skip(lt_pos + 1) {
        match b {
            b'"' if !in_sq => in_dq = !in_dq,
            b'\'' if !in_dq => in_sq = !in_sq,
            b'>' if !in_dq && !in_sq => {
                let inner = &input[lt_pos + 1..idx];
                return Some((idx + 1, inner));
            }
            _ => {}
        }
    }

    *lazy_gt_table = Some(build_next_unquoted_gt_table(bytes));
    None
}

fn process_tag(
    raw_tag: &str,
    text: &mut String,
    utf16_len: &mut usize,
    stack: &mut Vec<StackFrame>,
    open_counts: &mut HashMap<String, usize>,
    next_seq: &mut usize,
    entities: &mut Vec<(usize, MessageEntityData)>,
) -> Result<(), EngineError> {
    let trimmed = raw_tag.trim();
    if trimmed.is_empty() || trimmed.starts_with('!') {
        return Ok(());
    }

    if let Some(closing) = trimmed.strip_prefix('/') {
        let name = closing
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if open_counts.get(&name).copied().unwrap_or(0) == 0 {
            return Err(EngineError::InvalidInput(format!(
                "unexpected closing tag </{name}> without a matching start tag"
            )));
        }
        match stack.last() {
            Some(frame) if frame.tag_name == name => {
                if let Some(frame) = stack.pop() {
                    if let Some(count) = open_counts.get_mut(&frame.tag_name) {
                        *count = count.saturating_sub(1);
                    }
                    finalize_frame(frame, *utf16_len, entities);
                }
            }
            Some(frame) => {
                return Err(EngineError::InvalidInput(format!(
                    "can't find end tag corresponding to start tag <{}>",
                    frame.tag_name
                )));
            }
            None => {
                return Err(EngineError::InvalidInput(format!(
                    "unexpected closing tag </{name}> without a matching start tag"
                )));
            }
        }
        return Ok(());
    }

    let (body_raw, self_closing) = strip_self_closing_slash(trimmed);
    let body = body_raw.trim();
    let (name_raw, attrs_raw) = split_tag_name_attrs(body);
    let tag_name = name_raw.to_ascii_lowercase();

    if tag_name == "br" {
        push_char(text, utf16_len, '\n');
        return Ok(());
    }

    let attrs = parse_attributes(attrs_raw);
    let open_kind = match tag_name.as_str() {
        "b" | "strong" => Some(OpenTag::Bold),
        "i" | "em" => Some(OpenTag::Italic),
        "u" | "ins" => Some(OpenTag::Underline),
        "s" | "strike" | "del" => Some(OpenTag::Strike),
        "code" => {
            if let Some(pre_frame) = stack.last_mut()
                && pre_frame.tag_name == "pre"
            {
                if let Some(lang) = find_attr(&attrs, "class").and_then(|c| {
                    c.split_whitespace()
                        .find_map(|w| w.strip_prefix("language-"))
                }) {
                    pre_frame.kind = Some(OpenTag::Pre {
                        language: lang.to_string(),
                    });
                }
                None
            } else {
                Some(OpenTag::Code)
            }
        }
        "pre" => {
            let lang = find_attr(&attrs, "language").unwrap_or("").to_string();
            Some(OpenTag::Pre { language: lang })
        }
        "a" => find_attr(&attrs, "href").map(|href| {
            let unescaped = unescape_html(href);
            if let Some(user_id) = parse_tg_user_id(&unescaped) {
                OpenTag::MentionName { user_id }
            } else {
                OpenTag::TextUrl { url: unescaped }
            }
        }),
        "blockquote" => {
            let collapsed = attrs
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("expandable"));
            Some(OpenTag::Blockquote { collapsed })
        }
        "tg-spoiler" => Some(OpenTag::Spoiler),
        "span" => {
            let is_spoiler = find_attr(&attrs, "class").is_some_and(|c| {
                c.split_whitespace()
                    .any(|cls| cls.eq_ignore_ascii_case("tg-spoiler"))
            });
            is_spoiler.then_some(OpenTag::Spoiler)
        }
        _ => None,
    };

    if !self_closing {
        let start_utf16 = i32::try_from(*utf16_len).map_err(|_| {
            EngineError::InvalidInput("HTML text exceeds i32 UTF-16 offset".to_string())
        })?;
        let open_seq = *next_seq;
        *next_seq = next_seq.saturating_add(1);
        *open_counts.entry(tag_name.clone()).or_insert(0) += 1;
        stack.push(StackFrame {
            tag_name,
            start_utf16,
            open_seq,
            kind: open_kind,
        });
    }
    Ok(())
}

fn finalize_frame(
    frame: StackFrame,
    end_utf16: usize,
    entities: &mut Vec<(usize, MessageEntityData)>,
) {
    let Some(open) = frame.kind else {
        return;
    };
    let Ok(end) = i32::try_from(end_utf16) else {
        return;
    };
    let len = end.saturating_sub(frame.start_utf16);
    if len <= 0 {
        return;
    }
    let kind = match open {
        OpenTag::Bold => MessageEntityKind::Bold,
        OpenTag::Italic => MessageEntityKind::Italic,
        OpenTag::Underline => MessageEntityKind::Underline,
        OpenTag::Strike => MessageEntityKind::Strike,
        OpenTag::Code => MessageEntityKind::Code,
        OpenTag::Pre { language } => MessageEntityKind::Pre { language },
        OpenTag::TextUrl { url } => MessageEntityKind::TextUrl { url },
        OpenTag::MentionName { user_id } => MessageEntityKind::MentionName { user_id },
        OpenTag::Blockquote { collapsed } => MessageEntityKind::Blockquote { collapsed },
        OpenTag::Spoiler => MessageEntityKind::Spoiler,
    };
    entities.push((
        frame.open_seq,
        MessageEntityData {
            offset: frame.start_utf16,
            length: len,
            kind,
        },
    ));
}

fn strip_self_closing_slash(trimmed: &str) -> (&str, bool) {
    if !trimmed.ends_with('/') {
        return (trimmed, false);
    }
    let bytes = trimmed.as_bytes();
    let last_slash = bytes.len() - 1;
    let mut i = 0usize;

    // 1. Tag name (stops at whitespace or '/')
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
        i += 1;
    }
    if i == last_slash {
        return (trimmed[..last_slash].trim_end(), true);
    }
    if i < bytes.len() && bytes[i] == b'/' {
        i += 1;
    }

    // 2. Scan attributes; '/' inside quoted or unquoted attribute values is NOT self-closing.
    // Every iteration must strictly advance `i` or return.
    while i < bytes.len() {
        if i == last_slash {
            return (trimmed[..last_slash].trim_end(), true);
        }
        if bytes[i].is_ascii_whitespace() || bytes[i] == b'/' {
            i += 1;
            continue;
        }

        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if i == last_slash {
            return (trimmed[..last_slash].trim_end(), true);
        }

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i == last_slash {
            return (trimmed[..last_slash].trim_end(), true);
        }

        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                if i == last_slash {
                    return (trimmed[..last_slash].trim_end(), true);
                }
            } else {
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            }
        } else if i == start {
            i += 1;
        }
    }

    (trimmed, false)
}

fn split_tag_name_attrs(s: &str) -> (&str, &str) {
    match s.find(char::is_whitespace) {
        Some(idx) => (&s[..idx], s[idx..].trim_start()),
        None => (s, ""),
    }
}

fn parse_attributes(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = raw.trim_start();
    while !rest.is_empty() {
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(rest.len());
        let name = &rest[..name_end];
        rest = rest[name_end..].trim_start();
        if name.is_empty() {
            if let Some(after_eq) = rest.strip_prefix('=') {
                rest = after_eq.trim_start();
                continue;
            }
            break;
        }
        if let Some(after_eq) = rest.strip_prefix('=') {
            rest = after_eq.trim_start();
            let (val, next_rest) = if let Some(q_rest) = rest.strip_prefix('"') {
                match q_rest.find('"') {
                    Some(end) => (&q_rest[..end], &q_rest[end + 1..]),
                    None => (q_rest, ""),
                }
            } else if let Some(q_rest) = rest.strip_prefix('\'') {
                match q_rest.find('\'') {
                    Some(end) => (&q_rest[..end], &q_rest[end + 1..]),
                    None => (q_rest, ""),
                }
            } else {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                (&rest[..end], &rest[end..])
            };
            out.push((name.to_string(), val.to_string()));
            rest = next_rest.trim_start();
        } else {
            out.push((name.to_string(), String::new()));
        }
    }
    out
}

fn find_attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn parse_tg_user_id(href: &str) -> Option<i64> {
    let rest = href.trim().strip_prefix("tg://user?")?;
    for pair in rest.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "id"
        {
            return v.parse::<i64>().ok();
        }
    }
    None
}

fn decode_html_entity(input: &str, amp_pos: usize) -> Option<(usize, char)> {
    let rest = &input[amp_pos + 1..];
    let cap = rest.len().min(18);
    let semi = rest.as_bytes()[..cap].iter().position(|&b| b == b';')?;
    if semi == 0 || semi > 16 {
        return None;
    }
    let name = &rest[..semi];
    let ch = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" | "#39" => '\'',
        "nbsp" => '\u{00A0}',
        _ if name.starts_with("#x") || name.starts_with("#X") => {
            let code = u32::from_str_radix(&name[2..], 16).ok()?;
            char::from_u32(code)?
        }
        _ if name.starts_with('#') => {
            let code = name[1..].parse::<u32>().ok()?;
            char::from_u32(code)?
        }
        _ => return None,
    };
    Some((amp_pos + 1 + semi + 1, ch))
}

fn unescape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'&'
            && let Some((next_i, ch)) = decode_html_entity(input, i)
        {
            out.push(ch);
            i = next_i;
            continue;
        }
        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests;
