from __future__ import annotations

import re
import signal
import time
from collections.abc import Generator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass
from typing import TYPE_CHECKING

from harness.mock_dc_client import (
    MockChannel,
    MockMessage,
    MultiDcMockCluster,
)
from harness.pty_driver import PtySession
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_state import wait_chunks_committed

if TYPE_CHECKING:
    from pathlib import Path

    from conftest import Sandbox
    from harness.cli import TdlRunner

_ANSI_CSI_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
_ANSI_OSC_RE = re.compile(r"\x1b\].*?(?:\x07|\x1b\\)", re.DOTALL)
_SGR_SEQ_RE = re.compile(r"\x1b\[([0-9:;]*)m")
_INLINE_REDRAW_ANSI_RE = re.compile(
    r"\x1b\[(?:[0-9;]*[ABCDEFGHJKf]|\?(?:25|47|1047|1049)[hl])"
)


@dataclass(frozen=True)
class _SeededFile:
    file_name: str
    url: str
    sha256: str

    def download_args(self, out: Path, *flags: str) -> list[str]:
        return [
            "dl",
            *flags,
            "-u",
            self.url,
            "-d",
            str(out),
            "--template",
            "{{ .FileName }}",
        ]

    def assert_downloaded(self, out: Path) -> None:
        dest = out / self.file_name
        assert dest.is_file(), dest
        assert sha256_file(dest) == self.sha256


def login_terminal(
    binary: Path,
    sandbox: Sandbox,
    cluster: MultiDcMockCluster,
    kind: str,
    *,
    size: tuple[int, int] | None = None,
) -> PtySession:
    cols, rows = size or ((80, 40) if kind.lower() == "qr" else (100, 30))
    return PtySession(
        [str(binary), "login", "-T", kind],
        env=sandbox.env(cluster.dc_map_env()),
        cwd=sandbox.workdir,
        cols=cols,
        rows=rows,
    )


def finish_login(session: PtySession, expected: int, *, timeout: float = 15) -> str:
    rc = session.wait(timeout=timeout)
    output = session.raw_output.decode("utf-8", errors="replace")
    assert rc == expected, f"Expected login exit {expected}, got {rc}:\n{output}"
    assert "panicked at" not in output.lower()
    assert session.slave_termios_is_canonical_echo()
    return output


def finish_desktop_import(session: PtySession, *, logout: bool = False) -> str:
    """Confirm the selected fixture and check that the terminal is restored."""
    session.send_key("Enter")
    session.read_until(re.compile(r"logout", re.IGNORECASE), timeout=10)
    session.drain(idle_ms=80, max_s=0.4)
    session.send("y\r" if logout else "n\r")
    return finish_login(session, 0, timeout=10)


def wait_for_inline_success(session: PtySession, timeout: float = 20) -> str:
    rc = session.wait(timeout=timeout)
    raw = session.raw_output.decode("utf-8", errors="replace")
    assert rc == 0, raw
    assert "panicked at" not in raw
    assert "underflow" not in raw.lower()
    assert "overflow" not in raw.lower()
    assert session.screen.showed_cursor_cleanly
    assert session.slave_termios_is_canonical_echo()
    return raw


def make_clean_pty_env(
    sandbox: Sandbox,
    extra: Mapping[str, str] | None = None,
    *,
    keep_no_color: bool = False,
) -> dict[str, str]:
    """Build a sandbox env for PTY tests, popping Sandbox's default NO_COLOR=1 unless requested."""
    env = sandbox.env(extra)
    if not keep_no_color and (extra is None or "NO_COLOR" not in extra):
        env.pop("NO_COLOR", None)
    return env


TUI_VIEWS = ("transfers", "queue", "history", "chats", "network", "accounts")
_ORPHAN_BORDER_CHARS = ("│", "║", "╮", "╯", "┐", "┘", "├", "┤")


def assert_tui_frame(
    pty_sess: PtySession,
    *,
    ready: str | None = None,
    require_view_header: bool = True,
) -> list[str]:
    if ready is not None:
        # A resize can render before the keypress. The splash and view
        # transitions reveal the bottom border after the first text appears.
        pty_sess.read_until(re.escape(ready), on_screen=True)
        pty_sess.read_until(r"╰[─┴]+╯", on_screen=True)
    assert pty_sess.screen.alt_screen_active is True
    lines = pty_sess.screen.lines()
    non_empty = [ln for ln in lines if ln]
    assert len(non_empty) >= 1, "Expected at least 1 non-empty row in TUI frame"
    txt = "\n".join(non_empty)
    assert "\ufffd" not in txt
    assert "panicked at" not in txt
    assert not any(ln.strip() in _ORPHAN_BORDER_CHARS for ln in non_empty), (
        f"Detected orphan wrapped box-drawing border in frame:\n{txt}"
    )
    for ln in non_empty:
        stripped = ln.strip()
        if stripped.startswith("│"):
            assert len(stripped) >= 2 and stripped.endswith("│"), (
                f"Detected truncated/unclosed boxed row in frame:\n{txt}"
            )
    if require_view_header:
        assert any(kw in ln.lower() for ln in non_empty for kw in TUI_VIEWS), (
            f"Expected intact view header/tab on a single row:\n{txt}"
        )
    return lines


def open_cjk_channel_media(tui: PtySession, filename: str) -> None:
    """Open the seeded CJK channel and wait for the lazy media response."""
    tui.send_key("4")
    assert_tui_frame(tui, ready="日本語テスト")
    # A slow response can arrive after a blind "j" has selected another chat.
    tui.send("/cjkchannel")
    tui.send_key("Enter")
    assert_tui_frame(tui, ready="╭ Chats 1")
    assert filename not in tui.screen.text()
    tui.send_key("Enter")
    assert_tui_frame(tui, ready=filename)


def assert_tui_tab_cycle(tui: PtySession) -> None:
    # The tab strip alone contains all six names, even if Tab did nothing.
    markers = {
        "queue": "queued_resume.bin",
        "history": "history_done.bin",
        "network": "Throughput",
    }
    frames = set()
    for index, view in enumerate(TUI_VIEWS):
        if index:
            tui.send_key("Tab")
        ready = markers.get(view, f"╭ {view.title()}")
        frame = "\n".join(assert_tui_frame(tui, ready=ready))
        assert view in frame.lower(), frame
        assert frame not in frames, frame
        frames.add(frame)


_TUI_READY_RE = re.compile("|".join(TUI_VIEWS), re.IGNORECASE)


@contextmanager
def open_tui(
    binary: Path,
    sandbox: Sandbox,
    env: Mapping[str, str],
    *args: str,
    cols: int = 100,
    rows: int = 30,
    ready: str | re.Pattern[str] = _TUI_READY_RE,
) -> Generator[PtySession]:
    with PtySession(
        [str(binary), "tui", *args],
        env=env,
        cwd=sandbox.workdir,
        cols=cols,
        rows=rows,
    ) as session:
        session.read_until(ready, timeout=10.0, on_screen=True)
        yield session


def assert_tui_clean_exit(
    pty_sess: PtySession,
    *,
    key: str = "q",
    timeout: float = 5.0,
) -> None:
    """Send quit key to an active TUI PTY session and assert clean alt-screen/cursor/termios restore."""
    pty_sess.send_key(key)
    rc = pty_sess.wait(timeout=timeout)
    assert rc == 0, f"Expected TUI exit code 0, got {rc}"
    assert b"panicked at" not in pty_sess.raw_output
    assert pty_sess.screen.exited_alt_screen_cleanly is True
    assert pty_sess.screen.showed_cursor_cleanly is True
    assert pty_sess.slave_termios_is_canonical_echo() is True


def strip_ansi(text: str) -> str:
    return _ANSI_CSI_RE.sub("", _ANSI_OSC_RE.sub("", text))


def _as_text(data: str | bytes) -> str:
    if isinstance(data, bytes):
        return data.decode("utf-8", errors="replace")
    return data


def has_ansi_csi(data: str | bytes) -> bool:
    return _ANSI_CSI_RE.search(_as_text(data)) is not None


def _is_basic_sgr_color_code(code: int) -> bool:
    return (
        (30 <= code <= 37)
        or (40 <= code <= 47)
        or (90 <= code <= 97)
        or (100 <= code <= 107)
    )


def _sgr_params_have_color(params: str, *, high_color_only: bool = False) -> bool:
    if not params:
        return False
    parts = params.split(";")
    i = 0
    n = len(parts)
    while i < n:
        token = parts[i]
        if ":" in token:
            sub = [int(s) if s else 0 for s in token.split(":")]
            head = sub[0]
            if head in (38, 48) and len(sub) >= 2:
                if (sub[1] == 5 and len(sub) >= 3) or (sub[1] == 2 and len(sub) >= 5):
                    return True
            elif not high_color_only and _is_basic_sgr_color_code(head):
                return True
            i += 1
            continue

        code = int(token) if token else 0
        if not high_color_only and _is_basic_sgr_color_code(code):
            return True
        if code in (38, 48) and i + 1 < n and parts[i + 1].isdigit():
            mode = int(parts[i + 1])
            if mode == 5 and i + 2 < n:
                return True
            if mode == 2 and i + 4 < n:
                return True
        i += 1
    return False


def has_sgr_color(raw: bytes) -> bool:
    text = _as_text(raw)
    return any(_sgr_params_have_color(m.group(1)) for m in _SGR_SEQ_RE.finditer(text))


def has_high_color_sgr(raw: bytes) -> bool:
    text = _as_text(raw)
    return any(
        _sgr_params_have_color(m.group(1), high_color_only=True)
        for m in _SGR_SEQ_RE.finditer(text)
    )


def has_inline_redraw_ansi(data: str | bytes) -> bool:
    return _INLINE_REDRAW_ANSI_RE.search(_as_text(data)) is not None


def sgr_mouse_click(col_1based: int, row_1based: int, button: int = 0) -> bytes:
    return (
        f"\x1b[<{button};{col_1based};{row_1based}M"
        f"\x1b[<{button};{col_1based};{row_1based}m"
    ).encode("ascii")


def sgr_mouse_scroll(col_1based: int, row_1based: int, *, down: bool = True) -> bytes:
    button = 65 if down else 64
    return f"\x1b[<{button};{col_1based};{row_1based}M".encode("ascii")


def seed_m4_channels(cluster: MultiDcMockCluster) -> None:
    """Ensure channels 2001 (default CJK), 2002 (CJK megagroup), and 2003 (forum) exist."""
    self_user = cluster.state.self_user
    if 2002 not in cluster.state.channels:
        ch2 = MockChannel(
            id=2002,
            access_hash=333344445555,
            title="日本語テスト_한국어_資料",
            username="cjkchannel",
            megagroup=True,
            broadcast=False,
            participants=[self_user],
        )
        cluster.state.channels[ch2.id] = ch2
        cluster.state.messages[ch2.id] = [
            MockMessage(
                id=1,
                peer_channel_id=ch2.id,
                peer_user_id=None,
                date=1700000200,
                text="CJK channel initial message",
            )
        ]

    if 2003 not in cluster.state.channels:
        ch3 = MockChannel(
            id=2003,
            access_hash=444455556666,
            title="Forum Topic Channel",
            username="forumchannel",
            megagroup=True,
            broadcast=False,
            forum=True,
            participants=[self_user],
        )
        cluster.state.channels[ch3.id] = ch3
        cluster.state.messages[ch3.id] = [
            MockMessage(
                id=1,
                peer_channel_id=ch3.id,
                peer_user_id=None,
                date=1700000300,
                text="Forum channel initial topic",
            )
        ]


def seed_download_files(
    cluster: MultiDcMockCluster,
    specs: Sequence[tuple[int, str, int, int]],
    *,
    chat_id: int = 2001,
    username: str = "testchannel",
    dc_id: int = 2,
) -> list[_SeededFile]:
    seeded: list[_SeededFile] = []
    for msg_id, file_name, size, seed in specs:
        file_id = 10_000 + msg_id + (chat_id * 100)
        _mf, sha = seed_file(
            cluster,
            file_id=file_id,
            dc_id=dc_id,
            size=size,
            seed=seed,
            file_name=file_name,
            chat_id=chat_id,
            msg_id=msg_id,
        )
        seeded.append(
            _SeededFile(
                file_name=file_name,
                url=f"https://t.me/{username}/{msg_id}",
                sha256=sha,
            )
        )
    return seeded


def seed_tui_transfers(
    runner: TdlRunner, cluster: MultiDcMockCluster, out: Path, *, seed: int
) -> None:
    """Populate History and Queue, interrupting the second download before its first chunk."""
    done, pending = seed_download_files(
        cluster,
        [
            (11, "history_done.bin", 64 * 1024, seed),
            (12, "queued_resume.bin", 2 * 1024 * 1024, seed + 1),
        ],
    )
    for ns in ("default", "work"):
        bootstrap_authenticated_cluster(runner, cluster, ns=ns)
    env = cluster.dc_map_env()
    runner.run(["dl", "-u", done.url, "-d", str(out)], env=env).assert_ok()
    cluster.clear_audit()
    cluster.faults.inject_stall("upload.getFile", stall_seconds=15, times=None)
    try:
        proc = runner.spawn(["dl", "-u", pending.url, "-d", str(out)], env=env)
        try:
            assert wait_for_cluster_rpc(cluster, "upload.getFile")
            wait_chunks_committed(runner.sandbox, out, min_bytes=0)
        finally:
            result = runner.collect(proc, sig=signal.SIGKILL, timeout=5.0)
        result.assert_exit(-signal.SIGKILL)
        assert wait_chunks_committed(runner.sandbox, out, min_bytes=0) == 0
    finally:
        cluster.faults.clear()


def wait_for_cluster_rpc(
    cluster: MultiDcMockCluster,
    rpc_name: str,
    *,
    pty_sess: PtySession | None = None,
    timeout: float = 10.0,
) -> bool:
    """Wait until `rpc_name` appears in cluster audit log, pumping PTY DSR if provided."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if rpc_name in cluster.state.rpc_names:
            return True
        if pty_sess is not None:
            pty_sess.drain(idle_ms=40.0, max_s=0.08)
        else:
            time.sleep(0.03)
    return False
