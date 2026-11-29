#![forbid(unsafe_code)]

#[cfg(unix)]
#[test]
fn pty_split_stdout_json_stderr_inline_and_no_color_and_sigint_restore() {
    use std::process::Command;

    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
    let script = r#"
import fcntl
import os
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time

TDL = sys.argv[1]

def check_no_color_help_pty():
    master_fd, slave_fd = pty.openpty()
    fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
    env = os.environ.copy()
    env["NO_COLOR"] = "1"
    env["CLICOLOR_FORCE"] = "1"
    env["FORCE_COLOR"] = "1"
    env["TERM"] = "xterm-256color"
    with tempfile.TemporaryDirectory() as home:
        env["HOME"] = home
        proc = subprocess.Popen(
            [TDL, "--help"],
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            env=env,
            close_fds=True,
        )
        os.close(slave_fd)
        out = bytearray()
        while True:
            r, _, _ = select.select([master_fd], [], [], 2.0)
            if not r:
                break
            try:
                chunk = os.read(master_fd, 4096)
            except OSError:
                break
            if not chunk:
                break
            out.extend(chunk)
        rc = proc.wait(timeout=5.0)
        os.close(master_fd)
        assert rc == 0, f"help rc={rc}"
        assert b"\x1b[" not in out, f"ANSI leaked under NO_COLOR=1: {out!r}"

def check_explicit_no_color_flag_help_pty():
    master_fd, slave_fd = pty.openpty()
    fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
    env = os.environ.copy()
    env.pop("NO_COLOR", None)
    env["TERM"] = "xterm-256color"
    with tempfile.TemporaryDirectory() as home:
        env["HOME"] = home
        proc = subprocess.Popen(
            [TDL, "--no-color", "--help"],
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            env=env,
            close_fds=True,
        )
        os.close(slave_fd)
        out = bytearray()
        while True:
            r, _, _ = select.select([master_fd], [], [], 2.0)
            if not r:
                break
            try:
                chunk = os.read(master_fd, 4096)
            except OSError:
                break
            if not chunk:
                break
            out.extend(chunk)
        rc = proc.wait(timeout=5.0)
        os.close(master_fd)
        assert rc == 0, f"--no-color --help rc={rc}"
        assert b"\x1b[" not in out, f"ANSI leaked under --no-color --help: {out!r}"

def check_tui_non_tty_error():
    with tempfile.TemporaryDirectory() as home:
        env = os.environ.copy()
        env["HOME"] = home
        res = subprocess.run(
            [TDL, "tui"],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            env=env,
            timeout=10.0,
        )
        assert res.returncode == 2, f"expected exit 2 for tui non-TTY, got {res.returncode}"
        assert res.stdout == b"", f"expected empty stdout, got {res.stdout!r}"
        assert b"\x1b[" not in res.stderr, f"ANSI leaked on non-TTY tui error: {res.stderr!r}"
        assert len(res.stderr.strip()) > 0

def check_termios_after_sigint_on_login_password():
    # Ensure raw mode / cursor / termios stays clean if SIGINT hits during prompt
    master_fd, slave_fd = pty.openpty()
    fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
    env = os.environ.copy()
    with tempfile.TemporaryDirectory() as home:
        env["HOME"] = home
        env["TDLN_DISABLE_KEYRING"] = "1"
        proc = subprocess.Popen(
            [TDL, "tui"],
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            env=env,
            start_new_session=True,
            close_fds=True,
        )
        os.close(slave_fd)
        # Drain PTY output until TUI enters alt-screen and renders initial frame
        buf = bytearray()
        t0 = time.monotonic()
        while time.monotonic() - t0 < 5.0:
            r, _, _ = select.select([master_fd], [], [], 0.05)
            if r:
                chunk = os.read(master_fd, 65536)
                if chunk:
                    buf.extend(chunk)
                    if b"Transfers" in buf:
                        break
        os.kill(proc.pid, signal.SIGINT)
        t1 = time.monotonic()
        while proc.poll() is None and time.monotonic() - t1 < 5.0:
            r, _, _ = select.select([master_fd], [], [], 0.05)
            if r:
                try:
                    os.read(master_fd, 65536)
                except OSError:
                    break
        rc = proc.wait(timeout=5.0)
        iflag, oflag, _cflag, lflag = termios.tcgetattr(master_fd)[:4]
        os.close(master_fd)
        assert rc == 130, f"expected 130 after SIGINT in TUI, got {rc}"
        req = termios.ICANON | termios.ECHO | termios.ISIG
        assert (lflag & req) == req, f"termios lflag not restored: {lflag:#x}"
        assert (oflag & termios.OPOST) == termios.OPOST

check_no_color_help_pty()
check_explicit_no_color_flag_help_pty()
if sys.argv[2] == "1":
    check_tui_non_tty_error()
    check_termios_after_sigint_on_login_password()
"#;

    let status = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(tdl_bin)
        .arg(if cfg!(feature = "tui") { "1" } else { "0" })
        .status()
        .expect("run python3 PTY suite");
    assert!(status.success(), "PTY CLI tests failed: {status}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_stream_narrow_stderr_pty_clamps_width_and_rows() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};

    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 2001 * 17,
            title: "Narrow PTY Channel".to_string(),
            username: Some("narrowpty".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let mut urls = Vec::new();
    let payload = MockTelegramCluster::deterministic_bytes(128 * 1024, 42);
    for idx in 1..=16_i32 {
        let file_id = 90_000 + i64::from(idx);
        let _loc = cluster.seed_file(file_id, payload.clone()).await;
        cluster
            .seed_message(MockMessageSpec {
                id: idx,
                peer_id: 2001,
                grouped_id: None,
                text: format!("msg {idx}"),
                file_id,
                file_name: format!("日本語_file_{idx:02}_very_long_report_name.bin"),
                dc_id: 1,
                file_ref: vec![1, 2, 3, 4],
            })
            .await;
        urls.push(format!("https://t.me/c/2001/{idx}"));
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&data_dir).expect("create state dir");
    std::fs::create_dir_all(&out_dir).expect("create out dir");

    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
    let endpoint = cluster.dc1_primary.addr.to_string();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();

    // Authenticate against mock cluster via real `tdl login -T code`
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

    // Run `tdl dl` in split-stream configuration: stdin=DEVNULL, stdout=PIPE (--json), stderr=PTY (30x12)
    let py_script = r#"
import fcntl
import json
import os
import pty
import re
import select
import struct
import subprocess
import sys
import termios
import unicodedata

TDL = sys.argv[1]
DATA_DIR = sys.argv[2]
OUT_DIR = sys.argv[3]
ENDPOINT = sys.argv[4]
DC_PEM = sys.argv[5]
CDN_PEM = sys.argv[6]
URLS = sys.argv[7:]

def display_width(s):
    w = 0
    for ch in s:
        if unicodedata.combining(ch):
            continue
        ea = unicodedata.east_asian_width(ch)
        w += 2 if ea in ("W", "F") else 1
    return w

master_fd, slave_fd = pty.openpty()
fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 12, 30, 0, 0))

env = os.environ.copy()
env["TDLN_DATA_DIR"] = DATA_DIR
env["TDLN_DISABLE_KEYRING"] = "1"
env["TDLN_MTPROTO_ENDPOINT"] = ENDPOINT
env["TDLN_TEST_DC_PUBKEY"] = DC_PEM
env["TDLN_TEST_CDN_PUBKEY"] = CDN_PEM
env["TDLN_LIMIT"] = "8"
env["TDLN_SIZE"] = "131072"
env["TERM"] = "xterm-256color"

cmd = [TDL, "dl", "-d", OUT_DIR, "--template", "{{ .FileName }}", "--json"]
for u in URLS:
    cmd.extend(["-u", u])

proc = subprocess.Popen(
    cmd,
    stdin=subprocess.DEVNULL,
    stdout=subprocess.PIPE,
    stderr=slave_fd,
    env=env,
    close_fds=True,
)
os.close(slave_fd)

stderr_raw = bytearray()
while True:
    r, _, _ = select.select([master_fd], [], [], 10.0)
    if not r:
        if proc.poll() is not None:
            break
        continue
    try:
        chunk = os.read(master_fd, 65536)
    except OSError:
        break
    if not chunk:
        break
    stderr_raw.extend(chunk)

stdout_bytes, _ = proc.communicate(timeout=15.0)
os.close(master_fd)

assert proc.returncode == 0, f"dl failed rc={proc.returncode} stderr={stderr_raw!r}"
assert b"\x1b[" not in stdout_bytes, f"ANSI leaked onto stdout: {stdout_bytes!r}"
parsed = json.loads(stdout_bytes.decode("utf-8"))
assert len(parsed["completed"]) == len(URLS), f"expected {len(URLS)} downloads, got {parsed}"

# Verify stderr PTY received inline progress and never exceeded 30 cols or 8 rows
text = stderr_raw.decode("utf-8", errors="replace")
assert "\x1b[?25l" in text and "\x1b[?25h" in text, f"missing cursor hide/show in {text!r}"
assert "\x1b[6n" not in stdout_bytes.decode("utf-8", errors="replace")

# Strip non-layout ANSI sequences and split on cursor-up redraws/newlines to check every rendered line
clean_frames = re.split(r"\x1b\[\d+A\r?", text)
ansi_re = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
for frame in clean_frames:
    lines = [ansi_re.sub("", l).replace("\r", "") for l in frame.split("\n")]
    non_empty = [l for l in lines if l]
    assert len(non_empty) <= 8, f"frame exceeded 8 rows ({len(non_empty)}): {non_empty!r}"
    for l in non_empty:
        w = display_width(l)
        assert w <= 30, f"line width {w} > 30: {l!r}"
"#;

    let mut py_cmd = Command::new("python3");
    py_cmd
        .arg("-c")
        .arg(py_script)
        .arg(tdl_bin)
        .arg(&data_dir)
        .arg(&out_dir)
        .arg(&endpoint)
        .arg(dc_pem)
        .arg(cdn_pem);
    for u in &urls {
        py_cmd.arg(u);
    }
    let status = py_cmd.status().expect("run split-stream PTY test");
    assert!(status.success(), "split-stream narrow PTY test failed");
}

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dl_partial_failure_json_jsonl_text_and_total_failure_exit_codes() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use tdl_testkit::{MockChannelSpec, MockMessageSpec, MockTelegramCluster};

    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 2001 * 17,
            title: "Partial Fail Channel".to_string(),
            username: Some("partialfail".to_string()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let ok_payload = MockTelegramCluster::deterministic_bytes(64 * 1024, 0x77);
    cluster.seed_file(91_001, ok_payload.clone()).await;
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 2001,
            grouped_id: None,
            text: "valid".to_string(),
            file_id: 91_001,
            file_name: "ok.bin".to_string(),
            dc_id: 1,
            file_ref: vec![1, 2, 3, 4],
        })
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 2,
            peer_id: 2001,
            grouped_id: None,
            text: "broken".to_string(),
            file_id: 999_999, // unseeded -> LOCATION_INVALID
            file_name: "broken.bin".to_string(),
            dc_id: 1,
            file_ref: vec![5, 6, 7, 8],
        })
        .await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let out_json_dir = tmp.path().join("dl_json");
    let out_jsonl_dir = tmp.path().join("dl_jsonl");
    let out_text_dir = tmp.path().join("dl_text");
    let out_total_dir = tmp.path().join("dl_total");
    std::fs::create_dir_all(&data_dir).expect("mkdir state");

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
    assert!(login_out.status.success(), "login failed");

    let run_dl = |extra_args: &[&str]| {
        Command::new(tdl_bin)
            .args(extra_args)
            .stdin(Stdio::null())
            .env("HOME", tmp.path())
            .env("TDLN_DATA_DIR", &data_dir)
            .env("TDLN_DISABLE_KEYRING", "1")
            .env("TDLN_MTPROTO_ENDPOINT", &endpoint)
            .env("TDLN_TEST_DC_PUBKEY", dc_pem)
            .env("TDLN_TEST_CDN_PUBKEY", cdn_pem)
            .env("NO_COLOR", "1")
            .output()
            .expect("run tdl dl")
    };

    // 1. Mixed partial batch with --json: exits 1, emits DlSummaryJson with completed + failed
    let res_json = run_dl(&[
        "dl",
        "-u",
        "https://t.me/c/2001/1",
        "-u",
        "https://t.me/c/2001/2",
        "-d",
        out_json_dir.to_str().expect("utf8 path"),
        "--json",
    ]);
    assert_eq!(
        res_json.status.code(),
        Some(1),
        "expected exit 1 on partial dl --json, stderr={}",
        String::from_utf8_lossy(&res_json.stderr)
    );
    let json_val: serde_json::Value =
        serde_json::from_slice(&res_json.stdout).expect("valid DlSummaryJson on stdout");
    assert_eq!(json_val["completed"].as_array().map(Vec::len), Some(1));
    assert_eq!(json_val["failed"].as_array().map(Vec::len), Some(1));
    assert_eq!(json_val["failed"][0]["source"], "2001/2");
    assert_eq!(
        std::fs::read(out_json_dir.join("2001_1_ok.bin")).expect("read ok.bin"),
        ok_payload
    );
    assert!(!out_json_dir.join("2001_2_broken.bin").exists());

    // 2. Mixed partial batch with --jsonl: exits 1, emits DlItemJson then DlSummaryJson
    let res_jsonl = run_dl(&[
        "dl",
        "-u",
        "https://t.me/c/2001/1",
        "-u",
        "https://t.me/c/2001/2",
        "-d",
        out_jsonl_dir.to_str().expect("utf8 path"),
        "--jsonl",
    ]);
    assert_eq!(res_jsonl.status.code(), Some(1));
    let jsonl_str = String::from_utf8(res_jsonl.stdout).expect("utf8 jsonl");
    let jsonl_lines: Vec<&str> = jsonl_str.lines().collect();
    assert_eq!(jsonl_lines.len(), 2);
    let summary_val: serde_json::Value =
        serde_json::from_str(jsonl_lines[1]).expect("valid jsonl summary");
    assert_eq!(summary_val["completed"].as_array().map(Vec::len), Some(1));
    assert_eq!(summary_val["failed"].as_array().map(Vec::len), Some(1));
    assert_eq!(summary_val["failed"][0]["source"], "2001/2");

    // 3. Mixed partial batch in human/text mode: exits 1, summarizes failure on stderr
    let res_text = run_dl(&[
        "dl",
        "-u",
        "https://t.me/c/2001/1",
        "-u",
        "https://t.me/c/2001/2",
        "-d",
        out_text_dir.to_str().expect("utf8 path"),
    ]);
    assert_eq!(res_text.status.code(), Some(1));
    let stdout_text = String::from_utf8_lossy(&res_text.stdout);
    let stderr_text = String::from_utf8_lossy(&res_text.stderr);
    assert!(
        stdout_text.contains("Downloaded 1 file(s)") && stdout_text.contains("failed=1"),
        "unexpected stdout: {stdout_text}"
    );
    assert!(
        stderr_text.contains("1 download(s) failed") && stderr_text.contains("2001/2"),
        "unexpected stderr: {stderr_text}"
    );

    // 4. Total/single failure with --json: preserves typed EngineError exit code (6 = Integrity/NotFound)
    let res_total = run_dl(&[
        "dl",
        "-u",
        "https://t.me/c/2001/2",
        "-d",
        out_total_dir.to_str().expect("utf8 path"),
        "--json",
    ]);
    assert_eq!(
        res_total.status.code(),
        Some(6),
        "expected typed NotFound exit code 6 on total failure, got {:?} stderr={}",
        res_total.status.code(),
        String::from_utf8_lossy(&res_total.stderr)
    );
    assert!(
        res_total.stdout.is_empty(),
        "total failure should not emit DlSummaryJson: {}",
        String::from_utf8_lossy(&res_total.stdout)
    );
    assert!(String::from_utf8_lossy(&res_total.stderr).contains("error:"));
}

#[cfg(unix)]
#[test]
fn pty_recover_encrypted_backup_prompts_interactively_without_passphrase_flag() {
    use std::process::Command;

    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
    let py_script = r#"
import os
import pty
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time
import fcntl

TDL = sys.argv[1]

with tempfile.TemporaryDirectory() as root:
    src_data = os.path.join(root, "src_data")
    dst_data = os.path.join(root, "dst_data")
    enc_file = os.path.join(root, "vault.backup.tdln.enc")
    env = os.environ.copy()
    env["HOME"] = root
    env["TDLN_DISABLE_KEYRING"] = "1"
    env["NO_COLOR"] = "1"

    # Create an encrypted backup non-interactively
    env_src = env.copy()
    env_src["TDLN_DATA_DIR"] = src_data
    res_bk = subprocess.run(
        [TDL, "backup", "-d", enc_file, "--passphrase", "s3cr3t-pass"],
        capture_output=True,
        env=env_src,
        timeout=15.0,
    )
    assert res_bk.returncode == 0, f"backup failed: {res_bk.stderr!r}"

    # Recover interactively over PTY WITHOUT --passphrase flag
    master_fd, slave_fd = pty.openpty()
    fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
    env_dst = env.copy()
    env_dst["TDLN_DATA_DIR"] = dst_data

    proc = subprocess.Popen(
        [TDL, "recover", "-f", enc_file, "--json"],
        stdin=slave_fd,
        stdout=subprocess.PIPE,
        stderr=slave_fd,
        env=env_dst,
        close_fds=True,
    )
    os.close(slave_fd)

    buf = bytearray()
    t0 = time.monotonic()
    prompted = False
    while time.monotonic() - t0 < 15.0:
        r, _, _ = select.select([master_fd], [], [], 0.1)
        if r:
            try:
                chunk = os.read(master_fd, 4096)
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
            if not prompted and b"passphrase" in buf.lower():
                os.write(master_fd, b"s3cr3t-pass\r")
                prompted = True
        if proc.poll() is not None and prompted:
            break

    stdout_b, _ = proc.communicate(timeout=10.0)
    iflag, oflag, _cflag, lflag = termios.tcgetattr(master_fd)[:4]
    os.close(master_fd)

    assert prompted, f"recover did not prompt for passphrase on PTY: {buf!r}"
    assert proc.returncode == 0, f"recover failed rc={proc.returncode} stderr={buf!r}"
    assert b"s3cr3t-pass" not in buf, f"passphrase echoed onto PTY: {buf!r}"
    req = termios.ICANON | termios.ECHO | termios.ISIG
    assert (lflag & req) == req, "termios not restored after password prompt"
"#;

    let status = Command::new("python3")
        .arg("-c")
        .arg(py_script)
        .arg(tdl_bin)
        .status()
        .expect("run pty recover prompt test");
    assert!(status.success(), "pty recover prompt test failed: {status}");
}
