from __future__ import annotations

import fcntl
import os
import pty
import re
import select
import struct
import subprocess
import termios
import time
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

from harness.fixtures import make_deterministic_bytes
from harness.mock_dc_client import (
    MockChannel,
    MockMessage,
    MultiDcMockCluster,
)
from harness.pty_driver import PtySession, VirtualScreen
from helpers_cluster import free_tcp_port, seed_file

if TYPE_CHECKING:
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
    msg_id: int
    file_id: int
    file_name: str
    url: str
    size: int
    sha256: str
    dc_id: int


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


def find_unused_localhost_port() -> int:
    return free_tcp_port()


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
                msg_id=msg_id,
                file_id=file_id,
                file_name=file_name,
                url=f"https://t.me/{username}/{msg_id}",
                size=size,
                sha256=sha,
                dc_id=dc_id,
            )
        )
    return seeded


def provision_mock_session(
    runner: TdlRunner,
    sandbox: Sandbox,
    cluster: MultiDcMockCluster | None = None,
    *,
    namespace: str = "default",
    namespaces: Sequence[str] | None = None,
    seed_base: int = 100,
) -> dict[str, bytes]:
    """Provision native SQLite sessions via `tdl login -T code` (keyring disabled)."""
    del sandbox
    if cluster is None:
        with MultiDcMockCluster() as temp_cluster:
            return provision_mock_session(
                runner,
                runner.sandbox,
                temp_cluster,
                namespace=namespace,
                namespaces=namespaces,
                seed_base=seed_base,
            )

    ns_list = tuple(namespaces) if namespaces is not None else (namespace,)
    auth_keys_by_ns: dict[str, bytes] = {}
    code = cluster.state.expected_phone_code
    raw_phone = cluster.state.self_user.phone.lstrip("+") or "8613858528382"
    phone = f"+{raw_phone}"

    for idx, ns in enumerate(ns_list):
        before_ids = set(cluster.state.auth_keys.keys())
        env = cluster.dc_map_env()
        env["DBUS_SESSION_BUS_ADDRESS"] = ""
        args = ["login", "-T", "code"]
        if ns != "default":
            args = ["-n", ns, *args]
            env["TDLN_NS"] = ns

        runner.run(
            args,
            input_text=f"{phone}\n{code}\n",
            env=env,
            timeout=20.0,
            check=True,
        )

        after_keys = cluster.state.auth_keys
        new_ids = [kid for kid in after_keys if kid not in before_ids]
        if new_ids:
            auth_keys_by_ns[ns] = after_keys[new_ids[0]]
        elif after_keys:
            auth_keys_by_ns[ns] = next(iter(after_keys.values()))
        else:
            auth_keys_by_ns[ns] = make_deterministic_bytes(256, seed=seed_base + idx)

    return auth_keys_by_ns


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
        if any(e.rpc_name == rpc_name for e in cluster.state.audit_log):
            return True
        if pty_sess is not None:
            pty_sess.drain(idle_ms=40.0, max_s=0.08)
        else:
            time.sleep(0.03)
    return False


def run_split_stdout_stderr_pty(
    tdl_bin: Path,
    sandbox: Sandbox,
    args: Sequence[str],
    env: Mapping[str, str],
    *,
    timeout: float = 25.0,
) -> tuple[int, str, bytes, VirtualScreen, bool]:
    """Run `tdl_bin` with piped stdout and a 100x24 PTY attached to stderr."""
    master_fd, slave_fd = pty.openpty()
    winsize = struct.pack("HHHH", 24, 100, 0, 0)
    fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, winsize)
    fcntl.ioctl(master_fd, termios.TIOCSWINSZ, winsize)
    flags = fcntl.fcntl(master_fd, fcntl.F_GETFL)
    fcntl.fcntl(master_fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)

    screen = VirtualScreen(cols=100, rows=24)
    stderr_raw = bytearray()
    stdout_chunks: list[bytes] = []
    proc: subprocess.Popen[bytes] | None = None
    termios_restored = False

    try:
        proc = subprocess.Popen(
            [str(tdl_bin), *args],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=slave_fd,
            cwd=str(sandbox.workdir),
            env=dict(env),
            close_fds=True,
        )
        os.close(slave_fd)
        slave_fd = -1
        assert proc.stdout is not None
        stdout_fd = proc.stdout.fileno()
        sflags = fcntl.fcntl(stdout_fd, fcntl.F_GETFL)
        fcntl.fcntl(stdout_fd, fcntl.F_SETFL, sflags | os.O_NONBLOCK)

        deadline = time.monotonic() + timeout
        stdout_open = True
        pty_open = True
        while proc.poll() is None or stdout_open:
            if time.monotonic() >= deadline:
                proc.kill()
                raise TimeoutError("Timed out waiting for split stdout/stderr-PTY download")
            watch: list[int] = []
            if pty_open:
                watch.append(master_fd)
            if stdout_open:
                watch.append(stdout_fd)
            if not watch:
                break
            rlist, _, _ = select.select(watch, [], [], 0.05)
            if pty_open and master_fd in rlist:
                try:
                    chunk = os.read(master_fd, 65536)
                    if chunk:
                        stderr_raw.extend(chunk)
                        screen.feed(chunk)
                        for reply in screen.pop_replies():
                            try:
                                os.write(master_fd, reply)
                            except OSError:
                                break
                    else:
                        pty_open = False
                except BlockingIOError:
                    pass
                except OSError:
                    pty_open = False
            if stdout_open and stdout_fd in rlist:
                try:
                    chunk = os.read(stdout_fd, 65536)
                    if chunk:
                        stdout_chunks.append(chunk)
                    else:
                        stdout_open = False
                except BlockingIOError:
                    pass
                except OSError:
                    stdout_open = False

        while True:
            try:
                rem = os.read(master_fd, 65536)
            except (BlockingIOError, OSError):
                break
            if not rem:
                break
            stderr_raw.extend(rem)
            screen.feed(rem)

        while stdout_open:
            try:
                rem_out = os.read(stdout_fd, 65536)
            except (BlockingIOError, OSError):
                break
            if not rem_out:
                stdout_open = False
                break
            stdout_chunks.append(rem_out)

        rc = proc.wait(timeout=5.0)
        iflag, oflag, _cflag, lflag = termios.tcgetattr(master_fd)[:4]
        required_lflag = termios.ICANON | termios.ECHO | termios.ISIG
        termios_restored = (
            (lflag & required_lflag) == required_lflag
            and (oflag & termios.OPOST) == termios.OPOST
            and (iflag & termios.ICRNL) == termios.ICRNL
        )
    finally:
        if slave_fd >= 0:
            os.close(slave_fd)
        os.close(master_fd)
        if proc is not None and proc.stdout is not None:
            proc.stdout.close()

    stdout_text = b"".join(stdout_chunks).decode("utf-8", errors="replace")
    return rc, stdout_text, bytes(stderr_raw), screen, termios_restored

