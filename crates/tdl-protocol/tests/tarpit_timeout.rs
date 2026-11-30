use std::sync::Arc;
use std::time::{Duration, Instant};

use tdl_protocol::{
    BackendConfig, GrammersBackend, LoopbackSocksBridge, MtprotoBackend, ProxyConfig, TdlSession,
};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

async fn spawn_tcp_tarpit() -> (
    std::net::SocketAddr,
    tokio::task::JoinHandle<()>,
    Arc<Mutex<Vec<tokio::net::TcpStream>>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tarpit");
    let addr = listener.local_addr().expect("tarpit addr");
    let held = Arc::new(Mutex::new(Vec::new()));
    let held_clone = Arc::clone(&held);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            held_clone.lock().await.push(stream);
        }
    });
    (addr, task, held)
}

#[tokio::test]
async fn direct_mtproto_tarpit_respects_reconnect_timeout() {
    let (tarpit_addr, tarpit_task, _held) = spawn_tcp_tarpit().await;

    let session = Arc::new(TdlSession::new(1));
    session.set_auth_key(1, [0x42u8; 256]);
    session.set_dc_endpoint(1, tarpit_addr, None, false, false);

    let cfg = BackendConfig {
        reconnect_timeout: Some(Duration::from_millis(350)),
        endpoint_override: Some((1, tarpit_addr)),
        ..BackendConfig::default()
    };
    let backend = GrammersBackend::connect(session, cfg)
        .await
        .expect("connect backend handle");

    let started = Instant::now();
    let err = backend
        .list_dialogs()
        .await
        .expect_err("tarpit must time out cleanly");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(3),
        "tarpit took {elapsed:?}, expected <= 3s"
    );
    assert!(
        err.to_string().contains("timed out") || err.to_string().contains("transient disconnect"),
        "unexpected error: {err}"
    );

    backend.shutdown().await;
    tarpit_task.abort();
}

#[tokio::test]
async fn proxy_bridge_tarpit_respects_reconnect_timeout_for_http_and_socks5() {
    let (tarpit_addr, tarpit_task, _held) = spawn_tcp_tarpit().await;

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
        let parsed = url::Url::parse(&bridge_url).expect("parse socks5 url");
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
