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
    assert!(parse_peer_url("https://t.me/+123/1").is_err());
    assert!(parse_peer_url("t.me/joinchat/AbCdEfG").is_err());
    assert!(parse_peer_url("https://t.me/joinchat/12345").is_err());
    assert!(parse_link("https://t.me/joinchat/12345").is_err());
    assert!(parse_link("https://t.me/+123/1").is_err());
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
        "https:///t.me:443/durov/42",
        "http:///t.me:80/durov/42",
        "https:///@t.me/durov/42",
        "https://\\t.me:443/durov/42",
        "/t.me/durov/42",
        "/t.me:443/durov/42",
        "//t.me/durov/42",
        "\\t.me/durov/42",
        "https://t.me/du\trov/42",
        "https://t.me/du\nrov/42",
        "https:t.me:443\\a://b\\..\\..\\..\\durov\\42",
        "https:@t.me:443\\a://b\\..\\..\\..\\durov\\42",
        "http:t.me:80\\a://b\\..\\..\\..\\durov\\42",
        "https:\\t.me:443\\a://b\\..\\..\\..\\durov\\42",
        "https:t.me:443\\a://b\\..\\..\\..\\durov",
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
        parse_peer_url("TG://PRIVATEPOST?channel=123").expect("uppercase peer TG://PRIVATEPOST"),
        LinkTarget::ChannelId(123)
    );

    // Schemeless URL with `://` inside query string must still normalize to https://.
    assert_eq!(
        parse_link("t.me/durov/42?url=https://example.com").expect("schemeless query url"),
        parse_link("https://t.me/durov/42").expect("explicit https")
    );
    // Reject extra path segments on tg:// URIs and leading '+' signs on numeric IDs.
    assert!(parse_link("tg://resolve/extra?domain=durov&post=42").is_err());
    assert!(parse_peer_url("tg://resolve/extra?domain=durov").is_err());
    assert!(parse_link("https://t.me/durov/+42").is_err());
    assert!(parse_link("tg://privatepost?channel=+123&post=4").is_err());
}
