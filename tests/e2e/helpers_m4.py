from __future__ import annotations

import hashlib
import re
import socket
import struct
import time
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import TYPE_CHECKING

from harness.fixtures import (
    build_gotd_session_json,
    make_deterministic_bytes,
    write_backup_tdl,
)
from harness.mock_mtproto import MockChannel, MockFile, MockMessage, MultiDcMockCluster
from harness.pty_driver import PtySession

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

_ANSI_CSI_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
_ANSI_OSC_RE = re.compile(r"\x1b\].*?(?:\x07|\x1b\\)", re.DOTALL)
_SGR_SEQ_RE = re.compile(r"\x1b\[([0-9:;]*)m")
_INLINE_REDRAW_ANSI_RE = re.compile(
    r"\x1b\[(?:[0-9;]*[ABCDEFGHJKf]|\?(?:25|47|1047|1049)[hl])"
)

KEY_CTRL_L = b"\x0c"
KEY_CTRL_Q = b"\x11"
KEY_F1 = b"\x1bOP"
KEY_F2 = b"\x1bOQ"
KEY_F3 = b"\x1bOR"
KEY_F4 = b"\x1bOS"
KEY_F5 = b"\x1b[15~"
KEY_F6 = b"\x1b[17~"
KEY_F7 = b"\x1b[18~"
KEY_F8 = b"\x1b[19~"
KEY_F9 = b"\x1b[20~"
KEY_F10 = b"\x1b[21~"
KEY_F11 = b"\x1b[23~"
KEY_F12 = b"\x1b[24~"


@dataclass(frozen=True)
class SeededFile:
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
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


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
) -> list[SeededFile]:
    seeded: list[SeededFile] = []
    for msg_id, file_name, size, seed in specs:
        data = make_deterministic_bytes(size, seed=seed)
        sha = hashlib.sha256(data).hexdigest()
        file_id = 10_000 + msg_id + (chat_id * 100)
        mf = MockFile(
            file_id=file_id,
            dc_id=dc_id,
            data=data,
            file_name=file_name,
        )
        cluster.state.register_file(mf, chat_id=chat_id, msg_id=msg_id)
        seeded.append(
            SeededFile(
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


def _cluster_dc_options(cluster: MultiDcMockCluster) -> list[dict[str, object]]:
    opts: list[dict[str, object]] = []
    for (dc_id, media_only), port in sorted(cluster.state.dc_ports.items()):
        flags = 0
        if media_only:
            flags |= 1 << 1
        if dc_id == 203:
            flags |= 1 << 3
        opts.append(
            {
                "Flags": flags,
                "Ipv6": False,
                "MediaOnly": media_only,
                "TcpoOnly": False,
                "Cdn": dc_id == 203,
                "Static": False,
                "ThisPortOnly": False,
                "ID": dc_id,
                "IPAddress": cluster.host,
                "Port": port,
                "Secret": None,
            }
        )
    return opts


def provision_mock_session(
    runner: TdlRunner,
    sandbox: Sandbox,
    cluster: MultiDcMockCluster,
    *,
    namespaces: Sequence[str] = ("default",),
    seed_base: int = 100,
) -> dict[str, bytes]:
    """Register auth keys on the mock cluster and import them via opaque-box `tdl recover`."""
    dc_opts = _cluster_dc_options(cluster)
    meta: dict[str, dict[str, bytes]] = {}
    auth_keys_by_ns: dict[str, bytes] = {}
    for idx, ns in enumerate(namespaces):
        auth_key = make_deterministic_bytes(256, seed=seed_base + idx)
        auth_key_id = struct.unpack("<q", hashlib.sha1(auth_key).digest()[12:20])[0]
        cluster.state.auth_keys[auth_key_id] = auth_key
        cluster.state.authorized_keys.add(auth_key_id)
        sess_bytes = build_gotd_session_json(
            1,
            cluster.dc1_endpoint,
            auth_key,
            dc_options=dc_opts,
        )
        meta[ns] = {
            "app": b"desktop",
            "session": sess_bytes,
        }
        auth_keys_by_ns[ns] = auth_key

    backup_path = sandbox.root / f"provision_{seed_base}.backup.tdl"
    write_backup_tdl(backup_path, meta)
    runner.run(
        ["recover", "-f", str(backup_path)],
        env=cluster.dc_map_env(),
    ).assert_ok()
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
