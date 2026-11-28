"""Tier 5: --reconnect-timeout bounds TCP tarpits on MTProto and proxy sockets."""

from __future__ import annotations

import socket
import threading
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import MultiDcMockCluster
from helpers_m2 import seed_authenticated_env, seed_mock_media

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier5


@contextmanager
def _tcp_tarpit() -> Iterator[int]:
    """Accept TCP sockets, read/write nothing, and keep them open until closed."""
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(16)
    srv.settimeout(0.2)
    port = int(srv.getsockname()[1])
    stop = threading.Event()
    held: list[socket.socket] = []

    def _accept_loop() -> None:
        while not stop.is_set():
            try:
                conn, _ = srv.accept()
                held.append(conn)
            except TimeoutError:
                continue
            except OSError:
                break

    thread = threading.Thread(target=_accept_loop, daemon=True)
    thread.start()
    try:
        yield port
    finally:
        stop.set()
        try:
            srv.close()
        except OSError:
            pass
        thread.join(timeout=2.0)
        for c in held:
            try:
                c.close()
            except OSError:
                pass


def test_t5_reconnect_timeout_aborts_direct_mtproto_tarpit(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster, _tcp_tarpit() as tarpit_port:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        env["TDL_MTPROTO_ENDPOINT"] = f"127.0.0.1:{tarpit_port}"

        res = runner.run(
            ["chat", "ls", "--reconnect-timeout", "1s"],
            env=env,
            timeout=6.0,
        )
        assert res.returncode != 0
        assert res.duration_s <= 4.0, f"MTProto tarpit took {res.duration_s:.2f}s"
        assert "panicked at" not in (res.stdout + res.stderr).lower()


@pytest.mark.parametrize("scheme", ["http", "socks5"])
def test_t5_reconnect_timeout_aborts_proxy_tarpit(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
    scheme: str,
) -> None:
    with MultiDcMockCluster() as cluster, _tcp_tarpit() as tarpit_port:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(cluster, file_id=50501, file_name="tarpit.bin", size=4096, msg_id=11)

        dl_dir = sandbox.workdir / f"dl_tarpit_{scheme}"
        dl_dir.mkdir(parents=True, exist_ok=True)
        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "--proxy",
                f"{scheme}://127.0.0.1:{tarpit_port}",
                "--reconnect-timeout",
                "1s",
                "-d",
                str(dl_dir),
            ],
            env=env,
            timeout=6.0,
        )
        assert res.returncode != 0
        assert res.duration_s <= 4.0, f"{scheme} proxy tarpit took {res.duration_s:.2f}s"
        assert list(dl_dir.iterdir()) == []
        assert "panicked at" not in (res.stdout + res.stderr).lower()
