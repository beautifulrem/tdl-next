#![forbid(unsafe_code)]

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackhole_endpoint_sigint_and_sigterm_exit_promptly() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use tdl_testkit::MockTelegramCluster;

    let cluster = MockTelegramCluster::start().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&data_dir).expect("create state dir");
    std::fs::create_dir_all(&out_dir).expect("create out dir");

    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
    let endpoint = cluster.dc1_primary.addr.to_string();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();

    let mut login = Command::new(tdl_bin)
        .args(["login", "-T", "code"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("HOME", tmp.path())
        .env("TDLN_DATA_DIR", &data_dir)
        .env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_MTPROTO_ENDPOINT", &endpoint)
        .env("TDLN_TEST_DC_PUBKEY", dc_pem)
        .env("TDLN_TEST_CDN_PUBKEY", cdn_pem)
        .spawn()
        .expect("spawn tdl login");
    if let Some(mut stdin) = login.stdin.take() {
        stdin
            .write_all(b"+1234567890\n12345\n")
            .expect("write login code");
    }
    let login_out = login.wait_with_output().expect("wait login");
    assert!(
        login_out.status.success(),
        "login failed: status={} stderr={}",
        login_out.status,
        String::from_utf8_lossy(&login_out.stderr)
    );

    let py_script = r#"
import os
import signal
import socket
import subprocess
import sys
import threading
import time

TDL = sys.argv[1]
HOME = sys.argv[2]
DATA_DIR = sys.argv[3]
OUT_DIR = sys.argv[4]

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

def run_probe(cmd, sig, expected_rc):
    srv, accepted, stop, conns, bh_port = start_blackhole()
    try:
        env = os.environ.copy()
        env["HOME"] = HOME
        env["TDLN_DATA_DIR"] = DATA_DIR
        env["TDLN_DISABLE_KEYRING"] = "1"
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
        assert accepted.wait(timeout=5.0), f"tdl never connected to blackhole for {cmd}"
        # Allow Tokio signal listener registration to settle after TCP connect
        time.sleep(0.3)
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
    run_probe(
        [TDL, "dl", "-u", "https://t.me/c/2001/1", "--serve", "--port", str(serve_port_1), "--jsonl"],
        signal.SIGINT,
        130,
    )
    serve_port_2 = free_port()
    run_probe(
        [TDL, "dl", "-u", "https://t.me/c/2001/1", "--serve", "--port", str(serve_port_2), "--jsonl"],
        signal.SIGTERM,
        143,
    )
run_probe(
    [TDL, "dl", "-u", "https://t.me/c/2001/1", "-d", OUT_DIR],
    signal.SIGINT,
    130,
)
"#;

    let status = Command::new("python3")
        .arg("-c")
        .arg(py_script)
        .arg(tdl_bin)
        .arg(tmp.path())
        .arg(&data_dir)
        .arg(&out_dir)
        .arg(if cfg!(feature = "serve") { "1" } else { "0" })
        .status()
        .expect("run blackhole signal regression test");
    assert!(
        status.success(),
        "blackhole endpoint signal regression test failed: {status}"
    );
}

#[cfg(unix)]
#[test]
fn nontty_open_pipe_sigterm_and_sigint_exit_promptly_and_eof_exits_usage() {
    use std::process::Command;

    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
    let py_script = r#"
import os
import select
import signal
import subprocess
import sys
import tempfile
import time

TDL = sys.argv[1]

with tempfile.TemporaryDirectory() as home:
    env = os.environ.copy()
    env["HOME"] = home
    env["TDLN_DATA_DIR"] = home
    env["TDLN_DISABLE_KEYRING"] = "1"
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

    # 1. Open pipe + SIGTERM -> must exit 143 promptly (< 2.0s) across 5 runs
    for i in range(5):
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
            proc.send_signal(signal.SIGTERM)
            rc = proc.wait(timeout=2.0)
            dt = time.monotonic() - t0
            assert rc == 143, f"iter {i}: expected 143 on SIGTERM, got {rc}"
            assert dt < 2.0, f"iter {i}: SIGTERM took {dt:.3f}s"
        finally:
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                if stream is not None:
                    try:
                        stream.close()
                    except OSError:
                        pass
            if proc.poll() is None:
                proc.kill()
                proc.wait()

    # 2. Open pipe + SIGINT -> must exit 130 promptly (< 2.0s)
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
        proc.send_signal(signal.SIGINT)
        rc = proc.wait(timeout=2.0)
        dt = time.monotonic() - t0
        assert rc == 130, f"expected 130 on SIGINT, got {rc}"
        assert dt < 2.0, f"SIGINT took {dt:.3f}s"
    finally:
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass
        if proc.poll() is None:
            proc.kill()
            proc.wait()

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

    let status = Command::new("python3")
        .arg("-c")
        .arg(py_script)
        .arg(tdl_bin)
        .status()
        .expect("run nontty open-pipe signal test");
    assert!(
        status.success(),
        "nontty open-pipe signal test failed: {status}"
    );
}
