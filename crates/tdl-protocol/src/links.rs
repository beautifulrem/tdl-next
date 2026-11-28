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
mod tests {
    use super::*;

    #[test]
    fn parses_all_tme_and_tg_formats() {
        assert_eq!(
            parse_link("https://t.me/durov/42").expect("parse"),
            ParsedLink {
                target: LinkTarget::Username("durov".into()),
                message_id: 42,
                topic_id: None,
                thread_id: None,
                comment_id: None,
                single: false,
            }
        );

        // Schemeless + trailing slash
        assert_eq!(
            parse_link("t.me/durov/10/99/").expect("parse"),
            ParsedLink {
                target: LinkTarget::Username("durov".into()),
                message_id: 99,
                topic_id: Some(10),
                thread_id: None,
                comment_id: None,
                single: false,
            }
        );

        // Preview URL t.me/s/
        assert_eq!(
            parse_link("https://t.me/s/telegram/300?single").expect("parse"),
            ParsedLink {
                target: LinkTarget::Username("telegram".into()),
                message_id: 300,
                topic_id: None,
                thread_id: None,
                comment_id: None,
                single: true,
            }
        );

        // Fixes Go's /c/<id>/<msg>?comment=<cid> bug where Go passed "c" as peer
        assert_eq!(
            parse_link("https://t.me/c/1234567890/55?comment=77&thread=12").expect("parse"),
            ParsedLink {
                target: LinkTarget::ChannelId(1_234_567_890),
                message_id: 55,
                topic_id: None,
                thread_id: Some(12),
                comment_id: Some(77),
                single: false,
            }
        );

        // Private channel topic
        assert_eq!(
            parse_link("https://telegram.me/c/987654/5/88").expect("parse"),
            ParsedLink {
                target: LinkTarget::ChannelId(987_654),
                message_id: 88,
                topic_id: Some(5),
                thread_id: None,
                comment_id: None,
                single: false,
            }
        );

        // tg://resolve & tg://privatepost
        assert_eq!(
            parse_link("tg://resolve?domain=news&post=123&comment=456&single").expect("parse"),
            ParsedLink {
                target: LinkTarget::Username("news".into()),
                message_id: 123,
                topic_id: None,
                thread_id: None,
                comment_id: Some(456),
                single: true,
            }
        );
        assert_eq!(
            parse_link("tg://privatepost?channel=112233&post=44&thread=9").expect("parse"),
            ParsedLink {
                target: LinkTarget::ChannelId(112_233),
                message_id: 44,
                topic_id: None,
                thread_id: Some(9),
                comment_id: None,
                single: false,
            }
        );
    }

    #[test]
    fn rejects_invalid_links() {
        assert!(parse_link("").is_err());
        assert!(parse_link("https://example.com/user/1").is_err());
        assert!(parse_link("https://t.me/c/123").is_err());
        assert!(parse_link("https://t.me/user/0").is_err());
        assert!(parse_link("tg://resolve?domain=user").is_err());
        assert!(parse_link("https://t.me/@/42").is_err());
    }

    #[test]
    fn handles_at_prefix_preview_topics_and_single_flag_values() {
        assert_eq!(
            parse_link("https://t.me/@durov/42").expect("strip @"),
            ParsedLink {
                target: LinkTarget::Username("durov".into()),
                message_id: 42,
                topic_id: None,
                thread_id: None,
                comment_id: None,
                single: false,
            }
        );
        assert_eq!(
            parse_link("tg://resolve?domain=@news&post=10&single=0").expect("tg @ + single=0"),
            ParsedLink {
                target: LinkTarget::Username("news".into()),
                message_id: 10,
                topic_id: None,
                thread_id: None,
                comment_id: None,
                single: false,
            }
        );
        assert_eq!(
            parse_link("https://t.me/s/durov/10/99").expect("4-segment preview topic"),
            ParsedLink {
                target: LinkTarget::Username("durov".into()),
                message_id: 99,
                topic_id: Some(10),
                thread_id: None,
                comment_id: None,
                single: false,
            }
        );
        assert!(
            !parse_link("https://t.me/durov/42?single=0")
                .expect("single=0")
                .single
        );
        assert!(
            !parse_link("https://t.me/durov/42?single=false")
                .expect("single=false")
                .single
        );
        assert!(
            parse_link("https://t.me/durov/42?single")
                .expect("single bare")
                .single
        );
        assert!(
            parse_link("https://t.me/durov/42?single=1")
                .expect("single=1")
                .single
        );
        assert!(
            parse_link("https://t.me/durov/42?single=true")
                .expect("single=true")
                .single
        );
    }

    #[test]
    fn parses_single_segment_and_message_peer_urls() {
        assert_eq!(
            parse_peer_url("t.me/targetchan").expect("schemeless t.me"),
            LinkTarget::Username("targetchan".into())
        );
        assert_eq!(
            parse_peer_url("https://t.me/targetchan").expect("https t.me"),
            LinkTarget::Username("targetchan".into())
        );
        assert_eq!(
            parse_peer_url("http://t.me/targetchan/").expect("http trailing slash"),
            LinkTarget::Username("targetchan".into())
        );
        assert_eq!(
            parse_peer_url("https://t.me/@targetchan?start=1").expect("@ + query"),
            LinkTarget::Username("targetchan".into())
        );
        assert_eq!(
            parse_peer_url("telegram.me/targetchan").expect("telegram.me"),
            LinkTarget::Username("targetchan".into())
        );
        assert_eq!(
            parse_peer_url("https://telegram.dog/targetchan").expect("telegram.dog"),
            LinkTarget::Username("targetchan".into())
        );
        assert_eq!(
            parse_peer_url("https://t.me/s/targetchan").expect("preview channel url"),
            LinkTarget::Username("targetchan".into())
        );
        assert_eq!(
            parse_peer_url("tg://resolve?domain=targetchan").expect("tg resolve"),
            LinkTarget::Username("targetchan".into())
        );
        assert_eq!(
            parse_peer_url("tg://resolve?domain=@targetchan&start=ref").expect("tg resolve @"),
            LinkTarget::Username("targetchan".into())
        );
        assert_eq!(
            parse_peer_url("https://t.me/c/2001/11").expect("private channel msg url"),
            LinkTarget::ChannelId(2001)
        );
        assert_eq!(
            parse_peer_url("https://t.me/targetchan/11").expect("public channel msg url"),
            LinkTarget::Username("targetchan".into())
        );
    }

    #[test]
    fn rejects_invalid_peer_urls() {
        assert!(parse_peer_url("").is_err());
        assert!(parse_peer_url("https://example.com/foo").is_err());
        assert!(parse_peer_url("ftp://t.me/targetchan").is_err());
        assert!(parse_peer_url("https://t.me/").is_err());
        assert!(parse_peer_url("https://t.me/@").is_err());
        assert!(parse_peer_url("t.me/c/").is_err());
        assert!(parse_peer_url("https://t.me/c/2001").is_err());
        assert!(parse_peer_url("https://t.me/s/").is_err());
        assert!(parse_peer_url("https://t.me/+AbCdEfG").is_err());
        assert!(parse_peer_url("t.me/joinchat/AbCdEfG").is_err());
        assert!(parse_peer_url("t.me/12345").is_err());
        assert!(parse_peer_url("t.me/targetchan/not_a_num").is_err());
        assert!(parse_peer_url("tg://resolve").is_err());
        assert!(parse_peer_url("tg://resolve?domain=").is_err());
        assert!(parse_peer_url("tg://resolve?domain=targetchan&post=0").is_err());
        assert!(parse_peer_url("tg://join?invite=abc").is_err());
    }

    #[test]
    fn rejects_port_and_userinfo_in_http_message_and_peer_links() {
        for bad in [
            "https://user:pass@t.me:8443/durov/42",
            "https://user@t.me/durov/42",
            "https://@t.me/durov/42",
            "https://t.me:8443/durov/42",
            "https://t.me:443/c/12345/67",
            "http://t.me:80/durov/42",
            "http://user:pass@telegram.me/s/durov/42",
            "https://telegram.dog:8443/s/durov/10/20",
            "https://t.me:8080/durov/10/20",
            "https://t.me:8443/c/12345/5/67",
            "t.me:8443/durov/42",
            "user@telegram.dog/durov/42",
            "https://user:pass@t.me:8443/durov",
            "https://t.me:443/durov",
        ] {
            assert!(
                parse_link(bad).is_err(),
                "parse_link unexpectedly accepted port/userinfo URL: {bad}"
            );
            assert!(
                parse_peer_url(bad).is_err(),
                "parse_peer_url unexpectedly accepted port/userinfo URL: {bad}"
            );
        }
    }

    #[test]
    fn rejects_port_and_userinfo_and_supports_uppercase_tg_uris() {
        for bad in [
            "tg://user:pass@resolve:8443?domain=durov&post=42",
            "tg://user@resolve?domain=durov&post=42",
            "tg://@resolve?domain=durov&post=42",
            "tg://resolve:8443?domain=durov&post=42",
            "tg://privatepost:443?channel=123&post=4",
            "tg://user:pass@resolve?domain=durov",
            "tg://resolve:8443?domain=durov",
            "tg://privatepost:443?channel=123",
            "TG://USER@RESOLVE:8443?domain=durov&post=42",
        ] {
            assert!(
                parse_link(bad).is_err(),
                "parse_link unexpectedly accepted port/userinfo tg:// URI: {bad}"
            );
            assert!(
                parse_peer_url(bad).is_err(),
                "parse_peer_url unexpectedly accepted port/userinfo tg:// URI: {bad}"
            );
        }

        assert_eq!(
            parse_link("TG://RESOLVE?domain=durov&post=42").expect("uppercase TG://RESOLVE"),
            parse_link("tg://resolve?domain=durov&post=42").expect("lowercase tg://resolve")
        );
        assert_eq!(
            parse_link("TG://PRIVATEPOST?channel=123&post=4").expect("uppercase TG://PRIVATEPOST"),
            parse_link("tg://privatepost?channel=123&post=4").expect("lowercase tg://privatepost")
        );
        assert_eq!(
            parse_peer_url("TG://RESOLVE?domain=durov").expect("uppercase peer TG://RESOLVE"),
            LinkTarget::Username("durov".into())
        );
        assert_eq!(
            parse_peer_url("TG://PRIVATEPOST?channel=123")
                .expect("uppercase peer TG://PRIVATEPOST"),
            LinkTarget::ChannelId(123)
        );
    }
}
