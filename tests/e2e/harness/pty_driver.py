from __future__ import annotations

import codecs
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
import unicodedata
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any, Self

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


def _char_display_width(ch: str) -> int:
    if not ch or ord(ch) < 32 or ord(ch) == 0x7F:
        return 0
    if unicodedata.combining(ch):
        return 0
    eaw = unicodedata.east_asian_width(ch)
    return 2 if eaw in ("W", "F") else 1


def str_display_width(text: str) -> int:
    return sum(_char_display_width(ch) for ch in text)


class _Cell:
    __slots__ = ("ch", "cont")

    def __init__(self, ch: str = " ", cont: bool = False) -> None:
        self.ch = ch
        self.cont = cont


class VirtualScreen:
    """Pure-Python ANSI/VT100+CSI screen buffer with CJK double-width tracking."""

    def __init__(self, cols: int = 80, rows: int = 24) -> None:
        self.cols = max(1, cols)
        self.rows = max(1, rows)
        self._main_grid = self._make_grid(self.cols, self.rows)
        self._alt_grid = self._make_grid(self.cols, self.rows)
        self._alt_active = False
        self._cursor_row = 0
        self._cursor_col = 0
        self._saved_cursor = (0, 0)
        self._wrap_pending = False
        self._cursor_visible = True
        self._alt_screen_transitions: list[bool] = []
        self._cursor_visibility_transitions: list[bool] = []
        self._pending_replies: list[bytes] = []
        self._utf8_decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self._esc_buf = ""
        self._in_esc = False
        self._in_csi = False
        self._in_osc = False
        self._osc_esc = False
        self._in_charset = False

    @staticmethod
    def _make_grid(cols: int, rows: int) -> list[list[_Cell]]:
        return [[_Cell(" ", False) for _ in range(cols)] for _ in range(rows)]

    @property
    def _grid(self) -> list[list[_Cell]]:
        return self._alt_grid if self._alt_active else self._main_grid

    @property
    def alt_screen_active(self) -> bool:
        return self._alt_active

    @property
    def cursor_visible(self) -> bool:
        return self._cursor_visible

    @property
    def exited_alt_screen_cleanly(self) -> bool:
        if not self._alt_screen_transitions:
            return True
        return not self._alt_active and self._alt_screen_transitions[-1] is False

    @property
    def showed_cursor_cleanly(self) -> bool:
        if not self._cursor_visibility_transitions:
            return True
        return self._cursor_visible and self._cursor_visibility_transitions[-1] is True

    def resize(self, cols: int, rows: int) -> None:
        new_cols = max(1, cols)
        new_rows = max(1, rows)

        def _resize_grid(old: list[list[_Cell]]) -> list[list[_Cell]]:
            new = self._make_grid(new_cols, new_rows)
            for r in range(min(len(old), new_rows)):
                for c in range(min(len(old[r]), new_cols)):
                    new[r][c] = _Cell(old[r][c].ch, old[r][c].cont)
                if new_cols < len(old[r]) and new_cols > 0:
                    last = new[r][new_cols - 1]
                    if not last.cont and _char_display_width(last.ch) == 2:
                        new[r][new_cols - 1] = _Cell(" ", False)
            return new

        self._main_grid = _resize_grid(self._main_grid)
        self._alt_grid = _resize_grid(self._alt_grid)
        self.cols = new_cols
        self.rows = new_rows
        self._cursor_row = min(self._cursor_row, self.rows - 1)
        self._cursor_col = min(self._cursor_col, self.cols - 1)
        self._saved_cursor = (
            min(self._saved_cursor[0], self.rows - 1),
            min(self._saved_cursor[1], self.cols - 1),
        )
        self._wrap_pending = False

    def feed(self, data: bytes) -> None:
        text = self._utf8_decoder.decode(data, final=False)
        for ch in text:
            self._process_char(ch)

    def _scroll_up(self) -> None:
        g = self._grid
        g.pop(0)
        g.append([_Cell(" ", False) for _ in range(self.cols)])

    def _newline(self) -> None:
        self._wrap_pending = False
        if self._cursor_row + 1 >= self.rows:
            self._scroll_up()
        else:
            self._cursor_row += 1

    def _put_char(self, ch: str) -> None:
        w = _char_display_width(ch)
        if w == 0:
            return
        if self._wrap_pending:
            self._cursor_col = 0
            self._newline()

        if w == 2 and self._cursor_col + 1 >= self.cols:
            # Wide char doesn't fit on current row; clear last cell and wrap
            if self._cursor_col < self.cols:
                self._grid[self._cursor_row][self._cursor_col] = _Cell(" ", False)
            self._cursor_col = 0
            self._newline()

        row = self._grid[self._cursor_row]
        # If overwriting continuation cell of a previous wide char, clear its head
        if row[self._cursor_col].cont and self._cursor_col > 0:
            row[self._cursor_col - 1] = _Cell(" ", False)
        # If overwriting head of a wide char, clear its continuation
        if self._cursor_col + 1 < self.cols and row[self._cursor_col + 1].cont:
            row[self._cursor_col + 1] = _Cell(" ", False)

        row[self._cursor_col] = _Cell(ch, False)
        if w == 2 and self._cursor_col + 1 < self.cols:
            if self._cursor_col + 2 < self.cols and row[self._cursor_col + 2].cont:
                row[self._cursor_col + 2] = _Cell(" ", False)
            row[self._cursor_col + 1] = _Cell("", True)

        if self._cursor_col + w >= self.cols:
            self._cursor_col = self.cols - 1
            self._wrap_pending = True
        else:
            self._cursor_col += w

    def _process_char(self, ch: str) -> None:
        if self._in_charset:
            self._in_charset = False
            return

        if self._in_osc:
            if self._osc_esc:
                self._osc_esc = False
                if ch == "\\":
                    self._in_osc = False
                    return
            if ch == "\x07":
                self._in_osc = False
            elif ch == "\x1b":
                self._osc_esc = True
            return

        if self._in_csi:
            self._esc_buf += ch
            if "@" <= ch <= "~":
                self._in_csi = False
                seq = self._esc_buf
                self._esc_buf = ""
                self._handle_csi(seq)
            return

        if self._in_esc:
            self._in_esc = False
            if ch == "[":
                self._in_csi = True
                self._esc_buf = ""
            elif ch == "]":
                self._in_osc = True
                self._osc_esc = False
            elif ch in ("(", ")", "*", "+"):
                self._in_charset = True
            elif ch == "7":
                self._saved_cursor = (self._cursor_row, self._cursor_col)
            elif ch == "8":
                self._cursor_row = min(self._saved_cursor[0], self.rows - 1)
                self._cursor_col = min(self._saved_cursor[1], self.cols - 1)
                self._wrap_pending = False
            elif ch == "M":
                if self._cursor_row > 0:
                    self._cursor_row -= 1
                else:
                    self._grid.pop()
                    self._grid.insert(0, [_Cell(" ", False) for _ in range(self.cols)])
            elif ch == "c":
                self._main_grid = self._make_grid(self.cols, self.rows)
                self._alt_grid = self._make_grid(self.cols, self.rows)
                self._alt_active = False
                self._cursor_row = 0
                self._cursor_col = 0
                self._saved_cursor = (0, 0)
                self._wrap_pending = False
                self._in_csi = False
                self._in_osc = False
                self._osc_esc = False
                self._in_charset = False
            return

        if ch == "\x1b":
            self._in_esc = True
            return
        if ch == "\r":
            self._cursor_col = 0
            self._wrap_pending = False
            return
        if ch == "\n":
            self._newline()
            return
        if ch == "\b":
            if self._cursor_col > 0:
                self._cursor_col -= 1
            self._wrap_pending = False
            return
        if ch == "\t":
            next_stop = min(self.cols - 1, ((self._cursor_col // 8) + 1) * 8)
            self._cursor_col = next_stop
            self._wrap_pending = False
            return
        if ord(ch) < 32 or ord(ch) == 0x7F:
            return

        self._put_char(ch)

    def _parse_params(self, raw: str, default: int = 1) -> list[int]:
        if not raw:
            return [default]
        out: list[int] = []
        for part in raw.split(";"):
            if part == "":
                out.append(default)
            else:
                try:
                    out.append(int(part))
                except ValueError:
                    out.append(default)
        return out

    def _handle_csi(self, seq: str) -> None:
        if not seq:
            return
        final = seq[-1]
        body = seq[:-1]

        if body.startswith("?"):
            codes = self._parse_params(body[1:], default=0)
            is_set = final == "h"
            is_reset = final == "l"
            if is_set or is_reset:
                for code in codes:
                    if code in (1049, 1047, 47):
                        self._alt_active = is_set
                        self._alt_screen_transitions.append(is_set)
                        if is_set:
                            self._alt_grid = self._make_grid(self.cols, self.rows)
                            self._cursor_row = 0
                            self._cursor_col = 0
                            self._wrap_pending = False
                    elif code == 25:
                        self._cursor_visible = is_set
                        self._cursor_visibility_transitions.append(is_set)
            return

        # Strip intermediate '>' / '=' / '!' modifiers if present
        clean_body = body.lstrip("><=!")

        if final == "m":
            return  # SGR styling
        if final in ("A", "B", "C", "D", "E", "F", "G", "d"):
            n = max(1, self._parse_params(clean_body, 1)[0])
            self._wrap_pending = False
            if final == "A":
                self._cursor_row = max(0, self._cursor_row - n)
            elif final == "B":
                self._cursor_row = min(self.rows - 1, self._cursor_row + n)
            elif final == "C":
                self._cursor_col = min(self.cols - 1, self._cursor_col + n)
            elif final == "D":
                self._cursor_col = max(0, self._cursor_col - n)
            elif final == "E":
                self._cursor_row = min(self.rows - 1, self._cursor_row + n)
                self._cursor_col = 0
            elif final == "F":
                self._cursor_row = max(0, self._cursor_row - n)
                self._cursor_col = 0
            elif final == "G":
                self._cursor_col = max(0, min(self.cols - 1, n - 1))
            elif final == "d":
                self._cursor_row = max(0, min(self.rows - 1, n - 1))
        elif final in ("H", "f"):
            parts = clean_body.split(";") if clean_body else []
            r = int(parts[0]) if len(parts) >= 1 and parts[0].isdigit() else 1
            c = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 1
            self._cursor_row = max(0, min(self.rows - 1, r - 1))
            self._cursor_col = max(0, min(self.cols - 1, c - 1))
            self._wrap_pending = False
        elif final == "J":
            mode = self._parse_params(clean_body, 0)[0]
            g = self._grid
            if mode == 0:
                for c in range(self._cursor_col, self.cols):
                    g[self._cursor_row][c] = _Cell(" ", False)
                for r in range(self._cursor_row + 1, self.rows):
                    g[r] = [_Cell(" ", False) for _ in range(self.cols)]
            elif mode == 1:
                for r in range(self._cursor_row):
                    g[r] = [_Cell(" ", False) for _ in range(self.cols)]
                for c in range(min(self.cols, self._cursor_col + 1)):
                    g[self._cursor_row][c] = _Cell(" ", False)
            elif mode in (2, 3):
                for r in range(self.rows):
                    g[r] = [_Cell(" ", False) for _ in range(self.cols)]
        elif final == "K":
            mode = self._parse_params(clean_body, 0)[0]
            row = self._grid[self._cursor_row]
            if mode == 0:
                for c in range(self._cursor_col, self.cols):
                    row[c] = _Cell(" ", False)
            elif mode == 1:
                for c in range(min(self.cols, self._cursor_col + 1)):
                    row[c] = _Cell(" ", False)
            elif mode == 2:
                self._grid[self._cursor_row] = [
                    _Cell(" ", False) for _ in range(self.cols)
                ]
        elif final == "L":
            n = max(1, self._parse_params(clean_body, 1)[0])
            for _ in range(n):
                if self._cursor_row < self.rows:
                    self._grid.insert(
                        self._cursor_row, [_Cell(" ", False) for _ in range(self.cols)]
                    )
                    self._grid.pop()
        elif final == "M":
            n = max(1, self._parse_params(clean_body, 1)[0])
            for _ in range(n):
                if self._cursor_row < self.rows:
                    self._grid.pop(self._cursor_row)
                    self._grid.append([_Cell(" ", False) for _ in range(self.cols)])
        elif final == "s":
            self._saved_cursor = (self._cursor_row, self._cursor_col)
        elif final == "u":
            self._cursor_row = min(self._saved_cursor[0], self.rows - 1)
            self._cursor_col = min(self._saved_cursor[1], self.cols - 1)
            self._wrap_pending = False
        elif final == "n":
            code = self._parse_params(clean_body, 0)[0]
            if code == 6:
                reply = f"\x1b[{self._cursor_row + 1};{self._cursor_col + 1}R".encode(
                    "ascii"
                )
                self._pending_replies.append(reply)
            elif code == 5:
                self._pending_replies.append(b"\x1b[0n")

    def pop_replies(self) -> list[bytes]:
        if not self._pending_replies:
            return []
        out = list(self._pending_replies)
        self._pending_replies.clear()
        return out

    def lines(self) -> list[str]:
        result: list[str] = []
        for row in self._grid:
            chars = [cell.ch for cell in row if not cell.cont]
            result.append("".join(chars).rstrip())
        return result

    def text(self) -> str:
        lines = self.lines()
        while lines and lines[-1] == "":
            lines.pop()
        return "\n".join(lines)

    def contains(self, needle: str) -> bool:
        return needle in self.text()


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
        winsize = struct.pack("HHHH", self.rows, self.cols, 0, 0)
        fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, winsize)
        fcntl.ioctl(master_fd, termios.TIOCSWINSZ, winsize)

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
        try:
            proc = subprocess.Popen[bytes](
                self.argv, cwd=self.cwd, env=self.env, close_fds=True, **stdio
            )
        except Exception:
            os.close(slave_fd)
            os.close(master_fd)
            raise

        os.close(slave_fd)
        if proc.stdout is not None:
            out_fd = proc.stdout.fileno()
            fcntl.fcntl(
                out_fd,
                fcntl.F_SETFL,
                fcntl.fcntl(out_fd, fcntl.F_GETFL) | os.O_NONBLOCK,
            )
        # Set master_fd non-blocking for responsive select/read
        flags = fcntl.fcntl(master_fd, fcntl.F_GETFL)
        fcntl.fcntl(master_fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)
        self._master_fd = master_fd
        self._pty_eof = False
        self._stdout_eof = proc.stdout is None
        self._proc = proc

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
