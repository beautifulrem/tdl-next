use reqwest::Method;
use sha2::{Digest as _, Sha256};
use tdl_engine::ServeAllowlist;
use tdl_serve::start_serve;
use tdl_testkit::{MockChannelSpec, MockTelegramCluster};

use crate::common::{TestServer, checked_response, make_entry, setup_engine, test_serve_config};

async fn two_channels() -> (TestServer, Vec<u8>, Vec<u8>) {
    let cluster = MockTelegramCluster::start().await;
    for (id, hash, title, name) in [
        (200, 200_111, "Chan 200", "chan200"),
        (2001, 2_001_111, "Chan 2001", "chan2001"),
        (9999, 9_999_111, "Forbidden", "forbidden"),
    ] {
        cluster
            .seed_channel(MockChannelSpec::broadcast(id, hash, title, Some(name)))
            .await;
    }
    let data_200 = MockTelegramCluster::deterministic_bytes(32_768, 0x11);
    let data_2001 = MockTelegramCluster::deterministic_bytes(32_768, 0x22);
    let data_sibling = MockTelegramCluster::deterministic_bytes(16_384, 0x33);
    let data_other = MockTelegramCluster::deterministic_bytes(16_384, 0x44);

    let loc_200 = cluster.seed_file(200111, data_200.clone()).await;
    let loc_2001 = cluster.seed_file(20011, data_2001.clone()).await;
    let _loc_sibling = cluster.seed_file(200112, data_sibling).await;
    let _loc_other = cluster.seed_file(999911, data_other).await;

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

    let server = TestServer::start(cluster, allowlist, test_serve_config()).await;
    (server, data_200, data_2001)
}

#[tokio::test]
async fn serve_index_and_methods_follow_the_configured_allowlist() {
    let (server, _, _) = two_channels().await;
    let handle = &server.handle;
    let cluster = &server.cluster;
    assert!(handle.local_addr().ip().is_loopback());
    let base = handle.base_url();
    assert!(base.starts_with("http://127.0.0.1:"));
    assert!(!base.contains("0.0.0.0"));
    let token = handle.token().as_str().to_string();
    assert!(token.len() >= 16);

    let client = &server.client;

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
    let idx = checked_response(server.request(Method::GET, "/"), 200).await;
    let idx_body = idx.text().await.expect("text");
    assert!(idx_body.contains("200/111"));
    assert!(idx_body.contains("2001/11"));
    assert!(!idx_body.contains("<script>"));
    assert!(idx_body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));

    let head_idx = checked_response(server.request(Method::HEAD, "/"), 200).await;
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

    server.shutdown().await;
}

#[tokio::test]
async fn cache_distinguishes_channel_message_pairs_and_head_describes_the_file() {
    let (server, data_200, data_2001) = two_channels().await;
    let r200 = checked_response(server.request(Method::GET, "/200/111"), 200).await;
    let b200 = r200.bytes().await.expect("b200");
    assert_eq!(Sha256::digest(&b200), Sha256::digest(&data_200));

    let r2001 = checked_response(server.request(Method::GET, "/2001/11"), 200).await;
    let hdrs = r2001.headers();
    assert!(!hdrs.contains_key("x-inject"));
    assert!(!hdrs.contains_key("x-evil"));
    assert_eq!(hdrs["content-type"], "text/plain");
    let cd = hdrs["content-disposition"].to_str().expect("cd");
    assert!(!cd.contains('\r') && !cd.contains('\n'));
    assert!(!cd.to_ascii_lowercase().contains("x-inject"));
    assert!(cd.to_ascii_lowercase().matches("filename=").count() <= 1);
    let b2001 = r2001.bytes().await.expect("b2001");
    assert_eq!(Sha256::digest(&b2001), Sha256::digest(&data_2001));

    let head_2001 = checked_response(server.request(Method::HEAD, "/2001/11"), 200).await;
    assert_eq!(
        head_2001.headers()["content-length"],
        data_2001.len().to_string()
    );
    assert_eq!(head_2001.headers()["accept-ranges"], "bytes");
    assert!(head_2001.bytes().await.expect("empty").is_empty());

    server.shutdown().await;
}

#[tokio::test]
async fn media_preconditions_are_checked_before_ranges_or_reads() {
    let cluster = MockTelegramCluster::start().await;
    let loc = cluster.seed_file(2324, b"payload".to_vec()).await;
    let entry = make_entry(2001, 11, "data.bin", "application/octet-stream", 7, loc);
    let server =
        TestServer::start(cluster, ServeAllowlist::new([entry]), test_serve_config()).await;
    let cluster = &server.cluster;
    let media = |method| server.request(method, "/2001/11");
    let head = checked_response(media(Method::HEAD), 200).await;
    let headers = head.headers();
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
            let r = media(method.clone())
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
    let fail = media(Method::GET)
        .header("If-Match", "\"old\"")
        .header("If-None-Match", "*")
        .header("Range", "bytes=999-")
        .send()
        .await
        .expect("precedence");
    assert_eq!(fail.status(), 412);
    let unchanged = media(Method::GET)
        .header("If-None-Match", "\"old\"")
        .header("If-None-Match", etag)
        .header("Range", "bytes=999-")
        .send()
        .await
        .expect("tag list");
    assert_eq!(unchanged.status(), 304);
    let denied = server
        .client
        .get(format!("{}/2001/11", server.handle.base_url()))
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
        let res = server
            .request(Method::HEAD, "/")
            .header(key, value)
            .send()
            .await
            .expect("conditional index");
        assert_eq!(res.status(), status);
    }
    assert!(cluster.audit_log().await.is_empty());

    let verified = media(Method::GET)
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
    let stale = media(Method::GET)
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
    server.shutdown().await;
}

mod ranges;
