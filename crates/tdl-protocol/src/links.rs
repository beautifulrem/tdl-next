use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::ProtocolError;

/// Resolved target of a Telegram message URL.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LinkTarget {
    /// Public username (without leading `@`), e.g. `telegram`.
    Username(String),
    /// Private supergroup/channel ID (`t.me/c/<id>/...` or `tg://privatepost?channel=<id>`).
    ChannelId(i64),
    /// A user ID whose peer type is explicitly known.
    UserId(i64),
    /// Generic numeric peer ID.
    NumericId(i64),
}

/// Parsed Telegram message link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedLink {
    pub target: LinkTarget,
    pub message_id: i32,
    pub topic_id: Option<i32>,
    pub thread_id: Option<i32>,
    pub comment_id: Option<i32>,
    pub single: bool,
}

/// Pure syntactic parser for Telegram message links.
///
/// Supports:
/// - `https://t.me/<user>/<id>` and `https://t.me/s/<user>/<id>`
/// - `https://t.me/<user>/<topic>/<id>`
/// - `https://t.me/c/<channel_id>/<id>`
/// - `https://t.me/c/<channel_id>/<topic>/<id>`
/// - `https://t.me/c/<channel_id>/<id>?comment=<comment_id>` (fixes Go `tutil.go` `"c"` bug)
/// - `?thread=<tid>`, `?comment=<cid>`, `?single`
/// - `telegram.me/...`, `telegram.dog/...`, schemeless `t.me/...`, trailing slashes
/// - `tg://resolve?domain=<user>&post=<id>` and `tg://privatepost?channel=<id>&post=<id>`
pub fn parse_link(input: &str) -> Result<ParsedLink, ProtocolError> {
    let (normalized, url) = normalize_and_parse_url(input, "empty link")?;
    match url.scheme() {
        "tg" => parse_tg_uri(&url, input),
        "http" | "https" => parse_http_tme(&url, &normalized, input),
        other => Err(ProtocolError::InvalidLink(format!(
            "unsupported scheme '{other}' in '{input}'"
        ))),
    }
}

/// Pure syntactic parser for Telegram peer URLs and message URLs used as peer targets.
///
/// Accepts all message links supported by [`parse_link`] (returning their [`LinkTarget`])
/// as well as single-segment peer URLs without a message ID:
/// - `https://t.me/<username>`, `http://t.me/<username>`, schemeless `t.me/<username>`
/// - `telegram.me/<username>`, `telegram.dog/<username>` (with optional `@`, trailing `/`, or query)
/// - `https://t.me/s/<username>`
/// - `tg://resolve?domain=<username>` and `tg://privatepost?channel=<id>`
///
/// Rejects unsupported hosts, invite links (`t.me/+...`, `t.me/joinchat/...`), incomplete
/// `t.me/c/...` paths without a message ID, empty usernames, and malformed URLs.
pub fn parse_peer_url(input: &str) -> Result<LinkTarget, ProtocolError> {
    if let Ok(parsed) = parse_link(input) {
        return Ok(parsed.target);
    }

    let (normalized, url) = normalize_and_parse_url(input, "empty peer URL")?;
    match url.scheme() {
        "tg" => parse_tg_peer_uri(&url, input),
        "http" | "https" => parse_http_peer_tme(&url, &normalized, input),
        other => Err(ProtocolError::InvalidLink(format!(
            "unsupported scheme '{other}' in '{input}'"
        ))),
    }
}

fn has_explicit_scheme(input: &str) -> bool {
    let before_query = input.split(['?', '#']).next().unwrap_or(input);
    before_query
        .split_once("://")
        .is_some_and(|(scheme, _)| crate::is_rfc3986_scheme(scheme))
}

fn normalize_and_parse_url(input: &str, empty_msg: &str) -> Result<(String, Url), ProtocolError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidLink(empty_msg.to_string()));
    }
    if trimmed.bytes().any(|b| b.is_ascii_control()) {
        return Err(ProtocolError::InvalidLink(format!(
            "control characters not allowed in Telegram URL '{input}'"
        )));
    }
    let normalized = if has_explicit_scheme(trimmed) {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = Url::parse(&normalized)
        .map_err(|e| ProtocolError::InvalidLink(format!("malformed URL '{input}': {e}")))?;
    Ok((normalized, url))
}

fn reject_port_or_userinfo(
    url: &Url,
    authority_source: &str,
    raw: &str,
) -> Result<(), ProtocolError> {
    let Some((raw_scheme, rest)) = authority_source.split_once("://") else {
        return Err(ProtocolError::InvalidLink(format!(
            "malformed Telegram URL '{raw}'"
        )));
    };
    if !raw_scheme.eq_ignore_ascii_case(url.scheme()) {
        return Err(ProtocolError::InvalidLink(format!(
            "malformed Telegram URL '{raw}'"
        )));
    }
    let raw_authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
    if raw_authority.is_empty() {
        return Err(ProtocolError::InvalidLink(format!(
            "malformed Telegram URL '{raw}'"
        )));
    }
    let has_raw_userinfo = raw_authority.contains('@');
    let raw_host_port = raw_authority
        .rsplit_once('@')
        .map_or(raw_authority, |(_, hp)| hp);
    let has_raw_port = raw_host_port.contains(':');
    if url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || has_raw_userinfo
        || has_raw_port
    {
        return Err(ProtocolError::InvalidLink(format!(
            "unexpected port or userinfo in Telegram URL '{raw}'"
        )));
    }
    Ok(())
}

fn validate_tg_authority(url: &Url, raw: &str) -> Result<String, ProtocolError> {
    let host_raw = url.host_str().unwrap_or_default();
    let host = host_raw.to_ascii_lowercase();
    if !matches!(host.as_str(), "resolve" | "privatepost") {
        return Err(ProtocolError::InvalidLink(format!(
            "unsupported tg:// host '{host_raw}' in '{raw}'"
        )));
    }
    reject_port_or_userinfo(url, raw.trim(), raw)?;
    Ok(host)
}

struct TgQuery {
    host: String,
    domain: Option<String>,
    channel: Option<i64>,
    post: Option<i32>,
    thread_id: Option<i32>,
    comment_id: Option<i32>,
    single: bool,
}

fn parse_tg_query(url: &Url, raw: &str) -> Result<TgQuery, ProtocolError> {
    let host = validate_tg_authority(url, raw)?;
    if !matches!(url.path(), "" | "/") {
        return Err(ProtocolError::InvalidLink(format!(
            "unexpected path '{}' in tg:// URI '{raw}'",
            url.path()
        )));
    }
    let mut query = TgQuery {
        host,
        domain: None,
        channel: None,
        post: None,
        thread_id: None,
        comment_id: None,
        single: false,
    };

    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "domain" if !v.is_empty() => query.domain = Some(v.into_owned()),
            "channel" if !v.is_empty() => {
                query.channel = Some(parse_positive::<i64>(&v, "channel", raw)?);
            }
            "post" if !v.is_empty() => {
                query.post = Some(parse_positive::<i32>(&v, "post", raw)?);
            }
            "thread" if !v.is_empty() => {
                query.thread_id = Some(parse_positive::<i32>(&v, "thread", raw)?);
            }
            "comment" if !v.is_empty() => {
                query.comment_id = Some(parse_positive::<i32>(&v, "comment", raw)?);
            }
            "single" => query.single = parse_single_flag(&v),
            _ => {}
        }
    }
    Ok(query)
}

fn tg_target(q: &TgQuery, raw: &str) -> Result<(LinkTarget, &'static str), ProtocolError> {
    match q.host.as_str() {
        "resolve" => {
            let raw_username = q.domain.as_deref().ok_or_else(|| {
                ProtocolError::InvalidLink(format!("tg://resolve missing 'domain' in '{raw}'"))
            })?;
            Ok((
                LinkTarget::Username(clean_peer_username(raw_username, raw)?),
                "resolve",
            ))
        }
        "privatepost" => {
            let ch_id = q.channel.ok_or_else(|| {
                ProtocolError::InvalidLink(format!("tg://privatepost missing 'channel' in '{raw}'"))
            })?;
            Ok((LinkTarget::ChannelId(ch_id), "privatepost"))
        }
        other => Err(ProtocolError::InvalidLink(format!(
            "unsupported tg:// host '{other}' in '{raw}'"
        ))),
    }
}

fn parse_tg_peer_uri(url: &Url, raw: &str) -> Result<LinkTarget, ProtocolError> {
    let q = parse_tg_query(url, raw)?;
    Ok(tg_target(&q, raw)?.0)
}

fn validate_http_tme_authority(
    url: &Url,
    normalized: &str,
    raw: &str,
) -> Result<(), ProtocolError> {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if !matches!(host.as_str(), "t.me" | "telegram.me" | "telegram.dog") {
        return Err(ProtocolError::InvalidLink(format!(
            "unsupported Telegram host '{host}' in '{raw}'"
        )));
    }
    reject_port_or_userinfo(url, normalized, raw)
}

fn parse_http_peer_tme(
    url: &Url,
    normalized: &str,
    raw: &str,
) -> Result<LinkTarget, ProtocolError> {
    validate_http_tme_authority(url, normalized, raw)?;

    let segments: Vec<&str> = url
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();

    match segments.as_slice() {
        [user] | ["s", user] => Ok(LinkTarget::Username(clean_peer_username(user, raw)?)),
        ["c", _] | ["c", _, _] => Err(ProtocolError::InvalidLink(format!(
            "incomplete channel link in '{raw}'"
        ))),
        _ => Err(ProtocolError::InvalidLink(format!(
            "unrecognized Telegram peer URL '{raw}'"
        ))),
    }
}

fn parse_tg_uri(url: &Url, raw: &str) -> Result<ParsedLink, ProtocolError> {
    let q = parse_tg_query(url, raw)?;
    let (target, host_label) = tg_target(&q, raw)?;
    let message_id = q.post.ok_or_else(|| {
        ProtocolError::InvalidLink(format!("tg://{host_label} missing 'post' in '{raw}'"))
    })?;
    Ok(ParsedLink {
        target,
        message_id,
        topic_id: None,
        thread_id: q.thread_id,
        comment_id: q.comment_id,
        single: q.single,
    })
}

fn parse_topic_and_msg(rest: &[&str], raw: &str) -> Result<(Option<i32>, i32), ProtocolError> {
    match rest {
        [msg_str] => Ok((None, parse_positive::<i32>(msg_str, "message_id", raw)?)),
        [topic_str, msg_str] => Ok((
            Some(parse_positive::<i32>(topic_str, "topic_id", raw)?),
            parse_positive::<i32>(msg_str, "message_id", raw)?,
        )),
        _ => Err(ProtocolError::InvalidLink(format!(
            "unrecognized Telegram message path in '{raw}'"
        ))),
    }
}

fn parse_http_tme(url: &Url, normalized: &str, raw: &str) -> Result<ParsedLink, ProtocolError> {
    validate_http_tme_authority(url, normalized, raw)?;

    let mut thread_id: Option<i32> = None;
    let mut comment_id: Option<i32> = None;
    let mut single = false;
    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "thread" if !v.is_empty() => {
                thread_id = Some(parse_positive::<i32>(&v, "thread", raw)?);
            }
            "comment" if !v.is_empty() => {
                comment_id = Some(parse_positive::<i32>(&v, "comment", raw)?);
            }
            "single" => single = parse_single_flag(&v),
            _ => {}
        }
    }

    let segments: Vec<&str> = url
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();

    let (target, rest) = match segments.as_slice() {
        ["c", ch_str, rest @ ..] if matches!(rest.len(), 1 | 2) => (
            LinkTarget::ChannelId(parse_positive::<i64>(ch_str, "channel_id", raw)?),
            rest,
        ),
        ["s", user, rest @ ..] if matches!(rest.len(), 1 | 2) => {
            (LinkTarget::Username(clean_peer_username(user, raw)?), rest)
        }
        [user, rest @ ..] if matches!(rest.len(), 1 | 2) => {
            if rest.len() == 1 && (*user == "c" || *user == "s") {
                return Err(ProtocolError::InvalidLink(format!(
                    "missing message ID in '{raw}'"
                )));
            }
            (LinkTarget::Username(clean_peer_username(user, raw)?), rest)
        }
        _ => {
            return Err(ProtocolError::InvalidLink(format!(
                "unrecognized Telegram message path in '{raw}'"
            )));
        }
    };

    let (topic_id, message_id) = parse_topic_and_msg(rest, raw)?;
    Ok(ParsedLink {
        target,
        message_id,
        topic_id,
        thread_id,
        comment_id,
        single,
    })
}

fn clean_peer_username(raw_user: &str, raw_url: &str) -> Result<String, ProtocolError> {
    let cleaned = raw_user.trim_start_matches('@');
    if cleaned.is_empty() {
        return Err(ProtocolError::InvalidLink(format!(
            "empty username in '{raw_url}'"
        )));
    }
    let lower = cleaned.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "c" | "s" | "joinchat" | "addstickers" | "addemoji" | "share"
    ) {
        return Err(ProtocolError::InvalidLink(format!(
            "missing peer identifier in '{raw_url}'"
        )));
    }
    if !cleaned
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
        || cleaned.chars().all(|c| c.is_ascii_digit())
    {
        return Err(ProtocolError::InvalidLink(format!(
            "invalid peer username '{cleaned}' in '{raw_url}'"
        )));
    }
    Ok(cleaned.to_string())
}

fn parse_single_flag(val: &str) -> bool {
    let lower = val.trim().to_ascii_lowercase();
    !matches!(lower.as_str(), "0" | "false" | "no" | "off")
}

fn parse_positive<T>(val: &str, field: &str, raw: &str) -> Result<T, ProtocolError>
where
    T: std::str::FromStr + PartialOrd + Default,
{
    if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ProtocolError::InvalidLink(format!(
            "invalid {field} '{val}' in '{raw}'"
        )));
    }
    let parsed: T = val
        .parse()
        .map_err(|_| ProtocolError::InvalidLink(format!("invalid {field} '{val}' in '{raw}'")))?;
    if parsed <= T::default() {
        return Err(ProtocolError::InvalidLink(format!(
            "{field} must be positive in '{raw}'"
        )));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests;
