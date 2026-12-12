use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tdl_core::AppConfig;
use tdl_engine::{CancelToken, EngineConfig, EngineHandle};
use tdl_protocol::{BackendConfig, GrammersBackend, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{MockChannelSpec, MockTelegramCluster};
use tdl_tui::{
    TerminalGuard, TuiColorMode, TuiConfig, TuiError, TuiTheme, render, run_tui_with_backend,
};
use tempfile::tempdir;

fn run_child(mode: &str) -> ExitCode {
    if mode == "panic" {
        let mut guard = TerminalGuard::enter(true).expect("enter guard");
        let mut app = tdl_tui::TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Color),
        );
        guard
            .terminal_mut()
            .draw(|f| render(f, &mut app))
            .expect("draw before panic");
        panic!("intentional pty panic for restore verification");
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async move {
        let cluster = MockTelegramCluster::start().await;
        cluster
            .seed_channel(MockChannelSpec {
                id: 2001,
                access_hash: 1,
                title: "Test Channel 测试频道".to_string(),
                username: Some("testchannel".to_string()),
                broadcast: true,
                megagroup: false,
                forum: false,
                noforwards: false,
                photo_id: None,
            })
            .await;

        let tmp = tempdir().expect("tempdir");
        let data_dir = tmp.path().join("state");
        let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
            .await
            .expect("open storage");
        let secrets =
            SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
        let app_cfg = AppConfig::default();
        let backend = Arc::new(
            GrammersBackend::connect(
                cluster.build_client_session(),
                BackendConfig {
                    max_lanes_per_dc: app_cfg.pool_size,
                    ..BackendConfig::default()
                },
            )
            .await
            .expect("connect"),
        );
        let mut eng_cfg = EngineConfig::from_app_config(app_cfg).expect("eng_cfg");
        eng_cfg.disk.progress_emit_interval = Duration::ZERO;
        let engine = Arc::new(
            EngineHandle::open(
                eng_cfg,
                storage.clone(),
                secrets,
                Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
            )
            .await
            .expect("open engine"),
        );

        let tui_cfg = TuiConfig {
            tick_rate: Duration::from_millis(50),
            ..TuiConfig::default()
        };
        let cancel = CancelToken::new();

        match run_tui_with_backend(engine, None, None, tui_cfg, cancel).await {
            Ok(exit) => {
                let code = u8::try_from(exit.exit_code()).unwrap_or(1);
                ExitCode::from(code)
            }
            Err(TuiError::NotATty) => ExitCode::from(2),
            Err(err) => {
                eprintln!("run_tui_with_backend failed: {err}");
                ExitCode::from(3)
            }
        }
    })
}

#[cfg(unix)]
fn run_unix_pty_suite() -> ExitCode {
    let exe = std::env::current_exe().expect("current_exe");
    let script = r#"
import fcntl
import os
import pty
import re
import signal
import struct
import subprocess
import sys
import contextlib
import termios
import time

EXE = sys.argv[1]

SGR_COLOR_RE = re.compile(rb"\x1b\[([0-9;]*)m")

def has_sgr_color(raw: bytes) -> bool:
    for m in SGR_COLOR_RE.finditer(raw):
        parts = [int(p) for p in m.group(1).split(b";") if p]
        i = 0
        while i < len(parts):
            c = parts[i]
            if (30 <= c <= 37) or (40 <= c <= 47) or (90 <= c <= 97) or (100 <= c <= 107):
                return True
            if c in (38, 48):
                return True
            i += 1
    return False

def set_winsize(fd: int, rows: int, cols: int) -> None:
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

def termios_restored(fd: int) -> bool:
    attrs = termios.tcgetattr(fd)
    iflag, oflag, _cflag, lflag = attrs[0], attrs[1], attrs[2], attrs[3]
    req_l = termios.ICANON | termios.ECHO | termios.ISIG
    return (
        (lflag & req_l) == req_l
        and (oflag & termios.OPOST) == termios.OPOST
        and (iflag & termios.ICRNL) == termios.ICRNL
    )

def read_until(master_fd: int, pattern: bytes, timeout: float = 10.0) -> bytes:
    buf = bytearray()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            r = os.read(master_fd, 65536)
            if r:
                buf.extend(r)
                if re.search(pattern, buf, re.IGNORECASE):
                    return bytes(buf)
        except BlockingIOError:
            time.sleep(0.02)
    raise AssertionError(f"timed out waiting for {pattern!r}; got {bytes(buf)!r}")

def drain_after_exit(master_fd: int, proc: subprocess.Popen, timeout: float = 8.0) -> tuple[int, bytes, bool]:
    buf = bytearray()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            r = os.read(master_fd, 65536)
            if r:
                buf.extend(r)
        except (BlockingIOError, OSError):
            pass
        rc = proc.poll()
        if rc is not None:
            time.sleep(0.05)
            while True:
                try:
                    r = os.read(master_fd, 65536)
                    if not r:
                        break
                    buf.extend(r)
                except (BlockingIOError, OSError):
                    break
            ok_termios = termios_restored(master_fd)
            return rc, bytes(buf), ok_termios
        time.sleep(0.02)
    proc.kill()
    proc.wait()
    raise AssertionError(f"child did not exit before timeout; buf={bytes(buf)!r}")

@contextlib.contextmanager
def spawn_pty(mode: str, cols: int = 80, rows: int = 24, extra_env=None, ign_sighup: bool = False):
    master_fd, slave_fd = pty.openpty()
    set_winsize(slave_fd, rows, cols)
    os.set_blocking(master_fd, False)
    env = os.environ.copy()
    env["TDLN_TUI_PTY_CHILD"] = mode
    env.setdefault("TERM", "xterm-256color")
    if extra_env:
        env.update(extra_env)

    def preexec():
        os.setsid()
        fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)
        if ign_sighup:
            signal.signal(signal.SIGHUP, signal.SIG_IGN)

    proc = None
    fd_state = [master_fd]
    try:
        proc = subprocess.Popen(
            [EXE],
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            close_fds=True,
            env=env,
            preexec_fn=preexec,
        )
        os.close(slave_fd)
        slave_fd = None
        yield proc, fd_state
    finally:
        if slave_fd is not None:
            os.close(slave_fd)
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait()
        if fd_state[0] is not None:
            os.close(fd_state[0])
            fd_state[0] = None

def assert_alt_and_cursor_restored(raw: bytes, label: str):
    assert b"\x1b[?1049h" in raw, f"{label}: missing enter alt screen"
    assert b"\x1b[?25l" in raw, f"{label}: missing hide cursor"
    assert b"\x1b[?1049l" in raw, f"{label}: missing leave alt screen"
    assert b"\x1b[?25h" in raw, f"{label}: missing show cursor"
    assert raw.rfind(b"\x1b[?2004l") > raw.rfind(b"\x1b[?2004h") >= 0, f"{label}: bracketed paste not restored"
    assert raw.rfind(b"\x1b[?1049l") > raw.rfind(b"\x1b[?1049h"), f"{label}: alt screen not restored last"
    assert raw.rfind(b"\x1b[?25h") > raw.rfind(b"\x1b[?25l"), f"{label}: cursor not shown last"

# 1. Clean quit + Tab cycling + Help overlay + Mouse SGR
with spawn_pty("quit", 90, 26) as (proc, fds):
    fd = fds[0]
    out = read_until(fd, rb"Transfers")
    os.write(fd, b"\t\t?\x1b\x1b[<0;18;1M\x1b[<0;18;1m\x1b[<65;20;10M")
    time.sleep(0.15)
    os.write(fd, b"\x1b[200~q\r\x1b[201~")
    time.sleep(0.3)
    assert proc.poll() is None, "pasted 'q' must not be treated as the quit key"
    os.write(fd, b"q")
    rc, rest, ok_t = drain_after_exit(fd, proc)
raw = out + rest
assert rc == 0, f"quit rc={rc}"
assert ok_t, "quit: termios not restored"
assert_alt_and_cursor_restored(raw, "quit")
assert b"[<0;" not in raw and b"[<65;" not in raw, "mouse escape leaked"

# 2. Live resize: 30x12 -> 160x48 -> 24x10 -> q
with spawn_pty("resize", 30, 12) as (proc, fds):
    fd = fds[0]
    out = read_until(fd, rb"Transfers")
    set_winsize(fd, 48, 160)
    os.killpg(os.getpgid(proc.pid), signal.SIGWINCH)
    time.sleep(0.12)
    set_winsize(fd, 10, 24)
    os.killpg(os.getpgid(proc.pid), signal.SIGWINCH)
    time.sleep(0.12)
    os.write(fd, b"q")
    rc, rest, ok_t = drain_after_exit(fd, proc)
raw = out + rest
assert rc == 0, f"resize rc={rc}"
assert ok_t, "resize: termios not restored"
assert_alt_and_cursor_restored(raw, "resize")
assert b"panicked at" not in raw and b"underflow" not in raw.lower()

# 3. SIGINT -> 130 exit + restore
with spawn_pty("sigint", 80, 24) as (proc, fds):
    fd = fds[0]
    out = read_until(fd, rb"Transfers")
    os.killpg(os.getpgid(proc.pid), signal.SIGINT)
    rc, rest, ok_t = drain_after_exit(fd, proc)
raw = out + rest
assert rc == 130, f"sigint must exit 130, got {rc}"
assert ok_t, "sigint: termios not restored"
assert_alt_and_cursor_restored(raw, "sigint")

# 4. SIGTERM -> 143 exit + restore
with spawn_pty("sigterm", 80, 24) as (proc, fds):
    fd = fds[0]
    out = read_until(fd, rb"Transfers")
    os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
    rc, rest, ok_t = drain_after_exit(fd, proc)
raw = out + rest
assert rc == 143, f"sigterm must exit 143, got {rc}"
assert ok_t, "sigterm: termios not restored"
assert_alt_and_cursor_restored(raw, "sigterm")

# 4b. SIGHUP -> 129 exit + restore
with spawn_pty("sighup", 80, 24) as (proc, fds):
    fd = fds[0]
    out = read_until(fd, rb"Transfers")
    os.killpg(os.getpgid(proc.pid), signal.SIGHUP)
    rc, rest, ok_t = drain_after_exit(fd, proc)
raw = out + rest
assert rc == 129, f"sighup must exit 129, got {rc}"
assert ok_t, "sighup: termios not restored"
assert_alt_and_cursor_restored(raw, "sighup")

# 5. Panic hook restore
with spawn_pty("panic", 80, 24) as (proc, fds):
    rc, raw, ok_t = drain_after_exit(fds[0], proc)
assert rc != 0, f"panic must exit non-zero, got {rc}"
assert ok_t, "panic: termios not restored"
assert_alt_and_cursor_restored(raw, "panic")

# 6. NO_COLOR=1 + TERM=vt100 + COLORTERM="" -> zero SGR color escapes
with spawn_pty("no_color", 90, 26, {"NO_COLOR": "1", "TERM": "vt100", "COLORTERM": ""}) as (proc, fds):
    fd = fds[0]
    out = read_until(fd, rb"Transfers")
    os.write(fd, b"\t?\x1b")
    time.sleep(0.15)
    os.write(fd, b"q")
    rc, rest, ok_t = drain_after_exit(fd, proc)
raw = out + rest
assert rc == 0, f"no_color rc={rc}"
assert ok_t, "no_color: termios not restored"
assert not has_sgr_color(raw), f"NO_COLOR emitted SGR color codes: {raw!r}"

# 8. Dead tty: master fd closed while child ignores SIGHUP -> child must exit
# promptly instead of spinning in the crossterm input read.
with spawn_pty("dead_tty", 80, 24, ign_sighup=True) as (proc, fds):
    out = read_until(fds[0], rb"Transfers")
    os.close(fds[0])
    fds[0] = None
    deadline = time.monotonic() + 5.0
    rc = None
    while time.monotonic() < deadline:
        rc = proc.poll()
        if rc is not None:
            break
        time.sleep(0.05)
    if rc is None:
        raise AssertionError("dead tty: child did not exit within 5s of master close")
    # Give a reaper moment and confirm the process is really gone (no lingering spinner).
    time.sleep(0.3)
    assert proc.poll() is not None, "dead tty: child still running after exit report"

# 7. Non-TTY stdin/stdout -> clean NotATty non-zero exit with zero ANSI escapes
env = os.environ.copy()
env["TDLN_TUI_PTY_CHILD"] = "non_tty"
res = subprocess.run([EXE], input=b"", capture_output=True, env=env, timeout=10)
assert res.returncode != 0, f"non_tty must fail, got {res.returncode}"
assert b"\x1b[" not in res.stdout and b"\x1b[" not in res.stderr, "non_tty leaked ANSI escapes"
print("pty_restore: all PTY and terminal-restore checks passed")
"#;

    let status = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(exe)
        .status();

    match status {
        Ok(s) if s.success() => ExitCode::SUCCESS,
        Ok(s) => {
            eprintln!("pty_restore python3 driver failed with {s}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("failed to spawn python3 for pty_restore: {err}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    if let Ok(mode) = std::env::var("TDLN_TUI_PTY_CHILD") {
        return run_child(&mode);
    }
    // Expose the whole PTY driver as one test for nextest's libtest discovery.
    if std::env::args_os().any(|arg| arg == "--list") {
        if cfg!(unix) && !std::env::args_os().any(|arg| arg == "--ignored") {
            println!("pty_restore: test");
        }
        return ExitCode::SUCCESS;
    }
    #[cfg(unix)]
    {
        run_unix_pty_suite()
    }
    #[cfg(not(unix))]
    {
        eprintln!("pty_restore: skipping POSIX PTY/termios suite on non-Unix target");
        ExitCode::SUCCESS
    }
}
