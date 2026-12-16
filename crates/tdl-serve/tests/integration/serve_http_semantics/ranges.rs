use super::*;

async fn range_server() -> (TestServer, Vec<u8>) {
    let cluster = MockTelegramCluster::start().await;
    // Cross both the 512 KiB block and 1 MiB alignment boundaries.
    let payload = MockTelegramCluster::deterministic_bytes(1_572_864, 0x5A);
    let loc_big = cluster.seed_file(23001, payload.clone()).await;
    let loc_empty = cluster.seed_file(23002, Vec::new()).await;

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

    let server = TestServer::start(cluster, allowlist, test_serve_config()).await;
    (server, payload)
}

#[tokio::test]
async fn full_and_single_ranges_return_the_requested_bytes_across_blocks() {
    let (server, payload) = range_server().await;
    let get = || server.request(Method::GET, "/2001/11");
    let full = checked_response(get(), 200).await;
    assert_eq!(full.headers()["accept-ranges"], "bytes");
    let etag = full.headers()["etag"].to_str().expect("etag").to_string();
    assert!(full.headers().contains_key("last-modified"));
    let full_bytes = full.bytes().await.expect("bytes");
    assert_eq!(Sha256::digest(&full_bytes), Sha256::digest(&payload));

    let len = payload.len();
    let tail = len - 100;
    // Include a trailing comma, a single byte, a chunk boundary, past-EOF
    // ends (including > u64::MAX), an open end, and a suffix range.
    for (range, expected) in [
        ("0-1,".to_owned(), 0..2),
        ("0-0".to_owned(), 0..1),
        ("500000-1048575".to_owned(), 500_000..1_048_576),
        (format!("{tail}-99999999"), tail..len),
        (format!("{tail}-18446744073709551616"), tail..len),
        (format!("{tail}-"), tail..len),
        ("-64".to_owned(), len - 64..len),
    ] {
        let response = checked_response(get().header("Range", format!("bytes={range}")), 206).await;
        assert_eq!(
            response.headers()["content-range"],
            format!("bytes {}-{}/{len}", expected.start, expected.end - 1),
            "{range}"
        );
        assert_eq!(
            response.content_length(),
            Some(expected.len() as u64),
            "{range}"
        );
        assert_eq!(
            response.bytes().await.expect("body").as_ref(),
            &payload[expected],
            "{range}"
        );
    }

    for (tag, status, expected) in [
        (etag.as_str(), 206, &payload[..4]),
        ("\"different-etag\"", 200, payload.as_slice()),
    ] {
        let request = get().header("Range", "bytes=0-3").header("If-Range", tag);
        let reply = checked_response(request, status).await;
        assert_eq!(
            reply.bytes().await.expect("body").as_ref(),
            expected,
            "{tag}"
        );
    }
    server.shutdown().await;
}

#[tokio::test]
async fn head_ignores_ranges_and_unknown_units_return_the_full_file() {
    let (server, payload) = range_server().await;
    for range in [
        "bytes=0-3",
        "bytes=99999999-",
        "bytes=0-3, 10-13",
        "bytes=bad",
    ] {
        let request = server
            .request(Method::HEAD, "/2001/11")
            .header("Range", range);
        let head = checked_response(request, 200).await;
        assert_eq!(head.headers()["content-length"], payload.len().to_string());
        assert_eq!(head.headers()["content-type"], "application/octet-stream");
        assert!(!head.headers().contains_key("content-range"));
        assert!(head.bytes().await.expect("empty").is_empty());
    }

    let request = server
        .request(Method::GET, "/2001/11")
        .header("Range", "items=0-5");
    let reply = checked_response(request, 200).await;
    assert_eq!(reply.bytes().await.expect("full file").as_ref(), payload);
    server.shutdown().await;
}

#[tokio::test]
async fn multipart_response_has_exact_framing_and_enforces_the_range_limit() {
    let (server, payload) = range_server().await;
    let get = || server.request(Method::GET, "/2001/11");
    // The default limit is 16 ranges.
    let excessive_spec: String = (0..17)
        .map(|i| format!("{}-{}", i * 10, i * 10 + 1))
        .collect::<Vec<_>>()
        .join(", ");
    checked_response(
        get().header("Range", format!("bytes={excessive_spec}")),
        416,
    )
    .await;

    let r_multi = checked_response(get().header("Range", "bytes=0-3, 10-13"), 206).await;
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

    server.shutdown().await;
}

#[tokio::test]
async fn unsatisfiable_ranges_preserve_the_next_read_and_report_empty_files() {
    let (server, payload) = range_server().await;
    let get = |path| server.request(Method::GET, path);
    for (path, range, size) in [
        ("/2001/11", "bytes=99999999-", payload.len()),
        ("/2001/12", "bytes=0-0", 0),
    ] {
        let err = checked_response(get(path).header("Range", range), 416).await;
        assert_eq!(err.headers()["content-range"], format!("bytes */{size}"));
    }
    let valid = checked_response(get("/2001/11").header("Range", "bytes=0-3"), 206).await;
    assert_eq!(valid.bytes().await.expect("range").as_ref(), &payload[..4]);

    let empty = checked_response(get("/2001/12"), 200).await;
    assert_eq!(empty.headers()["content-length"], "0");
    assert!(empty.bytes().await.expect("empty").is_empty());
    server.shutdown().await;
}

async fn media_head(
    engine: &tdl_engine::EngineHandle,
    client: &reqwest::Client,
    location: tdl_protocol::FileLocation,
) -> reqwest::header::HeaderMap {
    let entry = make_entry(
        2001,
        11,
        "movie.bin",
        "application/octet-stream",
        8,
        location,
    );
    let server = start_serve(
        engine.clone(),
        ServeAllowlist::new([entry]),
        test_serve_config(),
    )
    .await
    .expect("start");
    let request = client
        .head(format!("{}/2001/11", server.base_url()))
        .bearer_auth(server.token().as_str());
    let headers = checked_response(request, 200).await.headers().clone();
    server.shutdown().await.expect("shutdown");
    headers
}

#[tokio::test]
async fn photo_etag_tracks_the_rendition_but_ignores_routing_and_reference_changes() {
    use tdl_protocol::{FileLocation, PeerIdKind, PeerRefData};

    let cluster = MockTelegramCluster::start().await;
    let (_tmp, engine, backend) = setup_engine(&cluster).await;
    let client = crate::common::http_client();
    let etag = async |loc| media_head(&engine, &client, loc).await["etag"].clone();
    let photo = |size: &str| FileLocation::Photo {
        dc_id: 1,
        id: 8,
        access_hash: 1,
        file_reference: vec![1],
        thumb_size: size.into(),
    };
    let original = etag(photo("x")).await;
    assert_eq!(
        original,
        etag(photo("x").with_dc_id(2).with_file_reference(vec![2])).await
    );
    assert_ne!(original, etag(photo("y")).await);

    let avatar = |kind, big| FileLocation::PeerPhoto {
        dc_id: 1,
        peer: PeerRefData {
            kind,
            id: 10,
            access_hash: None,
        },
        photo_id: 8,
        big,
    };
    let mut tags = std::collections::HashSet::from([original]);
    for kind in [PeerIdKind::User, PeerIdKind::Chat, PeerIdKind::Channel] {
        for big in [false, true] {
            assert!(tags.insert(etag(avatar(kind, big)).await));
        }
    }
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn if_range_invalidates_replaced_media_of_equal_length() {
    let cluster = MockTelegramCluster::start().await;
    let loc_original = cluster.seed_file(23003, b"original".to_vec()).await;
    cluster.seed_file(23004, b"replaced".to_vec()).await;
    let (_tmp, engine, backend) = setup_engine(&cluster).await;
    let client = crate::common::http_client();
    // A client may have saved a message date from an earlier server.
    let headers = media_head(&engine, &client, loc_original).await;
    let old_etag = headers["etag"].to_str().expect("etag");
    let old_last_modified = headers["last-modified"].to_str().expect("last-modified");

    // Same message identity with replaced payload must produce a different ETag, and neither
    // old validator may satisfy If-Range (the date survives Telegram media edits).
    cluster.seed_default_e2e().await;
    cluster
        .seed_message_rich(
            tdl_testkit::MockMessageSpec::new(2001, 11, String::new())
                .with_file(23004, "movie.bin"),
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
    for (name, validator) in [("etag", old_etag), ("last-modified", old_last_modified)] {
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
    assert_ne!(fresh.headers()["etag"], old_etag);
    assert!(!fresh.headers().contains_key("last-modified"));
    assert_eq!(fresh.bytes().await.expect("body").as_ref(), b"replaced");

    second.shutdown().await.expect("shutdown second");
    engine.shutdown().await.expect("engine shutdown");
    backend.shutdown().await;
}
