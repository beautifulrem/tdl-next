from __future__ import annotations

import fcntl
import os
import pty
import re
import select
import signal
import struct
import subprocess
import termios
import time
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any, Self

from .virtual_screen import VirtualScreen, str_display_width

__all__ = ["PtySession", "VirtualScreen", "str_display_width"]

_KEY_SEQUENCES: dict[str, bytes] = {
    "Enter": b"\r",
    "Return": b"\r",
    "Esc": b"\x1b",
    "Escape": b"\x1b",
    "Tab": b"\t",
    "BackTab": b"\x1b[Z",
    "Backspace": b"\x7f",
    "Delete": b"\x1b[3~",
    "Up": b"\x1b[A",
    "Down": b"\x1b[B",
    "Right": b"\x1b[C",
    "Left": b"\x1b[D",
    "Home": b"\x1b[H",
    "End": b"\x1b[F",
    "PageUp": b"\x1b[5~",
    "PageDown": b"\x1b[6~",
    "Ctrl-C": b"\x03",
    "Ctrl-D": b"\x04",
    "Ctrl-Z": b"\x1a",
    "Space": b" ",
}


class PtySession:
    """Real POSIX PTY session spawner with resize, ANSI screen buffer, and termios checks.

    With ``split_stdout`` only stderr is the terminal: stdin is ``/dev/null`` and
    stdout is a pipe collected separately in ``stdout``, as when a script pipes
    the JSON output of a command run from an interactive shell.
    """

    def __init__(
        self,
        argv: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        cwd: Path | None = None,
        cols: int = 80,
        rows: int = 24,
        split_stdout: bool = False,
    ) -> None:
        self.argv = [str(a) for a in argv]
        self.env = dict(env) if env is not None else os.environ.copy()
        self.cwd = str(cwd) if cwd is not None else None
        self.cols = cols
        self.rows = rows
        self._screen = VirtualScreen(cols=cols, rows=rows)
        self._raw_chunks: list[bytes] = []
        self._split_stdout = split_stdout
        self._stdout_chunks: list[bytes] = []
        self._master_fd: int | None = None
        self._pty_eof = False
        self._stdout_eof = not split_stdout
        self._proc: subprocess.Popen[bytes] | None = None
        self._saved_termios: list[Any] | None = None
        self._closed = False

    def __enter__(self) -> Self:
        self.start()
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def start(self) -> None:
        if self._proc is not None:
            return
        master_fd, slave_fd = pty.openpty()
        self._master_fd = master_fd
        try:
            winsize = struct.pack("HHHH", self.rows, self.cols, 0, 0)
            fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, winsize)
            fcntl.ioctl(master_fd, termios.TIOCSWINSZ, winsize)
            os.set_blocking(master_fd, False)
            self._proc = self._spawn(slave_fd)
            if self._proc.stdout is not None:
                os.set_blocking(self._proc.stdout.fileno(), False)
            self._pty_eof = False
            self._stdout_eof = self._proc.stdout is None
        except BaseException:
            # __exit__ does not run if __enter__ fails. Never drain a pipe
            # whose nonblocking setup may itself have failed.
            self._stdout_eof = True
            self.close()
            self._proc = None
            self._closed = False
            raise
        finally:
            os.close(slave_fd)

    def _spawn(self, slave_fd: int) -> subprocess.Popen[bytes]:
        def _setup_ctty() -> None:
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        stdio: dict[str, Any]
        if self._split_stdout:
            # A new session without a controlling terminal still lets signal() and
            # close() reach the child through killpg.
            stdio = {
                "stdin": subprocess.DEVNULL,
                "stdout": subprocess.PIPE,
                "stderr": slave_fd,
                "start_new_session": True,
            }
        else:
            stdio = {
                "stdin": slave_fd,
                "stdout": slave_fd,
                "stderr": slave_fd,
                "preexec_fn": _setup_ctty,  # TIOCSCTTY on slave_fd requires preexec_fn after setsid
            }
        return subprocess.Popen[bytes](
            self.argv, cwd=self.cwd, env=self.env, close_fds=True, **stdio
        )

    @property
    def screen(self) -> VirtualScreen:
        return self._screen

    @property
    def raw_output(self) -> bytes:
        return b"".join(self._raw_chunks)

    @property
    def stdout(self) -> str:
        """Piped stdout of a ``split_stdout`` session read so far."""
        return b"".join(self._stdout_chunks).decode("utf-8", errors="replace")

    def _active_fds(self) -> list[int]:
        fds: list[int] = []
        if self._master_fd is not None and not self._pty_eof:
            fds.append(self._master_fd)
        pipe = self._proc.stdout if self._proc is not None else None
        if pipe is not None and not pipe.closed and not self._stdout_eof:
            fds.append(pipe.fileno())
        return fds

    def _read_stdout(self) -> bytes:
        pipe = self._proc.stdout if self._proc is not None else None
        if pipe is None or pipe.closed or self._stdout_eof:
            self._stdout_eof = True
            return b""
        buf = bytearray()
        while True:
            try:
                chunk = os.read(pipe.fileno(), 65536)
            except BlockingIOError:
                break
            except OSError:
                self._stdout_eof = True
                break
            if not chunk:
                self._stdout_eof = True
                break
            buf.extend(chunk)
        if buf:
            data = bytes(buf)
            self._stdout_chunks.append(data)
            return data
        return b""

    def _read_available_streams(self) -> tuple[bytes, bytes]:
        stdout_data = self._read_stdout()
        if self._master_fd is None or self._pty_eof:
            return b"", stdout_data
        buf = bytearray()
        while True:
            try:
                chunk = os.read(self._master_fd, 65536)
                if not chunk:
                    self._pty_eof = True
                    break
                buf.extend(chunk)
            except BlockingIOError:
                break
            except OSError:
                self._pty_eof = True
                break
        if buf:
            data = bytes(buf)
            self._raw_chunks.append(data)
            self._screen.feed(data)
            for reply in self._screen.pop_replies():
                try:
                    self.send(reply)
                except OSError:
                    break
            return data, stdout_data
        return b"", stdout_data

    def _read_available(self) -> bytes:
        pty_data, _ = self._read_available_streams()
        return pty_data

    def resize(self, cols: int, rows: int) -> None:
        self.cols = max(1, cols)
        self.rows = max(1, rows)
        self._screen.resize(self.cols, self.rows)
        if self._master_fd is not None:
            winsize = struct.pack("HHHH", self.rows, self.cols, 0, 0)
            fcntl.ioctl(self._master_fd, termios.TIOCSWINSZ, winsize)
        if self._proc is not None and self._proc.poll() is None:
            try:
                os.killpg(self._proc.pid, signal.SIGWINCH)
            except ProcessLookupError:
                pass
            except PermissionError:
                self._proc.send_signal(signal.SIGWINCH)

    def send(self, data: str | bytes) -> None:
        if self._master_fd is None:
            raise RuntimeError("PtySession not started")
        raw = data.encode("utf-8") if isinstance(data, str) else data
        view = memoryview(raw)
        total = 0
        while total < len(raw):
            _, wlist, _ = select.select([], [self._master_fd], [], 5.0)
            if not wlist:
                raise TimeoutError("Timed out writing to PTY master")
            written = os.write(self._master_fd, view[total:])
            total += written

    def send_key(self, key: str) -> None:
        if key in _KEY_SEQUENCES:
            self.send(_KEY_SEQUENCES[key])
        elif len(key) == 1:
            self.send(key)
        else:
            raise ValueError(f"Unknown key name: {key!r}")

    def read_until(
        self,
        pattern: str | re.Pattern[str],
        timeout: float = 10.0,
        *,
        on_screen: bool = False,
    ) -> str:
        if self._master_fd is None:
            raise RuntimeError("PtySession not started")
        regex = re.compile(pattern) if isinstance(pattern, str) else pattern
        deadline = time.monotonic() + timeout
        while True:
            self._read_available()
            target = (
                self._screen.text()
                if on_screen
                else self.raw_output.decode("utf-8", errors="replace")
            )
            m = regex.search(target)
            if m is not None:
                return target
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(
                    f"Timed out waiting for {pattern!r} after {timeout}s.\n"
                    f"Screen:\n{self._screen.text()}\n"
                    f"Raw tail:\n{self.raw_output[-512:]!r}"
                )
            if self._proc is not None and self._proc.poll() is not None:
                # Drain any final bytes after process exit
                time.sleep(0.02)
                self._read_available()
                target = (
                    self._screen.text()
                    if on_screen
                    else self.raw_output.decode("utf-8", errors="replace")
                )
                if regex.search(target) is not None:
                    return target
                raise EOFError(
                    f"Process exited ({self._proc.returncode}) before matching {pattern!r}.\n"
                    f"Screen:\n{self._screen.text()}"
                )
            fds = self._active_fds()
            if fds:
                select.select(fds, [], [], min(0.05, remaining))
            else:
                time.sleep(min(0.05, remaining))

    def drain(self, idle_ms: float = 150.0, max_s: float = 5.0) -> bytes:
        if self._master_fd is None:
            return b""
        collected = bytearray()
        end = time.monotonic() + max_s
        last_data = time.monotonic()
        idle_s = idle_ms / 1000.0
        while time.monotonic() < end:
            pty_chunk, stdout_chunk = self._read_available_streams()
            if pty_chunk or stdout_chunk:
                if pty_chunk:
                    collected.extend(pty_chunk)
                last_data = time.monotonic()
                continue
            fds = self._active_fds()
            if not fds:
                break
            remaining_idle = idle_s - (time.monotonic() - last_data)
            if remaining_idle <= 0:
                break
            select.select(fds, [], [], min(0.03, remaining_idle))
        return bytes(collected)

    def signal(self, sig: int) -> None:
        if self._proc is not None and self._proc.poll() is None:
            try:
                os.killpg(self._proc.pid, sig)
            except ProcessLookupError:
                pass
            except PermissionError:
                self._proc.send_signal(sig)

    def wait(self, timeout: float = 10.0) -> int:
        if self._proc is None:
            raise RuntimeError("PtySession not started")
        deadline = time.monotonic() + timeout
        while self._proc.poll() is None:
            fds = self._active_fds()
            if fds:
                select.select(fds, [], [], 0.05)
                self._read_available()
            else:
                time.sleep(0.05)
            if time.monotonic() >= deadline:
                self.signal(signal.SIGKILL)
                self._proc.wait(timeout=3.0)
                raise TimeoutError(
                    f"Process {self.argv!r} did not exit within {timeout}s"
                )
        # Drain residual PTY bytes
        self.drain(idle_ms=50.0, max_s=0.5)
        self._capture_termios()
        return self._proc.returncode if self._proc.returncode is not None else -1

    def _capture_termios(self) -> None:
        if self._master_fd is not None and self._saved_termios is None:
            try:
                self._saved_termios = termios.tcgetattr(self._master_fd)
            except termios.error:
                pass

    def slave_termios_is_canonical_echo(self) -> bool:
        """Verify POSIX canonical+echo+opost flags are restored (ignores macOS 0x20000000 bit)."""
        self._capture_termios()
        if self._saved_termios is None:
            if self._master_fd is None:
                raise RuntimeError(
                    "PTY master_fd already closed before termios inspection"
                )
            self._saved_termios = termios.tcgetattr(self._master_fd)

        iflag, oflag, _cflag, lflag = self._saved_termios[:4]
        required_lflag = termios.ICANON | termios.ECHO | termios.ISIG
        required_oflag = termios.OPOST
        required_iflag = termios.ICRNL
        return (
            (lflag & required_lflag) == required_lflag
            and (oflag & required_oflag) == required_oflag
            and (iflag & required_iflag) == required_iflag
        )

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        if self._proc is not None and self._proc.poll() is None:
            self.signal(signal.SIGKILL)
            try:
                self._proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                pass
        self._capture_termios()
        self._read_stdout()
        if self._proc is not None and self._proc.stdout is not None:
            self._proc.stdout.close()
        if self._master_fd is not None:
            try:
                os.close(self._master_fd)
            except OSError:
                pass
            self._master_fd = None
