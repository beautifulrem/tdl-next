#[cfg(unix)]
use crate::common::{login_mock_cluster, run_python_pty_script};

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackhole_endpoint_sigint_and_sigterm_exit_promptly() {
    use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};

    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 2001 * 17,
            title: "Signal Serve Channel".to_string(),
            username: Some("signalserve".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster.seed_file(92_001, vec![7u8; 4096]).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 2001,
            grouped_id: None,
            text: "serve ready probe".to_string(),
            file_id: 92_001,
            file_name: "serve-ready.bin".to_string(),
            dc_id: 1,
        })
        .await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&data_dir).expect("create state dir");
    std::fs::create_dir_all(&out_dir).expect("create out dir");

    login_mock_cluster(&cluster, tmp.path(), &data_dir);

    let py_script = r#"
import signal
import socket
import threading

TDL = sys.argv[1]
HOME = sys.argv[2]
DATA_DIR = sys.argv[3]
OUT_DIR = sys.argv[4]
VALID_ENDPOINT = sys.argv[6]
DC_PEM = sys.argv[7]
CDN_PEM = sys.argv[8]

def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]

def start_blackhole():
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(8)
    accepted = threading.Event()
    stop = threading.Event()
    conns = []

    def accept_loop():
        srv.settimeout(0.1)
        while not stop.is_set():
            try:
                conn, _ = srv.accept()
                conns.append(conn)
                accepted.set()
            except socket.timeout:
                continue
            except OSError:
                break

    t = threading.Thread(target=accept_loop, daemon=True)
    t.start()
    return srv, accepted, stop, conns, srv.getsockname()[1]

def wait_serve_ready(proc, timeout=8.0):
    import json

    fd = proc.stdout.fileno()
    buf = b""
    t0 = time.monotonic()
    while time.monotonic() - t0 < timeout:
        r, _, _ = select.select([fd], [], [], 0.1)
        if not r:
            continue
        chunk = os.read(fd, 4096)
        if not chunk:
            break
        buf += chunk
        if b"\n" in buf:
            line = buf.splitlines()[0]
            ready = json.loads(line.decode())
            assert ready.get("url"), f"serve ready line missing url: {line!r}"
            assert ready.get("token"), f"serve ready line missing token: {line!r}"
            return ready
    raise AssertionError(f"timed out waiting for serve ready line, got {buf!r}")

def valid_endpoint_env():
    env = os.environ.copy()
    env["HOME"] = HOME
    env["TDLN_DATA_DIR"] = DATA_DIR
    env["TDLN_DISABLE_KEYRING"] = "1"
    env["TDLN_NO_UPDATE_CHECK"] = "1"
    env["TDLN_MTPROTO_ENDPOINT"] = VALID_ENDPOINT
    env["TDLN_TEST_DC_PUBKEY"] = DC_PEM
    env["TDLN_TEST_CDN_PUBKEY"] = CDN_PEM
    return env

def run_ready_serve_probe(cmd, sig, expected_rc):
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=valid_endpoint_env(),
        close_fds=True,
    )
    try:
        wait_serve_ready(proc)
        t0 = time.monotonic()
        proc.send_signal(sig)
        rc = proc.wait(timeout=2.0)
        elapsed = time.monotonic() - t0
        stdout_b, stderr_b = proc.communicate(timeout=1.0)
        assert rc == expected_rc, (
            f"expected rc={expected_rc} for ready serve on sig={sig}, got rc={rc} "
            f"(elapsed={elapsed:.3f}s) stdout={stdout_b!r} stderr={stderr_b!r}"
        )
        assert elapsed < 2.0, f"ready serve shutdown exceeded 2.0s ({elapsed:.3f}s)"
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()

def run_probe(cmd, sig, expected_rc):
    srv, accepted, stop, conns, bh_port = start_blackhole()
    proc = None
    try:
        env = os.environ.copy()
        env["HOME"] = HOME
        env["TDLN_DATA_DIR"] = DATA_DIR
        env["TDLN_DISABLE_KEYRING"] = "1"
        env["TDLN_NO_UPDATE_CHECK"] = "1"
        env["TDLN_MTPROTO_ENDPOINT"] = f"127.0.0.1:{bh_port}"
        env["TDLN_RECONNECT_TIMEOUT"] = "30s"

        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            close_fds=True,
        )
        # dl installs its signal handlers before it connects, so they are in place once the
        # blackhole has accepted the connection.
        assert accepted.wait(timeout=5.0), f"tdl never connected to blackhole for {cmd}"
        t0 = time.monotonic()
        proc.send_signal(sig)
        rc = proc.wait(timeout=2.0)
        elapsed = time.monotonic() - t0
        stdout_b, stderr_b = proc.communicate(timeout=1.0)
        assert rc == expected_rc, (
            f"expected rc={expected_rc} for {cmd} on sig={sig}, got rc={rc} "
            f"(elapsed={elapsed:.3f}s) stdout={stdout_b!r} stderr={stderr_b!r}"
        )
        assert elapsed < 2.0, f"shutdown exceeded 2.0s ({elapsed:.3f}s) for {cmd}"
    finally:
        if proc is not None:
            if proc.poll() is None:
                proc.kill()
                try:
                    proc.wait(timeout=5.0)
                except subprocess.TimeoutExpired:
                    pass
            for stream in (proc.stdout, proc.stderr):
                if stream is not None:
                    try:
                        stream.close()
                    except OSError:
                        pass
        stop.set()
        for c in conns:
            try:
                c.close()
            except OSError:
                pass
        try:
            srv.close()
        except OSError:
            pass

if sys.argv[5] == "1":
    serve_port_1 = free_port()
    run_ready_serve_probe(
        [TDL, "dl", "-u", "https://t.me/c/2001/1", "--serve", "--port", str(serve_port_1), "--jsonl"],
        signal.SIGINT,
        130,
    )
    serve_port_2 = free_port()
    run_ready_serve_probe(
        [TDL, "dl", "-u", "https://t.me/c/2001/1", "--serve", "--port", str(serve_port_2), "--jsonl"],
        signal.SIGTERM,
        143,
    )
    serve_port_3 = free_port()
    run_ready_serve_probe(
        [TDL, "dl", "-u", "https://t.me/c/2001/1", "--serve", "--port", str(serve_port_3), "--jsonl"],
        signal.SIGHUP,
        129,
    )
run_probe(
    [TDL, "dl", "-u", "https://t.me/c/2001/1", "-d", OUT_DIR],
    signal.SIGINT,
    130,
)
run_probe(
    [TDL, "dl", "-u", "https://t.me/c/2001/1", "-d", OUT_DIR],
    signal.SIGHUP,
    129,
)
"#;

    let home_str = tmp.path().to_str().expect("utf8 home");
    let data_dir_str = data_dir.to_str().expect("utf8 data_dir");
    let out_dir_str = out_dir.to_str().expect("utf8 out_dir");
    let serve_flag = if cfg!(feature = "serve") { "1" } else { "0" };
    let endpoint = cluster.dc1_primary.addr.to_string();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();
    run_python_pty_script(
        py_script,
        &[
            home_str,
            data_dir_str,
            out_dir_str,
            serve_flag,
            &endpoint,
            dc_pem,
            cdn_pem,
        ],
        "blackhole endpoint signal regression test",
    );
}

#[cfg(unix)]
#[test]
fn nontty_open_pipe_sigterm_and_sigint_exit_promptly_and_eof_exits_usage() {
    let py_script = r#"
import signal

TDL = sys.argv[1]

with tempfile.TemporaryDirectory() as home:
    env = os.environ.copy()
    env["HOME"] = home
    env["TDLN_DATA_DIR"] = home
    env["TDLN_DISABLE_KEYRING"] = "1"
    env["TDLN_NO_UPDATE_CHECK"] = "1"
    env["NO_COLOR"] = "1"

    def wait_prompt(proc, timeout=3.0):
        fd = proc.stderr.fileno()
        buf = b""
        t0 = time.monotonic()
        while time.monotonic() - t0 < timeout:
            r, _, _ = select.select([fd], [], [], 0.1)
            if r:
                chunk = os.read(fd, 4096)
                if not chunk:
                    break
                buf += chunk
                if b"phone" in buf.lower():
                    return buf
        raise AssertionError(f"timed out waiting for prompt, got {buf!r}")

    def check_open_pipe_signal(sig, expected_rc, label):
        proc = subprocess.Popen(
            [TDL, "login", "-T", "code"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
        )
        try:
            wait_prompt(proc)
            t0 = time.monotonic()
            proc.send_signal(sig)
            rc = proc.wait(timeout=2.0)
            dt = time.monotonic() - t0
            assert rc == expected_rc, f"{label}: expected {expected_rc}, got {rc}"
            assert dt < 2.0, f"{label}: signal handling took {dt:.3f}s"
        finally:
            close_streams(proc.stdin, proc.stdout, proc.stderr)
            if proc.poll() is None:
                proc.kill()
                proc.wait()

    # 1. Open pipe + SIGTERM -> must exit 143 promptly (< 2.0s) across 5 runs
    for i in range(5):
        check_open_pipe_signal(signal.SIGTERM, 143, f"SIGTERM iter {i}")

    # 2. Open pipe + SIGINT -> must exit 130 promptly (< 2.0s)
    check_open_pipe_signal(signal.SIGINT, 130, "SIGINT")

    # 3. Closed pipe EOF -> must exit 2 (CliExit::Usage)
    res = subprocess.run(
        [TDL, "login", "-T", "code"],
        input=b"",
        capture_output=True,
        env=env,
        timeout=3.0,
    )
    assert res.returncode == 2, f"expected 2 on EOF, got {res.returncode}: {res.stderr!r}"
"#;

    run_python_pty_script(py_script, &[], "nontty open-pipe signal test");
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

    use crate::common::tdln_cmd;

    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 2001 * 17,
            title: "Serve Pipe Channel".to_string(),
            username: Some("servepipe".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster.seed_file(92_002, vec![9u8; 4096]).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 2001,
            grouped_id: None,
            text: "serve pipe probe".to_string(),
            file_id: 92_002,
            file_name: "serve-pipe.bin".to_string(),
            dc_id: 1,
        })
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
    let mut child = tdln_cmd()
        .args(["dl", "-u", "https://t.me/c/2001/1", "--serve", "--takeout"])
        .args(["--port", &port, "--jsonl"])
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", &data_dir)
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

    let py_script = r#"
import socket
import threading

TDL = sys.argv[1]
HOME = sys.argv[2]
DATA_DIR = sys.argv[3]
DC_PEM = sys.argv[4]
CDN_PEM = sys.argv[5]

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
srv.listen(8)
conns = []

def accept_loop():
    while True:
        try:
            conn, _ = srv.accept()
            conns.append(conn)
        except OSError:
            return

threading.Thread(target=accept_loop, daemon=True).start()

env = os.environ.copy()
env.pop("NO_COLOR", None)
env.update({
    "HOME": HOME,
    "TDLN_DATA_DIR": DATA_DIR,
    "TDLN_DISABLE_KEYRING": "1",
    "TDLN_NO_UPDATE_CHECK": "1",
    "TDLN_MTPROTO_ENDPOINT": "127.0.0.1:%d" % srv.getsockname()[1],
    "TDLN_TEST_DC_PUBKEY": DC_PEM,
    "TDLN_TEST_CDN_PUBKEY": CDN_PEM,
    "TERM": "xterm-256color",
})
master_fd, slave_fd = open_sized_pty()
proc = None
try:
    proc = subprocess.Popen(
        [TDL, "logout", "--reconnect-timeout", "2s"],
        stdin=slave_fd, stdout=slave_fd, stderr=slave_fd, env=env, close_fds=True,
    )
    os.close(slave_fd)
    slave_fd = None
    out = drain_pty(master_fd, timeout=15.0, proc=proc)
    rc = proc.wait(timeout=15)
finally:
    if slave_fd is not None:
        os.close(slave_fd)
    cleanup_pty_proc(proc, master_fd)
    close_streams(srv, *conns)
text = out.decode("utf-8", "replace")
assert rc == 0, f"logout exited {rc}: {text!r}"
assert "Connecting to Telegram" in text, f"indicator never drawn: {text!r}"
receipt = text.index("Logged out of namespace")
before, after = text[:receipt], text[receipt:]
# The receipt starts its own line: the indicator line was erased right before it.
receipt_line = before.replace("\r\x1b[2K", "\n").rsplit("\n", 1)[-1]
assert "Telegram" not in receipt_line, f"receipt shares the indicator line: {text!r}"
# Nothing is drawn or erased after the receipt.
assert "Connecting to Telegram" not in after and "\x1b[2K" not in after, f"indicator after receipt: {text!r}"
"#;
    let home = tmp.path().to_string_lossy().into_owned();
    let data = data_dir.to_string_lossy().into_owned();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();
    run_python_pty_script(
        py_script,
        &[&home, &data, dc_pem, cdn_pem],
        "connect indicator before logout receipt",
    );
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

    let py_script = r#"
import signal
import socket
import threading

TDL = sys.argv[1]
HOME = sys.argv[2]
DATA_DIR = sys.argv[3]
OUT_DIR = sys.argv[4]
QR_DATA_DIR = sys.argv[5]
CODE_DATA_DIR = sys.argv[6]
DC_PEM = sys.argv[7]
CDN_PEM = sys.argv[8]

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
srv.listen(8)
conns = []

def accept_loop():
    while True:
        try:
            conn, _ = srv.accept()
            conns.append(conn)
        except OSError:
            return

threading.Thread(target=accept_loop, daemon=True).start()
bh_addr = "127.0.0.1:%d" % srv.getsockname()[1]

def run_stalled_pty(argv, data_dir, test_pubkeys=False, prompt_reply=None):
    env = os.environ.copy()
    env.pop("NO_COLOR", None)
    env.pop("TDLN_TEST_DC_PUBKEY", None)
    env.pop("TDLN_TEST_CDN_PUBKEY", None)
    env.update({
        "HOME": HOME,
        "TDLN_DATA_DIR": data_dir,
        "TDLN_DISABLE_KEYRING": "1",
        "TDLN_NO_UPDATE_CHECK": "1",
        "TDLN_MTPROTO_ENDPOINT": bh_addr,
        "TERM": "xterm-256color",
    })
    if test_pubkeys:
        env["TDLN_TEST_DC_PUBKEY"] = DC_PEM
        env["TDLN_TEST_CDN_PUBKEY"] = CDN_PEM
    master_fd, slave_fd = open_sized_pty()
    proc = None
    try:
        proc = subprocess.Popen(
            argv,
            stdin=slave_fd, stdout=slave_fd, stderr=slave_fd, env=env, close_fds=True,
        )
        os.close(slave_fd)
        slave_fd = None
        buf = bytearray()
        replied = prompt_reply is None
        deadline = time.monotonic() + 5.0
        saw_indicator = False
        while time.monotonic() < deadline:
            r, _, _ = select.select([master_fd], [], [], 0.1)
            if r:
                try:
                    chunk = os.read(master_fd, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                buf.extend(chunk)
                if not replied and prompt_reply[0] in buf:
                    os.write(master_fd, prompt_reply[1])
                    replied = True
                if b"Connecting to Telegram" in buf:
                    saw_indicator = True
                    proc.send_signal(signal.SIGINT)
                    break
            elif proc.poll() is not None:
                break
        if proc.poll() is None:
            proc.send_signal(signal.SIGINT)
        buf.extend(drain_pty(master_fd, timeout=5.0, proc=proc))
        rc = proc.wait(timeout=5.0)
        return saw_indicator, rc, buf.decode("utf-8", "replace")
    finally:
        if slave_fd is not None:
            os.close(slave_fd)
        cleanup_pty_proc(proc, master_fd)

try:
    saw_dl, rc_dl, out_dl = run_stalled_pty(
        [TDL, "dl", "-u", "https://t.me/c/2001/1", "-d", OUT_DIR, "--reconnect-timeout", "10s"],
        DATA_DIR,
        test_pubkeys=True,
    )
    assert saw_dl, f"tdln dl never rendered ConnectIndicator: rc={rc_dl} out={out_dl!r}"
    assert rc_dl == 130, f"expected SIGINT exit 130 for tdln dl, got {rc_dl}: {out_dl!r}"

    saw_qr, rc_qr, out_qr = run_stalled_pty(
        [TDL, "login", "-T", "qr", "--reconnect-timeout", "10s"],
        QR_DATA_DIR,
    )
    assert saw_qr, f"tdln login -T qr never rendered ConnectIndicator: rc={rc_qr} out={out_qr!r}"
    assert rc_qr == 130, f"expected SIGINT exit 130 for tdln login -T qr, got {rc_qr}: {out_qr!r}"

    saw_code, rc_code, out_code = run_stalled_pty(
        [TDL, "login", "-T", "code", "--reconnect-timeout", "10s"],
        CODE_DATA_DIR,
        prompt_reply=(b"phone number:", b"+15550001111\r"),
    )
    assert saw_code, f"tdln login -T code never rendered ConnectIndicator: rc={rc_code} out={out_code!r}"
    assert rc_code == 130, f"expected SIGINT exit 130 for tdln login -T code, got {rc_code}: {out_code!r}"
finally:
    close_streams(srv, *conns)
"#;
    let home = tmp.path().to_string_lossy().into_owned();
    let data = data_dir.to_string_lossy().into_owned();
    let out = out_dir.to_string_lossy().into_owned();
    let qr_data = qr_data_dir.to_string_lossy().into_owned();
    let code_data = code_data_dir.to_string_lossy().into_owned();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();
    run_python_pty_script(
        py_script,
        &[&home, &data, &out, &qr_data, &code_data, dc_pem, cdn_pem],
        "connect indicator during stalled dl, qr, and code login",
    );
}
