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
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidLink("empty link".to_string()));
    }

    let normalized = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };

    let url = Url::parse(&normalized)
        .map_err(|e| ProtocolError::InvalidLink(format!("malformed URL '{input}': {e}")))?;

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

    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidLink("empty peer URL".to_string()));
    }

    let normalized = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };

    let url = Url::parse(&normalized)
        .map_err(|e| ProtocolError::InvalidLink(format!("malformed URL '{input}': {e}")))?;

    match url.scheme() {
        "tg" => parse_tg_peer_uri(&url, input),
        "http" | "https" => parse_http_peer_tme(&url, &normalized, input),
        other => Err(ProtocolError::InvalidLink(format!(
            "unsupported scheme '{other}' in '{input}'"
        ))),
    }
}

fn validate_tg_authority(url: &Url, raw: &str) -> Result<String, ProtocolError> {
    let host_raw = url.host_str().unwrap_or_default();
    let host = host_raw.to_ascii_lowercase();
    if !matches!(host.as_str(), "resolve" | "privatepost") {
        return Err(ProtocolError::InvalidLink(format!(
            "unsupported tg:// host '{host_raw}' in '{raw}'"
        )));
    }
    let raw_authority = raw
        .trim()
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#', '\\']).next().unwrap_or_default())
        .unwrap_or_default();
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
    Ok(host)
}

fn parse_tg_peer_uri(url: &Url, raw: &str) -> Result<LinkTarget, ProtocolError> {
    let host = validate_tg_authority(url, raw)?;
    let mut domain: Option<String> = None;
    let mut channel: Option<i64> = None;

    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "domain" if !v.is_empty() => domain = Some(v.into_owned()),
            "channel" if !v.is_empty() => {
                channel = Some(parse_positive_i64(&v, "channel", raw)?);
            }
            "post" if !v.is_empty() => {
                parse_positive_i32(&v, "post", raw)?;
            }
            "thread" if !v.is_empty() => {
                parse_positive_i32(&v, "thread", raw)?;
            }
            "comment" if !v.is_empty() => {
                parse_positive_i32(&v, "comment", raw)?;
            }
            _ => {}
        }
    }

    match host.as_str() {
        "resolve" => {
            let raw_username = domain.ok_or_else(|| {
                ProtocolError::InvalidLink(format!("tg://resolve missing 'domain' in '{raw}'"))
            })?;
            Ok(LinkTarget::Username(clean_peer_username(
                &raw_username,
                raw,
            )?))
        }
        "privatepost" => {
            let ch_id = channel.ok_or_else(|| {
                ProtocolError::InvalidLink(format!("tg://privatepost missing 'channel' in '{raw}'"))
            })?;
            Ok(LinkTarget::ChannelId(ch_id))
        }
        other => Err(ProtocolError::InvalidLink(format!(
            "unsupported tg:// host '{other}' in '{raw}'"
        ))),
    }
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
    let raw_authority = normalized
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#', '\\']).next().unwrap_or_default())
        .unwrap_or_default();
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
        [user] => Ok(LinkTarget::Username(clean_peer_username(user, raw)?)),
        ["s", user] => Ok(LinkTarget::Username(clean_peer_username(user, raw)?)),
        ["c", _] | ["c", _, _] => Err(ProtocolError::InvalidLink(format!(
            "incomplete channel link in '{raw}'"
        ))),
        _ => Err(ProtocolError::InvalidLink(format!(
            "unrecognized Telegram peer URL '{raw}'"
        ))),
    }
}

fn parse_tg_uri(url: &Url, raw: &str) -> Result<ParsedLink, ProtocolError> {
    let host = validate_tg_authority(url, raw)?;
    let mut domain: Option<String> = None;
    let mut channel: Option<i64> = None;
    let mut post: Option<i32> = None;
    let mut thread_id: Option<i32> = None;
    let mut comment_id: Option<i32> = None;
    let mut single = false;

    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "domain" if !v.is_empty() => domain = Some(v.into_owned()),
            "channel" if !v.is_empty() => {
                channel = Some(parse_positive_i64(&v, "channel", raw)?);
            }
            "post" if !v.is_empty() => {
                post = Some(parse_positive_i32(&v, "post", raw)?);
            }
            "thread" if !v.is_empty() => {
                thread_id = Some(parse_positive_i32(&v, "thread", raw)?);
            }
            "comment" if !v.is_empty() => {
                comment_id = Some(parse_positive_i32(&v, "comment", raw)?);
            }
            "single" => single = parse_single_flag(&v),
            _ => {}
        }
    }

    match host.as_str() {
        "resolve" => {
            let raw_username = domain.ok_or_else(|| {
                ProtocolError::InvalidLink(format!("tg://resolve missing 'domain' in '{raw}'"))
            })?;
            let username = clean_username(&raw_username, raw)?;
            let message_id = post.ok_or_else(|| {
                ProtocolError::InvalidLink(format!("tg://resolve missing 'post' in '{raw}'"))
            })?;
            Ok(ParsedLink {
                target: LinkTarget::Username(username),
                message_id,
                topic_id: None,
                thread_id,
                comment_id,
                single,
            })
        }
        "privatepost" => {
            let ch_id = channel.ok_or_else(|| {
                ProtocolError::InvalidLink(format!("tg://privatepost missing 'channel' in '{raw}'"))
            })?;
            let message_id = post.ok_or_else(|| {
                ProtocolError::InvalidLink(format!("tg://privatepost missing 'post' in '{raw}'"))
            })?;
            Ok(ParsedLink {
                target: LinkTarget::ChannelId(ch_id),
                message_id,
                topic_id: None,
                thread_id,
                comment_id,
                single,
            })
        }
        other => Err(ProtocolError::InvalidLink(format!(
            "unsupported tg:// host '{other}' in '{raw}'"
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
                thread_id = Some(parse_positive_i32(&v, "thread", raw)?);
            }
            "comment" if !v.is_empty() => {
                comment_id = Some(parse_positive_i32(&v, "comment", raw)?);
            }
            "single" => single = parse_single_flag(&v),
            _ => {}
        }
    }

    let segments: Vec<&str> = url
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();

    match segments.as_slice() {
        // t.me/c/<channel_id>/<msg_id>
        ["c", ch_str, msg_str] => {
            let ch_id = parse_positive_i64(ch_str, "channel_id", raw)?;
            let message_id = parse_positive_i32(msg_str, "message_id", raw)?;
            Ok(ParsedLink {
                target: LinkTarget::ChannelId(ch_id),
                message_id,
                topic_id: None,
                thread_id,
                comment_id,
                single,
            })
        }
        // t.me/c/<channel_id>/<topic_id>/<msg_id>
        ["c", ch_str, topic_str, msg_str] => {
            let ch_id = parse_positive_i64(ch_str, "channel_id", raw)?;
            let topic_id = parse_positive_i32(topic_str, "topic_id", raw)?;
            let message_id = parse_positive_i32(msg_str, "message_id", raw)?;
            Ok(ParsedLink {
                target: LinkTarget::ChannelId(ch_id),
                message_id,
                topic_id: Some(topic_id),
                thread_id,
                comment_id,
                single,
            })
        }
        // t.me/s/<username>/<msg_id>
        ["s", user, msg_str] => {
            let clean = clean_username(user, raw)?;
            let message_id = parse_positive_i32(msg_str, "message_id", raw)?;
            Ok(ParsedLink {
                target: LinkTarget::Username(clean),
                message_id,
                topic_id: None,
                thread_id,
                comment_id,
                single,
            })
        }
        // t.me/s/<username>/<topic_id>/<msg_id>
        ["s", user, topic_str, msg_str] => {
            let clean = clean_username(user, raw)?;
            let topic_id = parse_positive_i32(topic_str, "topic_id", raw)?;
            let message_id = parse_positive_i32(msg_str, "message_id", raw)?;
            Ok(ParsedLink {
                target: LinkTarget::Username(clean),
                message_id,
                topic_id: Some(topic_id),
                thread_id,
                comment_id,
                single,
            })
        }
        // t.me/<username>/<msg_id>
        [user, msg_str] => {
            if *user == "c" || *user == "s" {
                return Err(ProtocolError::InvalidLink(format!(
                    "missing message ID in '{raw}'"
                )));
            }
            let clean = clean_username(user, raw)?;
            let message_id = parse_positive_i32(msg_str, "message_id", raw)?;
            Ok(ParsedLink {
                target: LinkTarget::Username(clean),
                message_id,
                topic_id: None,
                thread_id,
                comment_id,
                single,
            })
        }
        // t.me/<username>/<topic_id>/<msg_id>
        [user, topic_str, msg_str] => {
            let clean = clean_username(user, raw)?;
            let topic_id = parse_positive_i32(topic_str, "topic_id", raw)?;
            let message_id = parse_positive_i32(msg_str, "message_id", raw)?;
            Ok(ParsedLink {
                target: LinkTarget::Username(clean),
                message_id,
                topic_id: Some(topic_id),
                thread_id,
                comment_id,
                single,
            })
        }
        _ => Err(ProtocolError::InvalidLink(format!(
            "unrecognized Telegram message path in '{raw}'"
        ))),
    }
}

fn clean_username(raw_user: &str, raw_url: &str) -> Result<String, ProtocolError> {
    let cleaned = raw_user.trim_start_matches('@');
    if cleaned.is_empty() {
        return Err(ProtocolError::InvalidLink(format!(
            "empty username in '{raw_url}'"
        )));
    }
    Ok(cleaned.to_string())
}

fn clean_peer_username(raw_user: &str, raw_url: &str) -> Result<String, ProtocolError> {
    let cleaned = clean_username(raw_user, raw_url)?;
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
    Ok(cleaned)
}

fn parse_single_flag(val: &str) -> bool {
    let lower = val.trim().to_ascii_lowercase();
    !matches!(lower.as_str(), "0" | "false" | "no" | "off")
}

fn parse_positive_i32(val: &str, field: &str, raw: &str) -> Result<i32, ProtocolError> {
    let parsed: i32 = val
        .parse()
        .map_err(|_| ProtocolError::InvalidLink(format!("invalid {field} '{val}' in '{raw}'")))?;
    if parsed <= 0 {
        return Err(ProtocolError::InvalidLink(format!(
            "{field} must be positive in '{raw}'"
        )));
    }
    Ok(parsed)
}

fn parse_positive_i64(val: &str, field: &str, raw: &str) -> Result<i64, ProtocolError> {
    let parsed: i64 = val
        .parse()
        .map_err(|_| ProtocolError::InvalidLink(format!("invalid {field} '{val}' in '{raw}'")))?;
    if parsed <= 0 {
        return Err(ProtocolError::InvalidLink(format!(
            "{field} must be positive in '{raw}'"
        )));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests;
