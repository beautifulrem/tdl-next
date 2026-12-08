use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::http_connect::http_connect_handshake;
use super::tls::build_tls_connector;
use super::*;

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
        let res = tokio_socks::tcp::Socks5Stream::connect_with_password(
            bridge_addr.as_str(),
            "127.0.0.1:443",
            &user,
            &pass,
        )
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
