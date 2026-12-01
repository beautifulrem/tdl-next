"""Feature F15 (Tier 2): Strict HTTPS proxy TLS rejection, auth errors, unreachable endpoints, reconnect timeout."""

from __future__ import annotations

import socket
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import (
    FaultRule,
    MockHttpProxyServer,
    MockSocks5Server,
    MultiDcMockCluster,
)
from helpers_state import assert_no_secrets_in_tree, seed_authenticated_env, seed_mock_media

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def _closed_tcp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _closed_udp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def test_f15_t2_https_proxy_strict_tls_rejects_self_signed_cert(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with (
        MultiDcMockCluster() as cluster,
        MockHttpProxyServer(auth_credentials=("pxu", "pxsecret99"), use_tls=True) as https_proxy,
    ):
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(cluster, file_id=15201, file_name="tls_reject.bin", size=4096, msg_id=11)

        dl_dir = sandbox.workdir / "dl_tls_reject"
        dl_dir.mkdir(parents=True, exist_ok=True)
        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "--proxy",
                https_proxy.url,
                "--reconnect-timeout",
                "3s",
                "-d",
                str(dl_dir),
            ],
            env=env,
            timeout=15.0,
        )
        assert res.returncode != 0
        assert len(https_proxy.accepted_targets) == 0
        assert list(dl_dir.iterdir()) == []
        assert "panicked at" not in (res.stdout + res.stderr).lower()
        assert "pxsecret99" not in res.stdout
        assert "pxsecret99" not in res.stderr

    assert_no_secrets_in_tree(sandbox.root, ["pxsecret99"])


def test_f15_t2_socks5_auth_failure_rejected_cleanly(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with (
        MultiDcMockCluster() as cluster,
        MockSocks5Server(auth_credentials=("alice", "correct")) as socks,
    ):
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(cluster, file_id=15202, file_name="socks_bad_auth.bin", size=4096, msg_id=11)

        bad_url = f"socks5://alice:wrong@127.0.0.1:{socks.port}"
        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "--proxy",
                bad_url,
                "--reconnect-timeout",
                "2s",
                "-d",
                str(sandbox.workdir / "dl_socks_bad"),
            ],
            env=env,
            timeout=15.0,
        )
        assert res.returncode != 0
        assert ("alice", "wrong", False) in socks.auth_attempts
        assert len(socks.accepted_targets) == 0


def test_f15_t2_http_connect_proxy_407_auth_failure_rejected(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with (
        MultiDcMockCluster() as cluster,
        MockHttpProxyServer(auth_credentials=("u1", "secret"), use_tls=False) as http_proxy,
    ):
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(cluster, file_id=15203, file_name="http_407.bin", size=4096, msg_id=11)

        bad_url = f"http://u1:badpass@127.0.0.1:{http_proxy.port}"
        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "--proxy",
                bad_url,
                "--reconnect-timeout",
                "2s",
                "-d",
                str(sandbox.workdir / "dl_http_407"),
            ],
            env=env,
            timeout=15.0,
        )
        assert res.returncode != 0
        assert len(http_proxy.accepted_targets) == 0


def test_f15_t2_unreachable_proxy_and_unsupported_scheme_fail_fast(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    closed_port = _closed_tcp_port()
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(cluster, file_id=15204, file_name="unreach.bin", size=4096, msg_id=11)

        for proxy_url in (
            f"socks5://127.0.0.1:{closed_port}",
            f"ftp://127.0.0.1:{closed_port}",
        ):
            res = runner.run(
                [
                    "dl",
                    "-u",
                    "https://t.me/testchannel/11",
                    "--proxy",
                    proxy_url,
                    "--reconnect-timeout",
                    "2s",
                    "-d",
                    str(sandbox.workdir / "dl_unreach"),
                ],
                env=env,
                timeout=12.0,
            )
            assert res.returncode != 0, f"Expected failure for proxy {proxy_url!r}"
            assert res.duration_s <= 10.0
            assert "panicked at" not in (res.stdout + res.stderr).lower()


def test_f15_t2_unreachable_ntp_server_fails_without_hanging(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    closed_udp = _closed_udp_port()
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(cluster, file_id=15205, file_name="ntp_unreach.bin", size=4096, msg_id=11)

        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "--ntp",
                f"127.0.0.1:{closed_udp}",
                "--reconnect-timeout",
                "2s",
                "-d",
                str(sandbox.workdir / "dl_ntp_fail"),
            ],
            env=env,
            timeout=15.0,
        )
        assert res.returncode != 0
        assert "panicked at" not in (res.stdout + res.stderr).lower()


def test_f15_t2_reconnect_timeout_expires_on_persistent_stall_or_disconnect(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        seed_mock_media(
            cluster,
            file_id=15206,
            file_name="stall_forever.bin",
            size=1024 * 1024,
            msg_id=11,
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="tcp_reset",
                remaining=None,
            )
        )

        dl_dir = sandbox.workdir / "dl_timeout"
        dl_dir.mkdir(parents=True, exist_ok=True)
        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "--reconnect-timeout",
                "2s",
                "-d",
                str(dl_dir),
            ],
            env=env,
            timeout=20.0,
        )
        assert res.returncode != 0
        assert res.duration_s <= 15.0
        assert "panicked at" not in (res.stdout + res.stderr).lower()
        assert not [p for p in dl_dir.iterdir() if p.is_file() and not p.name.endswith(".part")]
