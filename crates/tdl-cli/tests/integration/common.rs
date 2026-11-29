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
    while True:
        r, _, _ = select.select([master_fd], [], [], timeout)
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
"#;

/// Authenticates `tdln` against a local [`MockTelegramCluster`] using `login -T code`.
pub fn login_mock_cluster(cluster: &MockTelegramCluster, home: &Path, data_dir: &Path) {
    let tdl_bin = env!("CARGO_BIN_EXE_tdln");
    let endpoint = cluster.dc1_primary.addr.to_string();
    let dc_pem = cluster.dc_public_key_pem();
    let cdn_pem = cluster.cdn_public_key_pem();

    let mut login = Command::new(tdl_bin)
        .args(["login", "-T", "code"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("HOME", home)
        .env("TDLN_DATA_DIR", data_dir)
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
}

/// Runs an embedded Python 3 PTY test script with [`PYTHON_PTY_PREAMBLE`] prepended.
#[cfg(unix)]
pub fn run_python_pty_script(script_body: &str, args: &[&str], label: &str) {
    let full_script = format!("{PYTHON_PTY_PREAMBLE}\n{script_body}");
    let mut cmd = Command::new("python3");
    cmd.arg("-c")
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
