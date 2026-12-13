use sha2::{Digest as _, Sha256};
use tdl_core::AppConfig;
use tdl_engine::ServeAllowlist;
use tdl_serve::start_serve;
use tdl_testkit::{MockChannelSpec, MockTelegramCluster};

use crate::common::{make_entry, setup_engine, test_serve_config};

#[tokio::test]
async fn serve_auth_idor_methods_index_xss_head_and_cache_isolation() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 200,
            access_hash: 200_111,
            title: "Chan 200".into(),
            username: Some("chan200".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 2_001_111,
            title: "Chan 2001".into(),
            username: Some("chan2001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 9999,
            access_hash: 9_999_111,
            title: "Forbidden".into(),
            username: Some("forbidden".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let data_200 = MockTelegramCluster::deterministic_bytes(32_768, 0x11);
    let data_2001 = MockTelegramCluster::deterministic_bytes(32_768, 0x22);
    let data_sibling = MockTelegramCluster::deterministic_bytes(16_384, 0x33);
    let data_other = MockTelegramCluster::deterministic_bytes(16_384, 0x44);

    let loc_200 = cluster.seed_file(200111, data_200.clone()).await;
    let loc_2001 = cluster.seed_file(20011, data_2001.clone()).await;
    let _loc_sibling = cluster.seed_file(200112, data_sibling).await;
    let _loc_other = cluster.seed_file(999911, data_other).await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    // Allow ONLY (200, 111) and (2001, 11); deliberately exclude (2001, 12) and (9999, 11).
    let allowlist = ServeAllowlist::new(vec![
        make_entry(
            200,
            111,
            "p200_<script>alert(1)</script>.bin",
            "application/octet-stream",
            data_200.len() as u64,
            loc_200,
        ),
        make_entry(
            2001,
            11,
            "evil\"; filename=\"pwn.exe\r\nX-Inject: 1",
            "text/plain\r\nX-Evil: 1",
            data_2001.len() as u64,
            loc_2001,
        ),
    ]);

    let handle = start_serve(engine.clone(), allowlist, test_serve_config())
        .await
        .expect("start serve");
    assert!(handle.local_addr().ip().is_loopback());
    let base = handle.base_url();
    assert!(base.starts_with("http://127.0.0.1:"));
    assert!(!base.contains("0.0.0.0"));
    let token = handle.token().as_str().to_string();
    assert!(token.len() >= 16);

    let client = crate::common::http_client();

    // 1. 401 on all paths when unauthenticated, Basic, wrong token, or query ?token=
    for path in ["/", "/2001/11", "/unknown"] {
        let r1 = client
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("req");
        assert_eq!(r1.status(), 401);
        assert!(r1.headers().contains_key("www-authenticate"));
        assert_eq!(r1.headers()["cache-control"], "no-store");

        let r2 = client
            .get(format!("{base}{path}"))
            .header("Authorization", "Bearer wrong-token-0000")
            .send()
            .await
            .expect("req");
        assert_eq!(r2.status(), 401);

        let r3 = client
            .get(format!("{base}{path}"))
            .header("Authorization", "Basic dXNlcjpwYXNz")
            .send()
            .await
            .expect("req");
        assert_eq!(r3.status(), 401);

        let r4 = client
            .get(format!("{base}{path}?token={token}"))
            .send()
            .await
            .expect("req");
        assert_eq!(r4.status(), 401);
    }

    // 2. Method enforcement (405 with Allow: GET, HEAD)
    for method in [
        reqwest::Method::POST,
        reqwest::Method::PUT,
        reqwest::Method::DELETE,
    ] {
        let r = client
            .request(method, format!("{base}/2001/11"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("req");
        assert_eq!(r.status(), 405);
        assert_eq!(r.headers()["allow"], "GET, HEAD");
    }

    // 3. Index `/` renders links and escapes XSS
    let idx = client
        .get(format!("{base}/"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("idx");
    assert_eq!(idx.status(), 200);
    let idx_body = idx.text().await.expect("text");
    assert!(idx_body.contains("200/111"));
    assert!(idx_body.contains("2001/11"));
    assert!(!idx_body.contains("<script>"));
    assert!(idx_body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));

    let head_idx = client
        .head(format!("{base}/"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("head idx");
    assert_eq!(head_idx.status(), 200);
    assert!(head_idx.bytes().await.expect("bytes").is_empty());

    // 4. IDOR & path traversal rejection with ZERO dynamic RPCs
    let before_primary_reqs = cluster.dc1_primary.metrics().await.request_log.len();
    for forbidden in ["/2001/12", "/9999/11"] {
        let r = client
            .get(format!("{base}{forbidden}"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("idor");
        assert_eq!(r.status(), 403, "expected 403 for {forbidden}");
    }
    for malformed in [
        "/../etc/passwd",
        "/2001/abc",
        "/2001/11/extra",
        "/2001/-1",
        "/2001/0",
        "/+2001/11",
        "/002001/11",
        "/2001/0011",
        "/-0/11",
        "/unknown",
    ] {
        let r = client
            .get(format!("{base}{malformed}"))
            .bearer_auth(&token)
            .send()
            .await
            .expect("malformed");
        assert_eq!(r.status(), 404, "expected 404 for {malformed}");
    }
    let after_primary_reqs = cluster.dc1_primary.metrics().await.request_log.len();
    assert_eq!(
        before_primary_reqs, after_primary_reqs,
        "IDOR/malformed routes must issue zero dynamic Telegram RPCs"
    );

    // 5. Cache key isolation (200/111 vs 2001/11) + sanitized headers + HEAD parity
    let r200 = client
        .get(format!("{base}/200/111"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("200/111");
    assert_eq!(r200.status(), 200);
    let b200 = r200.bytes().await.expect("b200");
    assert_eq!(Sha256::digest(&b200), Sha256::digest(&data_200));

    let r2001 = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("2001/11");
    assert_eq!(r2001.status(), 200);
    let hdrs = r2001.headers().clone();
    assert!(!hdrs.contains_key("x-inject"));
    assert!(!hdrs.contains_key("x-evil"));
    assert_eq!(hdrs["content-type"], "text/plain");
    let cd = hdrs["content-disposition"].to_str().expect("cd");
    assert!(!cd.contains('\r') && !cd.contains('\n'));
    assert!(!cd.to_ascii_lowercase().contains("x-inject"));
    assert!(cd.to_ascii_lowercase().matches("filename=").count() <= 1);
    let b2001 = r2001.bytes().await.expect("b2001");
    assert_eq!(Sha256::digest(&b2001), Sha256::digest(&data_2001));

    let head_2001 = client
        .head(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("head 2001");
    assert_eq!(head_2001.status(), 200);
    assert_eq!(
        head_2001.headers()["content-length"],
        data_2001.len().to_string()
    );
    assert_eq!(head_2001.headers()["accept-ranges"], "bytes");
    assert!(head_2001.bytes().await.expect("empty").is_empty());

    handle.shutdown().await.expect("shutdown");
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn media_preconditions_are_checked_before_ranges_or_reads() {
    let cluster = MockTelegramCluster::start().await;
    let loc = cluster.seed_file(2324, b"payload".to_vec()).await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let entry = make_entry(2001, 11, "data.bin", "application/octet-stream", 7, loc);
    let handle = start_serve(
        engine.clone(),
        ServeAllowlist::new([entry]),
        test_serve_config(),
    )
    .await
    .expect("serve");
    let url = format!("{}/2001/11", handle.base_url());
    let token = handle.token().as_str();
    let client = crate::common::http_client();
    let headers = client
        .head(&url)
        .bearer_auth(token)
        .send()
        .await
        .expect("head")
        .headers()
        .clone();
    let etag = headers["etag"].to_str().expect("etag");
    let date = headers["last-modified"].to_str().expect("timestamp");
    let earlier = "Thu, 01 Jan 1970 00:00:00 GMT";
    let weak = format!("W/{etag}");
    let tags = format!("\"other,tag\", W/{etag}");
    cluster.clear_audit_log().await;

    for method in [reqwest::Method::GET, reqwest::Method::HEAD] {
        for (key, value, expected) in [
            ("If-Match", "\"old\"", 412),
            ("If-Match", weak.as_str(), 412),
            ("If-None-Match", etag, 304),
            ("If-None-Match", tags.as_str(), 304),
            ("If-None-Match", "*", 304),
            ("If-Modified-Since", date, 304),
            ("If-Unmodified-Since", earlier, 412),
        ] {
            let r = client
                .request(method.clone(), &url)
                .bearer_auth(token)
                .header(key, value)
                .header("Range", "bytes=1-")
                .send()
                .await
                .expect("conditional request");
            assert_eq!(r.status(), expected, "{method} {key} {value}");
            assert_eq!(r.headers()["etag"], etag);
            assert!(!r.headers().contains_key("content-range"));
            if expected == 304 {
                assert!(!r.headers().contains_key("content-length"));
            }
            assert!(r.bytes().await.expect("no body").is_empty());
        }
    }
    let fail = client
        .get(&url)
        .bearer_auth(token)
        .header("If-Match", "\"old\"")
        .header("If-None-Match", "*")
        .header("Range", "bytes=999-")
        .send()
        .await
        .expect("precedence");
    assert_eq!(fail.status(), 412);
    let unchanged = client
        .get(&url)
        .bearer_auth(token)
        .header("If-None-Match", "\"old\"")
        .header("If-None-Match", etag)
        .header("Range", "bytes=999-")
        .send()
        .await
        .expect("tag list");
    assert_eq!(unchanged.status(), 304);
    let denied = client
        .get(&url)
        .header("If-None-Match", "*")
        .send()
        .await
        .expect("auth");
    assert_eq!(denied.status(), 401);
    for (key, value, status) in [
        ("If-Match", "*", 200),
        ("If-Match", etag, 412),
        ("If-None-Match", "*", 304),
    ] {
        let res = client
            .head(handle.base_url())
            .bearer_auth(token)
            .header(key, value)
            .send()
            .await
            .expect("conditional index");
        assert_eq!(res.status(), status);
    }
    assert!(cluster.audit_log().await.is_empty());

    let verified = client
        .get(&url)
        .bearer_auth(token)
        .header("If-Match", format!("\"old\", {etag}"))
        .header("If-Unmodified-Since", earlier)
        .header("If-None-Match", "\"old\"")
        .header("If-Modified-Since", date)
        .header("Range", "bytes=1-3")
        .send()
        .await
        .expect("matching range");
    assert_eq!(verified.status(), 206);
    assert_eq!(verified.bytes().await.expect("partial").as_ref(), b"ayl");
    let stale = client
        .get(&url)
        .bearer_auth(token)
        .header("If-Match", "*")
        .header("If-Range", "\"old\"")
        .header("If-Modified-Since", "not a date")
        .header("Range", "bytes=98-")
        .header("Range", "bytes=99-")
        .send()
        .await
        .expect("stale If-Range ignores all ranges");
    assert_eq!(stale.status(), 200);
    assert_eq!(stale.bytes().await.expect("full").as_ref(), b"payload");
    handle.shutdown().await.expect("shutdown");
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn serve_rfc9110_ranges_multi_chunk_multipart_if_range_and_zero_byte_file() {
    let cluster = MockTelegramCluster::start().await;
    // 1.5 MiB payload crosses 512 KiB and 1 MiB boundaries (directly proving Go EOF bug is fixed).
    let payload = MockTelegramCluster::deterministic_bytes(1_572_864, 0x5A);
    let loc_big = cluster.seed_file(23001, payload.clone()).await;
    let loc_empty = cluster.seed_file(23002, Vec::new()).await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let allowlist = ServeAllowlist::new(vec![
        make_entry(
            2001,
            11,
            "movie.bin",
            "application/octet-stream",
            payload.len() as u64,
            loc_big,
        ),
        make_entry(
            2001,
            12,
            "empty.bin",
            "application/octet-stream",
            0,
            loc_empty,
        ),
    ]);

    let handle = start_serve(engine.clone(), allowlist, test_serve_config())
        .await
        .expect("start serve");
    let base = handle.base_url();
    let token = handle.token().as_str().to_string();
    let client = crate::common::http_client();

    // 1. Full GET (> 1 MiB)
    let full = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("full");
    assert_eq!(full.status(), 200);
    assert_eq!(full.headers()["accept-ranges"], "bytes");
    let etag = full.headers()["etag"].to_str().expect("etag").to_string();
    assert!(full.headers().contains_key("last-modified"));
    let full_bytes = full.bytes().await.expect("bytes");
    assert_eq!(Sha256::digest(&full_bytes), Sha256::digest(&payload));

    let trailing = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-1,")
        .send()
        .await
        .expect("trailing comma");
    assert_eq!(trailing.status(), 206);
    assert_eq!(
        trailing.bytes().await.expect("range").as_ref(),
        &payload[..2]
    );

    // 2. Single closed-end byte 0-0
    let r0 = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-0")
        .send()
        .await
        .expect("r0");
    assert_eq!(r0.status(), 206);
    assert_eq!(
        r0.headers()["content-range"],
        format!("bytes 0-0/{}", payload.len())
    );
    assert_eq!(r0.bytes().await.expect("b").as_ref(), &payload[0..1]);

    // 3. Closed-end mid-file crossing 512 KiB boundary (Go gotd/contrib failed here with unexpected EOF)
    let r_cross = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=500000-1048575")
        .send()
        .await
        .expect("cross");
    assert_eq!(r_cross.status(), 206);
    assert_eq!(
        r_cross.headers()["content-range"],
        format!("bytes 500000-1048575/{}", payload.len())
    );
    assert_eq!(r_cross.headers()["content-length"], "548576");
    let cross_bytes = r_cross.bytes().await.expect("cross bytes");
    assert_eq!(cross_bytes.as_ref(), &payload[500_000..1_048_576]);

    // 4. Closed-end clamped past EOF
    let start_tail = payload.len() - 100;
    for end in ["99999999", "18446744073709551616"] {
        let r_clamp = client
            .get(format!("{base}/2001/11"))
            .bearer_auth(&token)
            .header("Range", format!("bytes={start_tail}-{end}"))
            .send()
            .await
            .expect("clamp");
        assert_eq!(r_clamp.status(), 206);
        assert_eq!(
            r_clamp.headers()["content-range"],
            format!("bytes {start_tail}-{}/{}", payload.len() - 1, payload.len())
        );
        assert_eq!(
            r_clamp.bytes().await.expect("b").as_ref(),
            &payload[start_tail..]
        );
    }

    // 5. Open-ended and suffix ranges
    let r_open = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", format!("bytes={start_tail}-"))
        .send()
        .await
        .expect("open");
    assert_eq!(r_open.status(), 206);
    assert_eq!(
        r_open.bytes().await.expect("b").as_ref(),
        &payload[start_tail..]
    );

    let r_suf = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=-64")
        .send()
        .await
        .expect("suf");
    assert_eq!(r_suf.status(), 206);
    assert_eq!(
        r_suf.bytes().await.expect("b").as_ref(),
        &payload[payload.len() - 64..]
    );

    // Range applies only to GET. HEAD describes the entire representation.
    for range in [
        "bytes=0-3",
        "bytes=99999999-",
        "bytes=0-3, 10-13",
        "bytes=bad",
    ] {
        let head = client
            .head(format!("{base}/2001/11"))
            .bearer_auth(&token)
            .header("Range", range)
            .send()
            .await
            .expect("head");
        assert_eq!(head.status(), 200, "{range}");
        assert_eq!(head.headers()["content-length"], payload.len().to_string());
        assert_eq!(head.headers()["content-type"], "application/octet-stream");
        assert!(!head.headers().contains_key("content-range"));
        assert!(head.bytes().await.expect("empty").is_empty());
    }

    // Excessive multi-range (> 16 default limit) rejected with 416
    let excessive_spec: String = (0..17)
        .map(|i| format!("{}-{}", i * 10, i * 10 + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let r_excess = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", format!("bytes={excessive_spec}"))
        .send()
        .await
        .expect("excessive");
    assert_eq!(r_excess.status(), 416);

    let r_multi = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-3, 10-13")
        .send()
        .await
        .expect("multi");
    assert_eq!(r_multi.status(), 206);
    let ct = r_multi.headers()["content-type"]
        .to_str()
        .expect("content-type str")
        .to_string();
    assert!(
        ct.starts_with("multipart/byteranges; boundary="),
        "got {ct}"
    );
    let boundary = ct.split("boundary=").nth(1).expect("boundary");
    let multi_len = r_multi.content_length().expect("multipart length");
    let multi_body = r_multi.bytes().await.expect("multi bytes");
    assert_eq!(multi_body.len() as u64, multi_len);
    let expected_multi = [
        format!("--{boundary}\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 0-3/{}\r\n\r\n", payload.len()).as_bytes(),
        &payload[0..4],
        format!("\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 10-13/{}\r\n\r\n", payload.len()).as_bytes(),
        &payload[10..14],
        format!("\r\n--{boundary}--\r\n").as_bytes(),
    ]
    .concat();
    assert_eq!(multi_body.as_ref(), expected_multi.as_slice());

    // 7. Unknown unit -> 200 OK, If-Range match vs mismatch
    let r_unknown_unit = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "items=0-5")
        .send()
        .await
        .expect("unknown unit");
    assert_eq!(r_unknown_unit.status(), 200);
    assert_eq!(
        r_unknown_unit.bytes().await.expect("b").len(),
        payload.len()
    );

    let r_if_match = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-3")
        .header("If-Range", &etag)
        .send()
        .await
        .expect("if-range match");
    assert_eq!(r_if_match.status(), 206);

    let r_if_miss = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-3")
        .header("If-Range", "\"different-etag\"")
        .send()
        .await
        .expect("if-range miss");
    assert_eq!(r_if_miss.status(), 200);

    // 8. 416 unsatisfiable & recovery
    let r_416 = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=99999999-")
        .send()
        .await
        .expect("416");
    assert_eq!(r_416.status(), 416);
    assert_eq!(
        r_416.headers()["content-range"],
        format!("bytes */{}", payload.len())
    );
    let r_recover = client
        .get(format!("{base}/2001/11"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-3")
        .send()
        .await
        .expect("recover");
    assert_eq!(r_recover.status(), 206);
    assert_eq!(r_recover.bytes().await.expect("b").as_ref(), &payload[0..4]);

    // 9. Zero-byte file
    let r_zero_ok = client
        .get(format!("{base}/2001/12"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("zero ok");
    assert_eq!(r_zero_ok.status(), 200);
    assert_eq!(r_zero_ok.headers()["content-length"], "0");
    assert!(r_zero_ok.bytes().await.expect("empty").is_empty());

    let r_zero_416 = client
        .get(format!("{base}/2001/12"))
        .bearer_auth(&token)
        .header("Range", "bytes=0-0")
        .send()
        .await
        .expect("zero 416");
    assert_eq!(r_zero_416.status(), 416);
    assert_eq!(r_zero_416.headers()["content-range"], "bytes */0");

    handle.shutdown().await.expect("shutdown");
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn if_range_invalidates_replaced_media_of_equal_length() {
    let cluster = MockTelegramCluster::start().await;
    let loc_original = cluster.seed_file(23003, b"original".to_vec()).await;
    cluster.seed_file(23004, b"replaced".to_vec()).await;

    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let client = crate::common::http_client();
    // A client may have saved a message date from an earlier server.
    let original = ServeAllowlist::new(vec![make_entry(
        2001,
        11,
        "movie.bin",
        "application/octet-stream",
        8,
        loc_original,
    )]);

    // First server: capture validators of the original equal-length payload.
    let first = start_serve(engine.clone(), original, test_serve_config())
        .await
        .expect("serve original");
    let head = client
        .head(format!("{}/2001/11", first.base_url()))
        .bearer_auth(first.token().as_str())
        .send()
        .await
        .expect("head");
    assert_eq!(head.status(), 200);
    let old_etag = head.headers()["etag"].to_str().expect("etag").to_string();
    let old_last_modified = head.headers()["last-modified"]
        .to_str()
        .expect("last-modified")
        .to_string();
    first.shutdown().await.expect("shutdown first");

    // Same message identity with replaced payload must produce a different ETag, and neither
    // old validator may satisfy If-Range (the date survives Telegram media edits).
    cluster.seed_default_e2e().await;
    cluster
        .seed_message_rich(
            tdl_testkit::MockMessageSpec {
                id: 11,
                peer_id: 2001,
                grouped_id: None,
                text: String::new(),
                file_id: 23004,
                file_name: "movie.bin".into(),
                dc_id: 1,
            },
            tdl_testkit::MockMessageExtras {
                date: Some(1_700_000_000),
                ..Default::default()
            },
        )
        .await;
    let replacement = engine
        .prepare_serve_session(
            &["https://t.me/c/2001/11".into()],
            false,
            &engine.cancel_token(),
        )
        .await
        .expect("prepare replacement");
    let second = tdl_serve::start_serve_session(engine.clone(), replacement, test_serve_config())
        .await
        .expect("serve replaced");
    let base2 = second.base_url();
    let token2 = second.token().as_str().to_string();
    for (name, validator) in [
        ("etag", old_etag.as_str()),
        ("last-modified", old_last_modified.as_str()),
    ] {
        let r = client
            .get(format!("{base2}/2001/11"))
            .bearer_auth(&token2)
            .header("Range", "bytes=2-")
            .header("If-Range", validator)
            .send()
            .await
            .expect("if-range");
        assert_eq!(r.status(), 200, "stale {name} must not satisfy If-Range");
        assert_eq!(r.bytes().await.expect("body").as_ref(), b"replaced");
    }
    let fresh = client
        .get(format!("{base2}/2001/11"))
        .bearer_auth(&token2)
        .header("If-Modified-Since", old_last_modified)
        .send()
        .await
        .expect("fresh");
    assert_eq!(fresh.status(), 200);
    assert_ne!(fresh.headers()["etag"], old_etag.as_str());
    assert!(!fresh.headers().contains_key("last-modified"));
    assert_eq!(fresh.bytes().await.expect("body").as_ref(), b"replaced");

    second.shutdown().await.expect("shutdown second");
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}
