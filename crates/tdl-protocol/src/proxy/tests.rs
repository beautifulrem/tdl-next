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
    ] {
        assert!(
            ProxyConfig::from_url(bad).is_err(),
            "expected empty-host proxy URL '{bad}' to be rejected"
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
