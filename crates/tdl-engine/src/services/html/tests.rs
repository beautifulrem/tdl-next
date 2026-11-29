use proptest::prelude::*;

use super::*;

#[test]
fn parses_telegram_html_tags_and_utf16_offsets() {
    // '😀' takes 2 UTF-16 code units!
    let html = r#"😀 <b>Hello</b> <i><a href="https://example.com?a=1&amp;b=2">world</a></i> <tg-spoiler>secret</tg-spoiler> <pre><code class="language-rust">fn x() {}</code></pre> <a href="tg://user?id=42">Bob</a> <blockquote expandable>q</blockquote>"#;
    let (text, entities) = parse_telegram_html(html).expect("parse");
    assert_eq!(text, "😀 Hello world secret fn x() {} Bob q");
    assert_eq!(
        entities,
        vec![
            MessageEntityData {
                offset: 3, // '😀' (2) + ' ' (1)
                length: 5, // "Hello"
                kind: MessageEntityKind::Bold,
            },
            MessageEntityData {
                offset: 9,
                length: 5, // "world"
                kind: MessageEntityKind::Italic,
            },
            MessageEntityData {
                offset: 9,
                length: 5,
                kind: MessageEntityKind::TextUrl {
                    url: "https://example.com?a=1&b=2".to_string(),
                },
            },
            MessageEntityData {
                offset: 15,
                length: 6, // "secret"
                kind: MessageEntityKind::Spoiler,
            },
            MessageEntityData {
                offset: 22,
                length: 9, // "fn x() {}"
                kind: MessageEntityKind::Pre {
                    language: "rust".to_string(),
                },
            },
            MessageEntityData {
                offset: 32,
                length: 3, // "Bob"
                kind: MessageEntityKind::MentionName { user_id: 42 },
            },
            MessageEntityData {
                offset: 36,
                length: 1, // "q"
                kind: MessageEntityKind::Blockquote { collapsed: true },
            },
        ]
    );
}

#[test]
fn preserves_plain_text_and_literal_lt_amp() {
    let (text, entities) = parse_telegram_html("x < 5 & y > 2").expect("plain");
    assert_eq!(text, "x < 5 & y > 2");
    assert!(entities.is_empty());
}

#[test]
fn handles_unquoted_href_trailing_slash_and_escaped_tg_user_amp() {
    let (t1, e1) =
        parse_telegram_html("<a href=https://example.com/>link</a>").expect("unquoted slash");
    assert_eq!(t1, "link");
    assert_eq!(
        e1,
        vec![MessageEntityData {
            offset: 0,
            length: 4,
            kind: MessageEntityKind::TextUrl {
                url: "https://example.com/".to_string(),
            },
        }]
    );

    let (t2, e2) =
        parse_telegram_html(r#"<a href="tg://user?foo=1&amp;id=42">Bob</a>"#).expect("tg user");
    assert_eq!(t2, "Bob");
    assert_eq!(
        e2,
        vec![MessageEntityData {
            offset: 0,
            length: 3,
            kind: MessageEntityKind::MentionName { user_id: 42 },
        }]
    );

    // Quoted trailing slash outside quotes remains self-closing
    let (t3, e3) =
        parse_telegram_html("a<br/>b<a href=\"https://example.com/\"/>c").expect("self closing");
    assert_eq!(t3, "a\nbc");
    assert!(e3.is_empty());
}

#[test]
fn strip_self_closing_slash_terminates_on_interior_slashes_and_mixed_attrs() {
    assert_eq!(strip_self_closing_slash("/"), ("", true));
    assert_eq!(strip_self_closing_slash("//"), ("/", true));
    assert_eq!(strip_self_closing_slash("a//"), ("a/", true));
    assert_eq!(strip_self_closing_slash("a/b/"), ("a/b", true));
    assert_eq!(strip_self_closing_slash("b / /"), ("b /", true));
    assert_eq!(strip_self_closing_slash("a foo/bar/"), ("a foo/bar", true));
    assert_eq!(
        strip_self_closing_slash("a foo/bar href=https://x.y/"),
        ("a foo/bar href=https://x.y/", false)
    );
    assert_eq!(
        strip_self_closing_slash(r#"a title="a/b" href=https://x.y/z/"#),
        (r#"a title="a/b" href=https://x.y/z/"#, false)
    );
    assert_eq!(
        strip_self_closing_slash(r#"a title="a/b" href="https://x.y/z/"/"#),
        (r#"a title="a/b" href="https://x.y/z/""#, true)
    );
    assert_eq!(
        strip_self_closing_slash("a foo=bar=baz/"),
        ("a foo=bar=baz/", false)
    );
    assert_eq!(strip_self_closing_slash("a = /"), ("a = /", false));
    assert_eq!(
        strip_self_closing_slash(r#"a = "x"/"#),
        (r#"a = "x""#, true)
    );
    assert_eq!(
        strip_self_closing_slash(r#"a href="x"/bar=1/"#),
        (r#"a href="x"/bar=1/"#, false)
    );
}

#[test]
fn terminates_on_malformed_slash_tags_and_mixed_attr_slash_edges() {
    // Malformed slash tag and attribute edge cases
    let (t1, e1) = parse_telegram_html("<a/b/>text").expect("slash in tag name");
    assert_eq!(t1, "text");
    assert!(e1.is_empty());

    let (t2, e2) = parse_telegram_html("<b / />text").expect("bare slash attr");
    assert_eq!(t2, "text");
    assert!(e2.is_empty());

    let (t3, e3) =
        parse_telegram_html("<a foo/bar href=https://x.y/>text</a>").expect("slash in bare attr");
    assert_eq!(t3, "text");
    assert_eq!(
        e3,
        vec![MessageEntityData {
            offset: 0,
            length: 4,
            kind: MessageEntityKind::TextUrl {
                url: "https://x.y/".to_string(),
            },
        }]
    );

    let (t4, e4) = parse_telegram_html("<a foo/bar/>text").expect("slash before closing");
    assert_eq!(t4, "text");
    assert!(e4.is_empty());

    // Mixed attribute / slash edge cases
    let (t5, e5) =
        parse_telegram_html(r#"<a title="a/b" href=https://x.y/z/>mix</a>"#).expect("mixed");
    assert_eq!(t5, "mix");
    assert_eq!(
        e5,
        vec![MessageEntityData {
            offset: 0,
            length: 3,
            kind: MessageEntityKind::TextUrl {
                url: "https://x.y/z/".to_string(),
            },
        }]
    );

    let (t6, e6) = parse_telegram_html("<a href=/>root</a>").expect("bare slash val");
    assert_eq!(t6, "root");
    assert_eq!(
        e6,
        vec![MessageEntityData {
            offset: 0,
            length: 4,
            kind: MessageEntityKind::TextUrl {
                url: "/".to_string(),
            },
        }]
    );

    let err = parse_telegram_html("<a href=/ />self-closed</a>")
        .expect_err("self-closed <a/> followed by an unmatched </a> is invalid");
    assert!(err.to_string().contains("unexpected closing tag"));

    let (t8, e8) = parse_telegram_html("<a href=https://x.y/ foo/bar/>self-closed")
        .expect("unquoted then bare slash");
    assert_eq!(t8, "self-closed");
    assert!(e8.is_empty());

    let (t9, e9) = parse_telegram_html("x<br / />y").expect("br with spaced slashes");
    assert_eq!(t9, "x\ny");
    assert!(e9.is_empty());
}

#[test]
fn parse_attributes_skips_stray_equals_and_preserves_following_href() {
    let (text, entities) =
        parse_telegram_html(r#"<a =foo href="https://ok.example">ok</a>"#).expect("stray eq");
    assert_eq!(text, "ok");
    assert_eq!(
        entities,
        vec![MessageEntityData {
            offset: 0,
            length: 2,
            kind: MessageEntityKind::TextUrl {
                url: "https://ok.example".to_string(),
            },
        }]
    );
}

#[test]
fn html_parser_scales_linearly_on_adversarial_inputs() {
    let amps = format!("{}&amp;", "&".repeat(100_000));
    let (t_amps, _) = parse_telegram_html(&amps).expect("amps");
    assert_eq!(t_amps.len(), 100_001);

    let open_tags = "<a".repeat(50_000);
    let (t_open, _) = parse_telegram_html(&open_tags).expect("open tags");
    assert_eq!(t_open, open_tags);

    let quoted_tags_even = format!("{}>", "<a\"".repeat(30_000));
    let _ = parse_telegram_html(&quoted_tags_even);

    let quoted_tags_odd = format!("{}>", "<a\"".repeat(30_001));
    let _ = parse_telegram_html(&quoted_tags_odd);

    let unquoted_fail_all = format!("{}\"x>\"", "<a ".repeat(30_000));
    let _ = parse_telegram_html(&unquoted_fail_all);

    let stack_mismatch = format!("{}{}", "<b>".repeat(50_000), "</i>".repeat(50_000));
    assert!(parse_telegram_html(&stack_mismatch).is_err());
}

#[test]
fn html_parser_rejects_unclosed_and_mismatched_tags() {
    let err = parse_telegram_html("<b>broken").expect_err("unclosed");
    assert!(err.to_string().contains("can't find end tag"));
    let err = parse_telegram_html("<b><i>broken</b></i>").expect_err("mismatched");
    assert!(err.to_string().contains("can't find end tag"));
    let err = parse_telegram_html("plain</b>").expect_err("unexpected close");
    assert!(err.to_string().contains("unexpected closing tag"));
}

proptest! {
    #[test]
    fn html_parser_never_panics_and_produces_valid_utf16_bounds(s in ".*") {
        if let Ok((text, entities)) = parse_telegram_html(&s) {
            let total_utf16 = text.encode_utf16().count() as i32;
            for ent in entities {
                prop_assert!(ent.offset >= 0);
                prop_assert!(ent.length > 0);
                prop_assert!(ent.offset + ent.length <= total_utf16);
            }
        }
    }

    #[test]
    fn html_parser_terminates_on_arbitrary_slash_tag_shapes(
        raw in "[<>/=\"' a-zA-Z0-9\\u{1F680}]{0,64}",
        inner in "[a-zA-Z0-9/=\"' \\u{1F680}]{0,32}",
        tail in "[a-zA-Z0-9 <>/\\u{1F680}]{0,16}"
    ) {
        for candidate in [raw, format!("<{inner}/>{tail}"), format!("<a {inner}/>{tail}</a>")] {
            if let Ok((text, entities)) = parse_telegram_html(&candidate) {
                let total_utf16 = text.encode_utf16().count() as i32;
                for ent in entities {
                    prop_assert!(ent.offset >= 0);
                    prop_assert!(ent.length > 0);
                    prop_assert!(ent.offset + ent.length <= total_utf16);
                }
            }
        }
    }
}
