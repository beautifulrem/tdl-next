use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::http_connect::http_connect_handshake;
use super::tls::build_tls_connector;
use super::*;

#[test]
fn proxy_endpoints_keep_the_transport_and_bracket_ipv6_once() {
    let direct = ProxyConfig::Direct;
    assert_eq!(direct.scheme(), "direct");
    assert_eq!(direct.host_port(), None);
    assert_eq!(
        format_authority("proxy.example", 8080),
        "proxy.example:8080"
    );
    assert_eq!(format_authority("[::1]", 8080), "[::1]:8080");
    for scheme in ["socks5", "socks5h", "http", "https"] {
        let url = format!("{scheme}://user:pass@[::1]:8080");
        let proxy = ProxyConfig::from_url(&url).expect("proxy");
        assert_eq!(proxy.scheme(), scheme);
        let (host, port) = proxy.host_port().expect("configured proxy");
        assert_eq!(format_authority(host, port), "[::1]:8080");
    }
}

#[test]
fn parses_proxy_urls_with_strict_tls_default() {
    assert_eq!(
        ProxyConfig::from_url("").expect("empty"),
        ProxyConfig::Direct
    );
    assert_eq!(
        ProxyConfig::from_url("socks5://user:pass@127.0.0.1:9050").expect("socks5"),
        ProxyConfig::Socks5 {
            host: "127.0.0.1".into(),
            port: 9050,
            username: Some("user".into()),
            password: Some("pass".into()),
            remote_dns: false,
        }
    );
    assert_eq!(
        ProxyConfig::from_url("https://proxy.example:8443").expect("https"),
        ProxyConfig::HttpConnect {
            host: "proxy.example".into(),
            port: 8443,
            username: None,
            password: None,
            tls: true,
            tls_verify: true,
            custom_ca_pem: None,
        }
    );
    assert!(ProxyConfig::from_url("ftp://127.0.0.1:21").is_err());
    for zero_port in [
        "http://127.0.0.1:0",
        "https://127.0.0.1:0",
        "socks5://127.0.0.1:0",
        "socks5h://127.0.0.1:0",
    ] {
        let err = ProxyConfig::from_url(zero_port).expect_err("port 0 must be rejected");
        assert!(
            matches!(err, ProtocolError::ProxyError(msg) if msg.contains("1..=65535")),
            "unexpected error for {zero_port}"
        );
    }

    // Percent-encoded special characters in username & password must be decoded.
    assert_eq!(
        ProxyConfig::from_url("socks5://user%40corp:p%3Ass%23word%251@127.0.0.1:1080")
            .expect("percent-encoded"),
        ProxyConfig::Socks5 {
            host: "127.0.0.1".into(),
            port: 1080,
            username: Some("user@corp".into()),
            password: Some("p:ss#word%1".into()),
            remote_dns: false,
        }
    );
    // Username without `:password` preserves username and None password.
    assert_eq!(
        ProxyConfig::from_url("socks5h://token_only@127.0.0.1:1080").expect("user only"),
        ProxyConfig::Socks5 {
            host: "127.0.0.1".into(),
            port: 1080,
            username: Some("token_only".into()),
            password: None,
            remote_dns: true,
        }
    );
}

#[test]
fn parses_http_proxy_explicit_port_80_and_portless_default_8080() {
    let cases = [
        ("http://proxy.example", "proxy.example", 8080, None, None),
        ("http://proxy.example/", "proxy.example", 8080, None, None),
        ("http://proxy.example:", "proxy.example", 8080, None, None),
        ("http://proxy.example:80", "proxy.example", 80, None, None),
        ("HTTP://proxy.example:80/", "proxy.example", 80, None, None),
        (
            "http://user:80@proxy.example",
            "proxy.example",
            8080,
            Some("user"),
            Some("80"),
        ),
        (
            "http://user:pass@proxy.example:80",
            "proxy.example",
            80,
            Some("user"),
            Some("pass"),
        ),
        ("http://[::1]", "::1", 8080, None, None),
        ("http://[::1]:80", "::1", 80, None, None),
        ("http://[::1]:80/path", "::1", 80, None, None),
    ];
    for (url, expected_host, expected_port, expected_user, expected_pass) in cases {
        assert_eq!(
            ProxyConfig::from_url(url).unwrap_or_else(|e| panic!("{url}: {e}")),
            ProxyConfig::HttpConnect {
                host: expected_host.into(),
                port: expected_port,
                username: expected_user.map(str::to_string),
                password: expected_pass.map(str::to_string),
                tls: false,
                tls_verify: true,
                custom_ca_pem: None,
            },
            "url={url}"
        );
    }
}

#[tokio::test]
async fn refuses_disabled_tls_verification() {
    let bad = ProxyConfig::HttpConnect {
        host: "127.0.0.1".into(),
        port: 8443,
        username: None,
        password: None,
        tls: true,
        tls_verify: false,
        custom_ca_pem: None,
    };
    assert!(build_tls_connector(&bad).await.is_err());
}

#[test]
fn debug_redacts_proxy_passwords() {
    let socks =
        ProxyConfig::from_url("socks5://alice:supersecret99@127.0.0.1:1080").expect("socks5");
    let dbg_socks = format!("{socks:?}");
    assert!(dbg_socks.contains("[REDACTED]"));
    assert!(!dbg_socks.contains("supersecret99"));

    let http = ProxyConfig::from_url("https://bob:hunter2secret@proxy.example:443").expect("https");
    let dbg_http = format!("{http:?}");
    assert!(dbg_http.contains("[REDACTED]"));
    assert!(!dbg_http.contains("hunter2secret"));
}

#[test]
fn rejects_empty_host_proxy_urls() {
    for bad in [
        "socks5://",
        "socks5:///foo",
        "socks5h://",
        "socks5h://:1080",
        "http:///proxy.example:80",
        "http:/proxy.example:80",
        "http:proxy.example:80",
        "http://\\proxy.example:80",
        "http://proxy.example:\t80",
        "https:///proxy.example:443",
        "http://proxy.example:8\n0",
        "http:/proxy.example:8080?x=://y",
        "http:proxy.example:8080?x=://y",
        "http:/proxy.example:80?x=://y",
        "https:/proxy.example:443/a://b",
        "https:proxy.example:443#://y",
    ] {
        assert!(
            ProxyConfig::from_url(bad).is_err(),
            "expected malformed proxy URL '{bad}' to be rejected"
        );
    }
}

#[tokio::test]
async fn debug_redacts_loopback_bridge_password_and_connect_preserves_early_payload() {
    let bridge = LoopbackSocksBridge::start_with_timeout(
        ProxyConfig::from_url("socks5://127.0.0.1:1080").expect("url"),
        None,
    )
    .await
    .expect("bridge start");
    let bridge_dbg = format!("{bridge:?}");
    assert!(bridge_dbg.contains("[REDACTED]"));
    assert!(!bridge_dbg.contains(bridge.password.as_str()));

    let (mut client, mut server) = tokio::io::duplex(1024);
    let srv = tokio::spawn(async move {
        let mut req_buf = [0u8; 256];
        let _ = server.read(&mut req_buf).await.expect("read req");
        server
            .write_all(b"HTTP/1.1 200 Connection established\r\nProxy-Agent: mock\r\n\r\nEARLY_PAYLOAD_BYTES")
            .await
            .expect("write resp+payload");
    });

    http_connect_handshake(&mut client, "149.154.167.50:443", None, None)
        .await
        .expect("connect handshake");
    let mut tail = [0u8; 19];
    client
        .read_exact(&mut tail)
        .await
        .expect("read early payload");
    assert_eq!(&tail, b"EARLY_PAYLOAD_BYTES");
    srv.await.expect("server task");
}

#[tokio::test]
async fn http_connect_rejects_non_http1_status_line() {
    for bad_line in ["NOTHTTP 200 OK\r\n\r\n", "HTTP/2 200 OK\r\n\r\n"] {
        let (mut client, mut server) = tokio::io::duplex(256);
        let srv = tokio::spawn(async move {
            let mut req_buf = [0u8; 256];
            let _ = server.read(&mut req_buf).await;
            let _ = server.write_all(bad_line.as_bytes()).await;
        });
        let err = http_connect_handshake(&mut client, "149.154.167.50:443", None, None)
            .await
            .expect_err("non-HTTP/1.x status line must fail");
        assert!(
            matches!(err, ProtocolError::ProxyError(ref msg) if msg.contains("malformed HTTP CONNECT status line")),
            "unexpected error for {bad_line:?}: {err:?}"
        );
        srv.await.expect("server task");
    }
}

#[tokio::test]
async fn proxy_bridge_tarpit_respects_reconnect_timeout_for_http_and_socks5() {
    use std::time::Instant;
    use tokio::sync::Mutex;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tarpit");
    let tarpit_addr = listener.local_addr().expect("tarpit addr");
    let held = Arc::new(Mutex::new(Vec::new()));
    let held_clone = Arc::clone(&held);
    let tarpit_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            held_clone.lock().await.push(stream);
        }
    });

    for proxy in [
        ProxyConfig::HttpConnect {
            host: tarpit_addr.ip().to_string(),
            port: tarpit_addr.port(),
            username: None,
            password: None,
            tls: false,
            tls_verify: true,
            custom_ca_pem: None,
        },
        ProxyConfig::Socks5 {
            host: tarpit_addr.ip().to_string(),
            port: tarpit_addr.port(),
            username: None,
            password: None,
            remote_dns: false,
        },
    ] {
        let bridge = LoopbackSocksBridge::start_with_timeout(
            proxy.clone(),
            Some(Duration::from_millis(300)),
        )
        .await
        .expect("start bridge");
        let bridge_url = bridge.socks5_url();
        let parsed = Url::parse(&bridge_url).expect("parse socks5 url");
        let bridge_addr = format!(
            "{}:{}",
            parsed.host_str().expect("host"),
            parsed.port().expect("port")
        );
        let user = parsed.username().to_string();
        let pass = parsed.password().unwrap_or_default().to_string();

        let started = Instant::now();
        let res = async {
            let mut tcp = tokio::net::TcpStream::connect(bridge_addr.as_str())
                .await
                .map_err(|e| ProtocolError::ProxyError(e.to_string()))?;
            super::socks::socks5_client_handshake(
                &mut tcp,
                "127.0.0.1:443",
                Some(&user),
                Some(&pass),
            )
            .await
        }
        .await;
        let elapsed = started.elapsed();

        assert!(res.is_err(), "expected proxy tarpit failure for {proxy:?}");
        assert!(
            elapsed < Duration::from_secs(3),
            "proxy tarpit took {elapsed:?} for {proxy:?}"
        );
        drop(bridge);
    }

    tarpit_task.abort();
}

#[test]
fn rejects_oversized_socks5_credentials() {
    let over = "a".repeat(256);
    for bad in [
        format!("socks5://{over}:pw@127.0.0.1:1080"),
        format!("socks5h://{over}@127.0.0.1:1080"),
        format!("socks5://user:{over}@127.0.0.1:1080"),
        format!("socks5://:{over}@127.0.0.1:1080"),
    ] {
        let err = ProxyConfig::from_url(&bad).expect_err("credentials >255 bytes must fail");
        assert!(
            matches!(err, ProtocolError::ProxyError(msg) if msg.contains("255")),
            "unexpected error for len={}: {bad}",
            bad.len()
        );
    }
    let exact = "b".repeat(255);
    assert!(ProxyConfig::from_url(&format!("socks5h://{exact}:{exact}@127.0.0.1:1080")).is_ok());
}

#[tokio::test]
async fn loopback_bridge_dials_upstream_socks5_with_single_sided_credentials() {
    for (url_fmt, exp_user, exp_pass) in [
        ("socks5h://token_only@127.0.0.1:", "token_only", ""),
        ("socks5://user:@127.0.0.1:", "user", ""),
        ("socks5://:secret_only@127.0.0.1:", "", "secret_only"),
    ] {
        let upstream = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let upstream_addr = upstream.local_addr().expect("addr");
        let exp_u = exp_user.to_string();
        let exp_p = exp_pass.to_string();
        let srv = tokio::spawn(async move {
            let (mut s, _) = upstream.accept().await.expect("accept");
            let mut hdr = [0u8; 2];
            s.read_exact(&mut hdr).await.expect("hdr");
            assert_eq!(hdr[0], 0x05);
            let mut methods = vec![0u8; hdr[1] as usize];
            s.read_exact(&mut methods).await.expect("methods");
            assert!(methods.contains(&0x02));
            s.write_all(&[0x05, 0x02]).await.expect("select 0x02");

            let mut ah = [0u8; 2];
            s.read_exact(&mut ah).await.expect("auth hdr");
            assert_eq!(ah[0], 0x01);
            let mut u = vec![0u8; ah[1] as usize];
            s.read_exact(&mut u).await.expect("user");
            let plen = s.read_u8().await.expect("plen");
            let mut p = vec![0u8; plen as usize];
            s.read_exact(&mut p).await.expect("pass");
            assert_eq!(u, exp_u.as_bytes());
            assert_eq!(p, exp_p.as_bytes());
            s.write_all(&[0x01, 0x00]).await.expect("auth ok");

            let mut req = [0u8; 4];
            s.read_exact(&mut req).await.expect("req");
            assert_eq!(&req[..3], &[0x05, 0x01, 0x00]);
            assert_eq!(req[3], 0x01);
            let mut target = [0u8; 6];
            s.read_exact(&mut target).await.expect("target");
            s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x01, 0xbb])
                .await
                .expect("connect ok");
            s.write_all(b"OK_TUNNEL").await.expect("payload");
        });

        let cfg = ProxyConfig::from_url(&format!("{url_fmt}{}", upstream_addr.port()))
            .expect("parse proxy url");
        let bridge = LoopbackSocksBridge::start_with_timeout(cfg, Some(Duration::from_secs(5)))
            .await
            .expect("bridge");
        let parsed = Url::parse(&bridge.socks5_url()).expect("bridge url");
        let mut client = tokio::net::TcpStream::connect(format!(
            "{}:{}",
            parsed.host_str().expect("host"),
            parsed.port().expect("port")
        ))
        .await
        .expect("connect bridge");
        super::socks::socks5_client_handshake(
            &mut client,
            "127.0.0.1:443",
            Some(parsed.username()),
            parsed.password(),
        )
        .await
        .expect("socks5 handshake through bridge");

        let mut buf = [0u8; 9];
        client.read_exact(&mut buf).await.expect("read tunnel");
        assert_eq!(&buf, b"OK_TUNNEL");
        srv.await.expect("upstream task");
    }
}

#[test]
fn socks5_connect_request_encodes_valid_targets_and_rejects_malformed() {
    use super::socks::encode_socks5_connect_request;

    // Valid IPv4, IPv6, IPv4-mapped IPv6, and domain names.
    assert_eq!(
        encode_socks5_connect_request("127.0.0.1:443").expect("v4"),
        vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, 0x01, 0xbb]
    );
    let v6 = encode_socks5_connect_request("[2001:db8::1]:443").expect("v6");
    assert_eq!(&v6[..4], &[0x05, 0x01, 0x00, 0x04]);
    assert_eq!(v6.len(), 4 + 16 + 2);
    let mapped = encode_socks5_connect_request("[::ffff:198.51.100.1]:443").expect("mapped");
    assert_eq!(
        mapped,
        vec![0x05, 0x01, 0x00, 0x01, 198, 51, 100, 1, 0x01, 0xbb]
    );
    let dom = encode_socks5_connect_request("venus.web.telegram.org:443").expect("domain");
    assert_eq!(&dom[..5], &[0x05, 0x01, 0x00, 0x03, 22]);

    // Malformed / scoped / unbracketed IPv6 / signed port / invalid chars must fail closed.
    let over_dom = format!("{}:443", "a".repeat(256));
    for bad in [
        "[fe80::1%eth0]:443",
        "[fe80::1%2]:443",
        "[127.0.0.1]:443",
        "[example.com]:443",
        "[::1::2]:443",
        "::1:443",
        "foo:bar:443",
        "127.0.0.1:+443",
        "example.com:+443",
        "bad host:443",
        "bad\thost:443",
        "bad\r\nhost:443",
        ":443",
        "example.com:",
        over_dom.as_str(),
    ] {
        assert!(
            encode_socks5_connect_request(bad).is_err(),
            "expected error for malformed target {bad:?}"
        );
    }
}

#[tokio::test]
async fn loopback_bridge_start_validates_programmatic_proxy_config() {
    for bad in [
        ProxyConfig::Socks5 {
            host: String::new(),
            port: 1080,
            username: None,
            password: None,
            remote_dns: true,
        },
        ProxyConfig::Socks5 {
            host: "127.0.0.1".to_string(),
            port: 0,
            username: None,
            password: None,
            remote_dns: true,
        },
        ProxyConfig::Socks5 {
            host: "127.0.0.1".to_string(),
            port: 1080,
            username: Some("u".repeat(256)),
            password: None,
            remote_dns: true,
        },
        ProxyConfig::HttpConnect {
            host: "[::1]".to_string(),
            port: 443,
            username: None,
            password: None,
            tls: true,
            tls_verify: true,
            custom_ca_pem: None,
        },
    ] {
        assert!(
            LoopbackSocksBridge::start_with_timeout(bad.clone(), None)
                .await
                .is_err(),
            "bridge start must reject invalid config {bad:?}"
        );
    }
}
