use std::sync::Arc;
use std::time::{Duration, Instant};

use tdl_protocol::{BackendConfig, GrammersBackend, MtprotoBackend, TdlSession};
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
