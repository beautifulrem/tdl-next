use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, header};
use proptest::prelude::*;
use tdl_core::Namespace;
use tdl_serve::{
    ByteRange, RangeOutcome, ServeAuthMode, ServeConfig, ServeError, ServerChunkCache,
    authorize_request, content_disposition_attachment, escape_html, parse_media_route,
    parse_range_header, resolve_serve_token, sanitize_content_type, sanitize_disposition_filename,
};
use tdl_storage::{SecretBackendMode, SecretStore, ServeAuthToken};
use tempfile::tempdir;

#[test]
fn config_rejects_non_loopback_without_opt_in_and_redacts_token_in_debug() {
    let mut cfg = ServeConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080),
        allow_non_loopback: false,
        ..ServeConfig::default()
    };
    let err = cfg
        .validate()
        .expect_err("0.0.0.0 without opt-in must fail closed");
    assert!(matches!(err, ServeError::InvalidConfig(_)));

    cfg.allow_non_loopback = true;
    cfg.validate()
        .expect("explicit allow_non_loopback=true passes validation");

    let secret = "super-secret-bearer-token-value-123456";
    let tok = ServeAuthToken::new(secret).expect("token");
    let cfg_with_tok = ServeConfig {
        auth_mode: ServeAuthMode::Explicit(tok),
        ..ServeConfig::default()
    };
    let dbg = format!("{cfg_with_tok:?}");
    assert!(!dbg.contains(secret), "Debug leaked token: {dbg}");
    assert!(dbg.contains("[REDACTED]"));
}

#[test]
fn auth_resolution_modes_and_constant_time_bearer_validation() {
    let tmp = tempdir().expect("tempdir");
    let secrets =
        SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly).expect("secrets");
    let ns = Namespace::default();

    let first = resolve_serve_token(&secrets, &ns, &ServeAuthMode::StoreOrGenerate)
        .expect("generate and store");
    let reloaded =
        resolve_serve_token(&secrets, &ns, &ServeAuthMode::StoreOrGenerate).expect("reload");
    assert_eq!(first, reloaded);

    let ephemeral =
        resolve_serve_token(&secrets, &ns, &ServeAuthMode::GenerateEphemeral).expect("ephemeral");
    assert_ne!(ephemeral, first);
    let still_stored =
        resolve_serve_token(&secrets, &ns, &ServeAuthMode::StoreOrGenerate).expect("unchanged");
    assert_eq!(still_stored, first);

    let mut headers = HeaderMap::new();
    assert!(!authorize_request(&headers, &first));

    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Basic dXNlcjpwYXNz"),
    );
    assert!(!authorize_request(&headers, &first));

    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer wrong-token"),
    );
    assert!(!authorize_request(&headers, &first));

    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("bearer {}", first.as_str())).expect("hdr"),
    );
    assert!(authorize_request(&headers, &first));

    // Duplicate Authorization headers must be rejected.
    headers.append(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", first.as_str())).expect("hdr"),
    );
    assert!(!authorize_request(&headers, &first));
}

#[test]
fn range_parser_covers_all_rfc9110_forms_and_edge_cases() {
    // Zero-byte file
    assert_eq!(
        parse_range_header(None, 0, 16),
        RangeOutcome::Full { total_size: 0 }
    );
    assert_eq!(
        parse_range_header(Some("bytes=0-0"), 0, 16),
        RangeOutcome::Unsatisfiable { total_size: 0 }
    );
    assert_eq!(
        parse_range_header(Some("bytes=-1"), 0, 16),
        RangeOutcome::Unsatisfiable { total_size: 0 }
    );

    // Unknown range unit ignored per RFC 9110
    assert_eq!(
        parse_range_header(Some("items=0-5"), 1000, 16),
        RangeOutcome::Full { total_size: 1000 }
    );

    // Single closed, clamped, open-ended, suffix
    assert_eq!(
        parse_range_header(Some("bytes=0-0"), 1000, 16),
        RangeOutcome::Single {
            range: ByteRange {
                start: 0,
                end_inclusive: 0
            },
            total_size: 1000
        }
    );
    assert_eq!(
        parse_range_header(Some("bytes=900-5000"), 1000, 16),
        RangeOutcome::Single {
            range: ByteRange {
                start: 900,
                end_inclusive: 999
            },
            total_size: 1000
        }
    );
    assert_eq!(
        parse_range_header(Some("bytes=900-"), 1000, 16),
        RangeOutcome::Single {
            range: ByteRange {
                start: 900,
                end_inclusive: 999
            },
            total_size: 1000
        }
    );
    assert_eq!(
        parse_range_header(Some("bytes=-64"), 1000, 16),
        RangeOutcome::Single {
            range: ByteRange {
                start: 936,
                end_inclusive: 999
            },
            total_size: 1000
        }
    );
    assert_eq!(
        parse_range_header(Some("bytes=-999999"), 1000, 16),
        RangeOutcome::Single {
            range: ByteRange {
                start: 0,
                end_inclusive: 999
            },
            total_size: 1000
        }
    );

    // Multi-range and cap enforcement
    assert_eq!(
        parse_range_header(Some("bytes=0-3, 10-13"), 1000, 16),
        RangeOutcome::Multiple {
            ranges: vec![
                ByteRange {
                    start: 0,
                    end_inclusive: 3
                },
                ByteRange {
                    start: 10,
                    end_inclusive: 13
                },
            ],
            total_size: 1000
        }
    );
    assert_eq!(
        parse_range_header(Some("bytes=0-0, 1-1, 2-2"), 1000, 2),
        RangeOutcome::Unsatisfiable { total_size: 1000 }
    );

    // Unsatisfiable and malformed
    for bad in [
        "bytes=1000-",
        "bytes=99999-100000",
        "bytes=-0",
        "bytes=10-5",
        "bytes=abc-def",
        "bytes=-",
        "bytes=",
        "malformed",
    ] {
        assert_eq!(
            parse_range_header(Some(bad), 1000, 16),
            RangeOutcome::Unsatisfiable { total_size: 1000 },
            "expected Unsatisfiable for {bad:?}"
        );
    }
}

#[test]
fn headers_sanitize_injection_vectors_and_html_escapes() {
    let vectors = [
        r#"evil"; filename="pwned.exe"#,
        "evil\"; filename=\"pwn.exe\r\nX-Inject: 1",
        "evil\"\r\nX-Injected: pwn\r\n.bin",
        "report\"\r\nX-Evil: 1.bin",
        "a\x00b/..\\c;d.bin",
        "",
        ".",
        "..",
        "测试视频.mp4",
    ];

    for raw in vectors {
        let cd = content_disposition_attachment(raw);
        let s = cd.to_str().expect("valid ascii HeaderValue");
        assert!(!s.contains('\r') && !s.contains('\n') && !s.contains('\0'));
        assert!(!s.to_ascii_lowercase().contains("x-inject"));
        assert!(!s.to_ascii_lowercase().contains("x-evil"));
        assert!(
            s.to_ascii_lowercase().matches("filename=").count() <= 1,
            "multiple filename= in {s:?} from {raw:?}"
        );
    }

    assert_eq!(
        content_disposition_attachment("..")
            .to_str()
            .expect("valid HeaderValue"),
        "attachment; filename=\"download.bin\""
    );
    assert_eq!(
        content_disposition_attachment("")
            .to_str()
            .expect("valid HeaderValue"),
        "attachment; filename=\"download.bin\""
    );
    let cjk = content_disposition_attachment("测试视频.mp4");
    assert!(
        cjk.to_str()
            .expect("valid HeaderValue")
            .contains("filename*=UTF-8''")
    );

    assert_eq!(
        sanitize_content_type("text/plain\r\nX-Evil: 1")
            .to_str()
            .expect("valid HeaderValue"),
        "text/plain"
    );
    assert_eq!(
        sanitize_content_type("\r\nX-Evil: 1")
            .to_str()
            .expect("valid HeaderValue"),
        "application/octet-stream"
    );
    assert_eq!(
        sanitize_content_type("not-a-mime")
            .to_str()
            .expect("valid HeaderValue"),
        "application/octet-stream"
    );

    assert_eq!(
        escape_html(r#"<script>"alert"&'1'</script>"#),
        "&lt;script&gt;&quot;alert&quot;&amp;&#x27;1&#x27;&lt;/script&gt;"
    );
}

#[tokio::test]
async fn server_chunk_cache_evicts_lru_and_never_collides_keys() {
    let cache = ServerChunkCache::new(1024);
    let a = Bytes::from(vec![0x11u8; 512]);
    let b = Bytes::from(vec![0x22u8; 512]);
    let c = Bytes::from(vec![0x33u8; 512]);

    // (200, 111) vs (2001, 11) must not collide!
    cache.insert(200, 111, 0, a.clone()).await;
    cache.insert(2001, 11, 0, b.clone()).await;
    assert_eq!(cache.total_bytes().await, 1024);
    assert_eq!(cache.get(200, 111, 0).await.as_ref(), Some(&a));
    assert_eq!(cache.get(2001, 11, 0).await.as_ref(), Some(&b));

    // Touch (200, 111, 0) so (2001, 11, 0) is LRU and gets evicted on next insert.
    let _ = cache.get(200, 111, 0).await;
    cache.insert(3000, 1, 0, c.clone()).await;
    assert!(cache.total_bytes().await <= 1024);
    assert_eq!(cache.get(200, 111, 0).await.as_ref(), Some(&a));
    assert!(cache.get(2001, 11, 0).await.is_none());
    assert_eq!(cache.get(3000, 1, 0).await.as_ref(), Some(&c));
}

#[test]
fn config_timeouts_reject_zero_durations() {
    let mut cfg = ServeConfig::default();
    cfg.timeouts.header_read_timeout = Duration::ZERO;
    assert!(matches!(cfg.validate(), Err(ServeError::InvalidConfig(_))));
}

#[test]
fn route_parser_enforces_canonical_integer_segments() {
    assert_eq!(parse_media_route("/2001/11"), Some((2001, 11)));
    assert_eq!(parse_media_route("/-1002001/11"), Some((-1002001, 11)));
    assert_eq!(parse_media_route("/0/1"), Some((0, 1)));

    for bad in [
        "/002001/11",
        "/2001/0011",
        "/002001/0011",
        "/-0/11",
        "/-002001/11",
        "/00/11",
        "/+2001/11",
        "/2001/+11",
        "/2001/0",
        "/2001/-1",
        "/../2001/11",
        "/2001/11/extra",
        "/2001/11/",
        "//2001/11",
        "/2001//11",
    ] {
        assert_eq!(
            parse_media_route(bad),
            None,
            "expected None for non-canonical route {bad:?}"
        );
    }
}

#[test]
fn headers_strip_unicode_bidi_controls() {
    let bidi_ascii = "bidi_\u{202E}gpj.exe";
    assert_eq!(sanitize_disposition_filename(bidi_ascii), "bidi_gpj.exe");
    let cd_ascii = content_disposition_attachment(bidi_ascii);
    let cd_ascii_str = cd_ascii.to_str().expect("valid HeaderValue");
    assert_eq!(cd_ascii_str, "attachment; filename=\"bidi_gpj.exe\"");
    assert!(!cd_ascii_str.contains("%E2%80%AE"));

    let bidi_utf8 = "测试\u{200E}\u{200F}\u{202A}\u{202E}\u{2066}\u{2069}视频.mp4";
    assert_eq!(sanitize_disposition_filename(bidi_utf8), "测试视频.mp4");
    let cd_utf8 = content_disposition_attachment(bidi_utf8);
    let cd_utf8_str = cd_utf8.to_str().expect("valid HeaderValue");
    for encoded_bidi in [
        "%E2%80%8E",
        "%E2%80%8F",
        "%E2%80%AA",
        "%E2%80%AE",
        "%E2%81%A6",
        "%E2%81%A9",
    ] {
        assert!(
            !cd_utf8_str.contains(encoded_bidi),
            "bidi control leaked as {encoded_bidi} in {cd_utf8_str:?}"
        );
    }

    assert_eq!(
        sanitize_disposition_filename("\u{202E}\u{2066}"),
        "download.bin"
    );
    assert_eq!(escape_html("a\u{202E}<b>\u{2066}c"), "a&lt;b&gt;c");
}

proptest! {
    #[test]
    fn prop_parse_range_header_never_panics_and_preserves_bounds(
        total_size in 0u64..10_000_000,
        range_hdr in prop_oneof![
            Just(None),
            ".*".prop_map(Some),
            (0u64..12_000_000, 0u64..12_000_000).prop_map(|(a, b)| Some(format!("bytes={a}-{b}"))),
            (0u64..12_000_000).prop_map(|a| Some(format!("bytes={a}-"))),
            (0u64..12_000_000).prop_map(|s| Some(format!("bytes=-{s}"))),
            (0u64..1000, 0u64..1000, 1000u64..2000).prop_map(|(a, b, c)| Some(format!("bytes={a}-{b}, {c}-"))),
        ],
    ) {
        let out = parse_range_header(range_hdr.as_deref(), total_size, 16);
        match out {
            RangeOutcome::Full { total_size: t } | RangeOutcome::Unsatisfiable { total_size: t } => {
                prop_assert_eq!(t, total_size);
            }
            RangeOutcome::Single { range, total_size: t } => {
                prop_assert_eq!(t, total_size);
                prop_assert!(total_size > 0);
                prop_assert!(range.start <= range.end_inclusive);
                prop_assert!(range.end_inclusive < total_size);
                prop_assert!(!range.is_empty());
            }
            RangeOutcome::Multiple { ranges, total_size: t } => {
                prop_assert_eq!(t, total_size);
                prop_assert!(total_size > 0);
                prop_assert!(ranges.len() >= 2 && ranges.len() <= 16);
                for r in ranges {
                    prop_assert!(r.start <= r.end_inclusive);
                    prop_assert!(r.end_inclusive < total_size);
                }
            }
        }
    }

    #[test]
    fn prop_content_disposition_and_content_type_are_injection_safe(
        raw_name in ".*",
        raw_mime in ".*",
    ) {
        let cd = content_disposition_attachment(&raw_name);
        let cd_str = cd.to_str().expect("valid HeaderValue");
        prop_assert!(!cd_str.contains('\r'));
        prop_assert!(!cd_str.contains('\n'));
        prop_assert!(!cd_str.contains('\0'));
        prop_assert!(!cd_str.contains("%E2%80%AE"));
        prop_assert!(!cd_str.contains("%E2%80%8E"));
        prop_assert!(!cd_str.contains("%E2%80%8F"));
        prop_assert!(cd_str.to_ascii_lowercase().matches("filename=").count() <= 1);

        let ct = sanitize_content_type(&raw_mime);
        let ct_str = ct.to_str().expect("valid HeaderValue");
        prop_assert!(!ct_str.contains('\r'));
        prop_assert!(!ct_str.contains('\n'));
        prop_assert!(!ct_str.contains('\0'));
        prop_assert!(ct_str.contains('/'));
    }
}
