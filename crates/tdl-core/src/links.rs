use std::path::PathBuf;

pub use tdl_protocol::{LinkTarget, parse_peer_url};
use tdl_protocol::{ParsedLink, parse_link};

use crate::error::CoreError;

/// Parsed input source for `dl` / `forward --from` / batch inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageSourceInput {
    /// A Telegram message URL (`t.me/...`, `telegram.me/...`, `telegram.dog/...`, `tg://...`).
    Link(ParsedLink),
    /// A bare `@username` peer reference without a message ID.
    Peer(String),
    /// A local JSON export file path (`result.json` or `tdln-export.json`).
    ExportFile(PathBuf),
}

/// Classifies and parses an input source string as a Telegram message link, `@peer`, or file path.
///
/// Unlike Go `forward.go:121` (which only checked `strings.HasPrefix(p, "http")`), this detects
/// `http://`, `https://`, `tg://`, schemeless `t.me/` / `telegram.me/` / `telegram.dog/`, and `@user`.
pub fn parse_message_source(input: &str) -> Result<MessageSourceInput, CoreError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidLink(
            "message source must not be empty".to_string(),
        ));
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("tg://")
        || tdl_protocol::has_telegram_host_prefix(trimmed)
    {
        let parsed = parse_link(trimmed)?;
        return Ok(MessageSourceInput::Link(parsed));
    }

    if let Some(after_at) = trimmed.strip_prefix('@') {
        if after_at.is_empty() {
            return Err(CoreError::InvalidLink("empty @username".to_string()));
        }
        if after_at.contains('/') {
            let synthetic = format!("https://t.me/{after_at}");
            let parsed = parse_link(&synthetic)?;
            return Ok(MessageSourceInput::Link(parsed));
        }
        return Ok(MessageSourceInput::Peer(after_at.to_string()));
    }

    // Trim link syntax only: whitespace is part of the export file name.
    Ok(MessageSourceInput::ExportFile(PathBuf::from(input)))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn classifies_urls_schemeless_peers_and_files() {
        assert!(matches!(
            parse_message_source("https://t.me/durov/42").expect("url"),
            MessageSourceInput::Link(ParsedLink {
                target: LinkTarget::Username(ref u),
                message_id: 42,
                ..
            }) if u == "durov"
        ));
        assert!(matches!(
            parse_message_source("t.me/c/12345/67?comment=89").expect("schemeless"),
            MessageSourceInput::Link(ParsedLink {
                target: LinkTarget::ChannelId(12345),
                message_id: 67,
                comment_id: Some(89),
                ..
            })
        ));
        assert!(matches!(
            parse_message_source("tg://privatepost?channel=99&post=5").expect("tg"),
            MessageSourceInput::Link(ParsedLink {
                target: LinkTarget::ChannelId(99),
                message_id: 5,
                ..
            })
        ));
        assert!(matches!(
            parse_message_source("@telegram").expect("peer"),
            MessageSourceInput::Peer(ref p) if p == "telegram"
        ));
        assert!(matches!(
            parse_message_source("@telegram/42").expect("peer msg"),
            MessageSourceInput::Link(ParsedLink {
                target: LinkTarget::Username(ref u),
                message_id: 42,
                ..
            }) if u == "telegram"
        ));
        assert_eq!(
            parse_message_source("exports/result.json").expect("file"),
            MessageSourceInput::ExportFile(PathBuf::from("exports/result.json"))
        );
        for host in ["T.Me", "TELEGRAM.me", "Telegram.Dog"] {
            assert!(matches!(
                parse_message_source(&format!("{host}/durov/42")).expect("link"),
                MessageSourceInput::Link(ParsedLink { message_id: 42, .. })
            ));
        }
        for path in [
            "./a.json ",
            " a.json",
            "/tmp/a.json ",
            "t.me.json",
            "t.me.local/export.json",
        ] {
            assert_eq!(
                parse_message_source(path).expect("export path"),
                MessageSourceInput::ExportFile(PathBuf::from(path))
            );
        }
        assert!(parse_message_source("   ").is_err());
        assert!(parse_message_source("@").is_err());
    }

    proptest! {
        #[test]
        fn link_parser_normalization_and_no_panic(
            arbitrary in ".*",
            host in prop_oneof![Just("t.me"), Just("telegram.me"), Just("telegram.dog")],
            use_scheme in any::<bool>(),
            use_at in any::<bool>(),
            use_preview in any::<bool>(),
            user in "[a-zA-Z][a-zA-Z0-9_]{3,16}",
            topic in proptest::option::of(1i32..10_000),
            msg_id in 1i32..1_000_000,
            thread_id in proptest::option::of(1i32..10_000),
            comment_id in proptest::option::of(1i32..10_000),
            single in any::<bool>(),
        ) {
            // Arbitrary input never panics
            let _ = parse_link(&arbitrary);
            let _ = parse_message_source(&arbitrary);

            let scheme = if use_scheme { "https://" } else { "" };
            let preview = if use_preview { "s/" } else { "" };
            let at = if use_at { "@" } else { "" };
            let topic_seg = topic.map(|t| format!("{t}/")).unwrap_or_default();
            let mut query_parts = Vec::new();
            if let Some(tid) = thread_id {
                query_parts.push(format!("thread={tid}"));
            }
            if let Some(cid) = comment_id {
                query_parts.push(format!("comment={cid}"));
            }
            if single {
                query_parts.push("single=1".to_string());
            }
            let query = if query_parts.is_empty() {
                String::new()
            } else {
                format!("?{}", query_parts.join("&"))
            };

            let url = format!("{scheme}{host}/{preview}{at}{user}/{topic_seg}{msg_id}{query}");
            let parsed = parse_link(&url).expect("valid generated link");
            prop_assert_eq!(parsed.target, LinkTarget::Username(user));
            prop_assert_eq!(parsed.message_id, msg_id);
            prop_assert_eq!(parsed.topic_id, topic);
            prop_assert_eq!(parsed.thread_id, thread_id);
            prop_assert_eq!(parsed.comment_id, comment_id);
            prop_assert_eq!(parsed.single, single);
        }
    }
}
