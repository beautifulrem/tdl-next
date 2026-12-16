"""Feature F15 (Tier 2): Strict HTTPS proxy TLS rejection, auth errors, unreachable endpoints, reconnect timeout."""

from __future__ import annotations

import socket
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import (
    FaultRule,
    MockHttpProxyServer,
    MockSocks5Server,
    MultiDcMockCluster,
)
from helpers_cluster import (
    authenticated_cluster,
    bootstrap_authenticated_cluster,
    free_tcp_port,
    seed_file,
)
from helpers_state import assert_no_secrets_in_tree

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def _closed_udp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def test_f15_t2_https_proxy_strict_tls_rejects_self_signed_cert(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with (
        MultiDcMockCluster() as cluster,
        MockHttpProxyServer(
            auth_credentials=("pxu", "pxsecret99"), use_tls=True
        ) as https_proxy,
    ):
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        seed_file(
            cluster,
            dc_id=1,
            file_id=15201,
            file_name="tls_reject.bin",
            size=4096,
            msg_id=11,
        )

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


@pytest.mark.parametrize(
    "server", [MockSocks5Server, MockHttpProxyServer], ids=["socks5", "http-407"]
)
def test_f15_t2_proxy_auth_failure_is_rejected(
    runner: TdlRunner, sandbox: Sandbox, server
) -> None:
    with (
        authenticated_cluster(runner, pty=True) as (cluster, env),
        server(auth_credentials=("alice", "correct")) as proxy,
    ):
        seed_file(cluster, file_id=15202, file_name="bad_auth.bin", size=4096)
        dest = sandbox.workdir / "rejected"
        dest.mkdir()
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "--proxy",
                proxy.url.replace(":correct@", ":wrong@"),
                "--reconnect-timeout",
                "2s",
                "-d",
                str(dest),
            ],
            env=env,
            timeout=15,
        ).assert_exit(4)
        if isinstance(proxy, MockSocks5Server):
            assert ("alice", "wrong", False) in proxy.auth_attempts
        assert not proxy.accepted_targets
        assert not list(dest.iterdir())


def test_f15_t2_unreachable_proxy_and_unsupported_scheme_fail_fast(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    closed_port = free_tcp_port()
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        seed_file(
            cluster,
            dc_id=1,
            file_id=15204,
            file_name="unreach.bin",
            size=4096,
            msg_id=11,
        )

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
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    closed_udp = _closed_udp_port()
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        seed_file(
            cluster,
            dc_id=1,
            file_id=15205,
            file_name="ntp_unreach.bin",
            size=4096,
            msg_id=11,
        )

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
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        seed_file(
            cluster,
            dc_id=1,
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
        assert not [
            p for p in dl_dir.iterdir() if p.is_file() and not p.name.endswith(".part")
        ]
