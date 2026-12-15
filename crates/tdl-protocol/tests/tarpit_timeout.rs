use std::sync::Arc;
use std::time::{Duration, Instant};

use tdl_protocol::{
    BackendConfig, ChatBackend, ConnectionBackend, FileLocation, GrammersBackend, MediaPool,
    TdlSession,
};
use tokio::io::AsyncReadExt as _;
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

async fn assert_tarpit_socket_closed(held: &Mutex<Vec<tokio::net::TcpStream>>) {
    let mut stream = held
        .lock()
        .await
        .pop()
        .expect("tarpit must have accepted a TCP connection");
    let mut buf = [0u8; 256];
    let closed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return true,
                Ok(_) => continue,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        closed,
        "timed-out SenderPool must abort its wedged TCP connection"
    );
}

#[tokio::test]
async fn direct_mtproto_tarpit_respects_reconnect_timeout_and_recycles() {
    let (tarpit_addr, tarpit_task, held) = spawn_tcp_tarpit().await;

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
    // Recycling MainConnection aborts the wedged `create_connection` socket immediately.
    assert_tarpit_socket_closed(&held).await;

    // A timed-out media lane is evicted and aborted so subsequent acquires get a fresh lane.
    let lease = backend.acquire_lane(1).await.expect("acquire lane");
    let loc = FileLocation::Document {
        id: 1,
        access_hash: 2,
        file_reference: vec![1, 2, 3],
        thumb_size: None,
        dc_id: 1,
    };
    let chunk_err = backend
        .get_file_chunk(&lease, &loc, 0, 4096, false, false, None)
        .await
        .expect_err("media lane tarpit must time out");
    assert!(
        chunk_err.to_string().contains("timed out")
            || chunk_err.to_string().contains("transient disconnect"),
        "unexpected chunk error: {chunk_err}"
    );
    assert_tarpit_socket_closed(&held).await;
    drop(lease);
    assert_eq!(
        backend.pool_metrics().await.total_lanes,
        0,
        "timed-out media lane must be evicted from the pool"
    );

    backend.shutdown().await;
    assert!(
        backend
            .set_proxy(tdl_protocol::ProxyConfig::Direct)
            .await
            .is_err(),
        "set_proxy after shutdown must fail closed without resurrecting MainConnection"
    );
    assert!(
        backend.acquire_lane(1).await.is_err(),
        "acquire_lane after shutdown must fail closed without spawning lanes"
    );
    tarpit_task.abort();
}
