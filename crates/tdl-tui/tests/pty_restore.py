"""Drive the TUI test child with a controlling terminal and real OS signals."""

import contextlib
import fcntl
import os
import pty
import re
import signal
import struct
import subprocess
import sys
import termios
import time

EXE = sys.argv[1]

SGR_COLOR_RE = re.compile(rb"\x1b\[([0-9;]*)m")


def has_sgr_color(raw: bytes) -> bool:
    for m in SGR_COLOR_RE.finditer(raw):
        for c in (int(p) for p in m.group(1).split(b";") if p):
            if 30 <= c <= 38 or 40 <= c <= 48 or 90 <= c <= 97 or 100 <= c <= 107:
                return True
    return False


def set_winsize(fd: int, rows: int, cols: int) -> None:
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


def termios_restored(fd: int) -> bool:
    iflag, oflag, _cflag, lflag = termios.tcgetattr(fd)[:4]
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


def drain_after_exit(
    master_fd: int, proc: subprocess.Popen, timeout: float = 8.0
) -> tuple[int, bytes, bool]:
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
    raise AssertionError(f"child did not exit before timeout, output {bytes(buf)!r}")


@contextlib.contextmanager
def spawn_pty(
    mode: str, cols: int = 80, rows: int = 24, extra_env=None, ign_sighup: bool = False
):
    env = dict(os.environ, TDLN_TUI_PTY_CHILD=mode)
    env.setdefault("TERM", "xterm-256color")
    if extra_env:
        env.update(extra_env)

    def attach_terminal():
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)
        if ign_sighup:
            signal.signal(signal.SIGHUP, signal.SIG_IGN)

    master_fd, slave_fd = pty.openpty()
    with os.fdopen(master_fd, "rb", buffering=0) as master:
        try:
            set_winsize(slave_fd, rows, cols)
            os.set_blocking(master_fd, False)
            proc = subprocess.Popen(
                [EXE],
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                close_fds=True,
                env=env,
                start_new_session=True,
                # This standalone driver is single-threaded. TIOCSCTTY must run after setsid.
                preexec_fn=attach_terminal,  # noqa: PLW1509
            )
        finally:
            os.close(slave_fd)
        try:
            yield proc, master
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()


def assert_alt_and_cursor_restored(raw: bytes, label: str):
    assert b"\x1b[?1049h" in raw, f"{label}: missing enter alt screen"
    assert b"\x1b[?25l" in raw, f"{label}: missing hide cursor"
    assert b"\x1b[?1049l" in raw, f"{label}: missing leave alt screen"
    assert b"\x1b[?25h" in raw, f"{label}: missing show cursor"
    assert raw.rfind(b"\x1b[?2004l") > raw.rfind(b"\x1b[?2004h") >= 0, (
        f"{label}: bracketed paste not restored"
    )
    assert raw.rfind(b"\x1b[?1049l") > raw.rfind(b"\x1b[?1049h"), (
        f"{label}: alt screen not restored last"
    )
    assert raw.rfind(b"\x1b[?25h") > raw.rfind(b"\x1b[?25l"), (
        f"{label}: cursor not shown last"
    )


# Clean quit + Tab cycling + Help overlay + Mouse SGR
with spawn_pty("quit", 90, 26) as (proc, master):
    fd = master.fileno()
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

# Live resize: 30x12 -> 160x48 -> 24x10 -> q
with spawn_pty("resize", 30, 12) as (proc, master):
    fd = master.fileno()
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

for sig, expected in [
    (signal.SIGINT, 130),
    (signal.SIGTERM, 143),
    (signal.SIGHUP, 129),
]:
    label = sig.name.lower()
    with spawn_pty(label) as (proc, master):
        fd = master.fileno()
        out = read_until(fd, rb"Transfers")
        os.killpg(os.getpgid(proc.pid), sig)
        rc, rest, restored = drain_after_exit(fd, proc)
    assert rc == expected, f"{label} must exit {expected}, got {rc}"
    assert restored, f"{label} did not restore termios"
    assert_alt_and_cursor_restored(out + rest, label)

# Panic hook restore
with spawn_pty("panic", 80, 24) as (proc, master):
    rc, raw, ok_t = drain_after_exit(master.fileno(), proc)
assert rc != 0, f"panic must exit non-zero, got {rc}"
assert ok_t, "panic: termios not restored"
assert_alt_and_cursor_restored(raw, "panic")

# NO_COLOR=1 + TERM=vt100 + COLORTERM="" -> zero SGR color escapes
with spawn_pty(
    "no_color", 90, 26, {"NO_COLOR": "1", "TERM": "vt100", "COLORTERM": ""}
) as (proc, master):
    fd = master.fileno()
    out = read_until(fd, rb"Transfers")
    os.write(fd, b"\t?\x1b")
    time.sleep(0.15)
    os.write(fd, b"q")
    rc, rest, ok_t = drain_after_exit(fd, proc)
raw = out + rest
assert rc == 0, f"no_color rc={rc}"
assert ok_t, "no_color: termios not restored"
assert not has_sgr_color(raw), f"NO_COLOR emitted SGR color codes: {raw!r}"

# Losing the terminal must stop the child even when SIGHUP is ignored.
with spawn_pty("dead_tty", ign_sighup=True) as (proc, master):
    read_until(master.fileno(), rb"Transfers")
    master.close()
    proc.wait(timeout=5.0)

# Non-TTY stdin/stdout -> clean NotATty non-zero exit with zero ANSI escapes
env = os.environ.copy()
env["TDLN_TUI_PTY_CHILD"] = "non_tty"
res = subprocess.run(
    [EXE], check=False, input=b"", capture_output=True, env=env, timeout=10
)
assert res.returncode != 0, f"non_tty must fail, got {res.returncode}"
assert b"\x1b[" not in res.stdout and b"\x1b[" not in res.stderr, (
    "non_tty leaked ANSI escapes"
)
print("pty_restore: all PTY and terminal-restore checks passed")
