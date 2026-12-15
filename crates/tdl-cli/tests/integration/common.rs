use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use tdl_testkit::MockTelegramCluster;

/// Shared Python 3 Unix PTY/termios helper preamble for `tdl-cli` integration tests.
#[cfg(unix)]
const PYTHON_PTY_PREAMBLE: &str = r#"
import fcntl
import os
import pty
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time

def open_sized_pty(rows=24, cols=100):
    master_fd, slave_fd = pty.openpty()
    fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    return master_fd, slave_fd

def drain_pty(master_fd, timeout=2.0, proc=None, chunk_size=4096):
    out = bytearray()
    deadline = time.monotonic() + timeout
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        poll_s = min(remaining, 0.25) if proc is not None else remaining
        r, _, _ = select.select([master_fd], [], [], poll_s)
        if not r:
            if proc is None or proc.poll() is not None:
                break
            continue
        try:
            chunk = os.read(master_fd, chunk_size)
        except OSError:
            break
        if not chunk:
            break
        out.extend(chunk)
    return out

def assert_termios_restored(master_fd, check_opost=False):
    _iflag, oflag, _cflag, lflag = termios.tcgetattr(master_fd)[:4]
    req = termios.ICANON | termios.ECHO | termios.ISIG
    assert (lflag & req) == req, f"termios lflag not restored: {lflag:#x}"
    if check_opost:
        assert (oflag & termios.OPOST) == termios.OPOST, f"termios oflag missing OPOST: {oflag:#x}"

def close_streams(*streams):
    for stream in streams:
        if stream is not None:
            try:
                stream.close()
            except OSError:
                pass

def cleanup_pty_proc(proc, master_fd=None):
    if proc is not None and proc.poll() is None:
        proc.kill()
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            pass
    if master_fd is not None:
        try:
            os.close(master_fd)
        except OSError:
            pass
"#;

/// Proxy variables `tdln` reads when it looks for the machine's proxy.
const PROXY_VARS: [&str; 8] = [
    "ALL_PROXY",
    "all_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// Keeps the developer's environment out of `cmd`: drops every inherited `TDLN_*` variable
/// (`TDLN_PROXY`, `TDLN_POOL`, ...) and every proxy variable, sets `TDLN_DISABLE_KEYRING=1`
/// so nothing reaches the OS keychain, and `TDLN_NO_UPDATE_CHECK=1` so a run on a terminal
/// never asks GitHub for releases. Tests set what they need on top.
pub(crate) fn scrub_env(cmd: &mut Command) -> &mut Command {
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| k.starts_with("TDLN_")) {
            cmd.env_remove(key);
        }
    }
    for key in PROXY_VARS {
        cmd.env_remove(key);
    }
    cmd.env("TDLN_DISABLE_KEYRING", "1")
        .env("TDLN_NO_UPDATE_CHECK", "1")
}

/// The `tdln` binary under test, run with a [`scrub_env`] environment.
pub(crate) fn tdln_cmd() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tdln"));
    scrub_env(&mut cmd);
    cmd
}

/// Authenticates `tdln` against a local [`MockTelegramCluster`] using `login -T code`.
pub(crate) fn login_mock_cluster(cluster: &MockTelegramCluster, home: &Path, data_dir: &Path) {
    let endpoint = cluster.dc1_primary.addr.to_string();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();

    let mut login = tdln_cmd()
        .args(["login", "-T", "code"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("HOME", home)
        .env("TDLN_DATA_DIR", data_dir)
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
}

/// Runs an embedded Python 3 PTY test script with [`PYTHON_PTY_PREAMBLE`] prepended.
#[cfg(unix)]
pub(crate) fn run_python_pty_script(script_body: &str, args: &[&str], label: &str) {
    let full_script = format!("{PYTHON_PTY_PREAMBLE}\n{script_body}");
    // The script's `tdln` children inherit its environment.
    let mut cmd = Command::new("python3");
    scrub_env(&mut cmd)
        .arg("-c")
        .arg(full_script)
        .arg(env!("CARGO_BIN_EXE_tdln"));
    for arg in args {
        cmd.arg(arg);
    }
    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("spawn {label}: {e}"));
    assert!(status.success(), "{label} failed: {status}");
}
