#[cfg(unix)]
use crate::common::{login_mock_cluster, run_python_pty_script};

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackhole_endpoint_sigint_and_sigterm_exit_promptly() {
    use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};

    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            2001 * 17,
            "Signal Serve Channel",
            Some("signalserve"),
        ))
        .await;
    cluster.seed_file(92_001, vec![7u8; 4096]).await;
    cluster
        .seed_message(
            MockMessageSpec::new(2001, 1, "serve ready probe").with_file(92_001, "serve-ready.bin"),
        )
        .await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&data_dir).expect("create state dir");
    std::fs::create_dir_all(&out_dir).expect("create out dir");

    login_mock_cluster(&cluster, tmp.path(), &data_dir);

    let home_str = tmp.path().to_str().expect("utf8 home");
    let data_dir_str = data_dir.to_str().expect("utf8 data_dir");
    let out_dir_str = out_dir.to_str().expect("utf8 out_dir");
    let serve_flag = if cfg!(feature = "serve") { "1" } else { "0" };
    let endpoint = cluster.dc1_primary.addr.to_string();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();
    run_python_pty_script(
        "interrupt.py",
        &[
            home_str,
            data_dir_str,
            out_dir_str,
            serve_flag,
            &endpoint,
            dc_pem,
            cdn_pem,
        ],
    );
}

#[cfg(unix)]
#[test]
fn nontty_open_pipe_sigterm_and_sigint_exit_promptly_and_eof_exits_usage() {
    run_python_pty_script("pipe.py", &[]);
}

/// `dl --serve --takeout` whose stdout reader is already gone: printing the ready line fails
/// with a broken pipe, and the command must still stop the server, which finishes the
/// Telegram takeout session instead of leaving it open.
#[cfg(feature = "serve")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_with_closed_stdout_still_finishes_its_takeout_session() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};

    use crate::common::tdln_with_data;

    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            2001 * 17,
            "Serve Pipe Channel",
            Some("servepipe"),
        ))
        .await;
    cluster.seed_file(92_002, vec![9u8; 4096]).await;
    cluster
        .seed_message(
            MockMessageSpec::new(2001, 1, "serve pipe probe").with_file(92_002, "serve-pipe.bin"),
        )
        .await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    std::fs::create_dir_all(&data_dir).expect("create state dir");
    crate::common::login_mock_cluster(&cluster, tmp.path(), &data_dir);

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("free port")
        .port()
        .to_string();
    let mut child = tdln_with_data(tmp.path(), &data_dir)
        .args(["dl", "-u", "https://t.me/c/2001/1", "--serve", "--takeout"])
        .args(["--port", &port, "--jsonl"])
        .env(
            "TDLN_MTPROTO_ENDPOINT",
            cluster.dc1_primary.addr.to_string(),
        )
        .env("TDLN_TEST_DC_PUBKEY", cluster.dc_public_key_pem())
        .env("TDLN_TEST_CDN_PUBKEY", cluster.cdn_public_key_pem())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tdln dl --serve");
    drop(child.stdout.take());

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll tdln") {
            break status;
        }
        if started.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            panic!("dl --serve kept running after its stdout closed");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let stderr = child
        .stderr
        .take()
        .map(|mut s| {
            let mut buf = String::new();
            let _ = std::io::Read::read_to_string(&mut s, &mut buf);
            buf
        })
        .unwrap_or_default();
    assert_eq!(
        status.code(),
        Some(0),
        "broken stdout is not an error: {stderr}"
    );
    assert!(
        cluster.active_takeouts().await.is_empty(),
        "takeout session left open: {stderr}"
    );
}

/// `logout` against an endpoint that accepts but never answers: the connect indicator is
/// on screen when the remote logout times out and the receipt is printed. The receipt must
/// start on a clean line, and the indicator must not be drawn again or erase it afterwards.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_indicator_is_gone_before_the_logout_receipt_prints() {
    let cluster = tdl_testkit::MockTelegramCluster::start().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    std::fs::create_dir_all(&data_dir).expect("create state dir");
    login_mock_cluster(&cluster, tmp.path(), &data_dir);

    let home = tmp.path().to_string_lossy().into_owned();
    let data = data_dir.to_string_lossy().into_owned();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();
    run_python_pty_script("logout.py", &[&home, &data, dc_pem, cdn_pem]);
}

/// Regression: `InlineProgressTask::spawn` (on `tdln dl`), `QrTerminalRenderer::new` (on
/// `tdln login -T qr`), and pre-RPC interactive prompts (on `tdln login -T code`) must not
/// eagerly retire `ConnectIndicator` before the first Telegram RPC completes, or slow/blocked
/// connections show a blank terminal instead of the status line.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_indicator_renders_during_stalled_dl_qr_and_code_login() {
    let cluster = tdl_testkit::MockTelegramCluster::start().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("downloads");
    let qr_data_dir = tmp.path().join("qr_state");
    let code_data_dir = tmp.path().join("code_state");
    std::fs::create_dir_all(&data_dir).expect("create state dir");
    std::fs::create_dir_all(&out_dir).expect("create out dir");
    std::fs::create_dir_all(&qr_data_dir).expect("create qr state dir");
    std::fs::create_dir_all(&code_data_dir).expect("create code state dir");
    login_mock_cluster(&cluster, tmp.path(), &data_dir);

    let home = tmp.path().to_string_lossy().into_owned();
    let data = data_dir.to_string_lossy().into_owned();
    let out = out_dir.to_string_lossy().into_owned();
    let qr_data = qr_data_dir.to_string_lossy().into_owned();
    let code_data = code_data_dir.to_string_lossy().into_owned();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();
    run_python_pty_script(
        "connect.py",
        &[&home, &data, &out, &qr_data, &code_data, dc_pem, cdn_pem],
    );
}
