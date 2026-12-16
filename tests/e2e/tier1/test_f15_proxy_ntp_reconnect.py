"""Feature F15 (Tier 1) covers proxy tunneling, NTP offset measurement and reconnects."""

from __future__ import annotations

import re
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import (
    MockHttpProxyServer,
    MockNtpServer,
    MockSocks5Server,
    MultiDcMockCluster,
)
from helpers_cluster import (
    authenticated_cluster,
    bootstrap_authenticated_cluster,
    seed_file,
    sha256_file,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


@pytest.mark.parametrize(
    ("server", "auth", "via_env"),
    [
        pytest.param(MockSocks5Server, None, False, id="socks5"),
        pytest.param(MockSocks5Server, ("tdluser", "tdlpass"), False, id="socks5-auth"),
        pytest.param(MockHttpProxyServer, ("u1", "p1"), False, id="http-connect-flag"),
        pytest.param(MockHttpProxyServer, ("u1", "p1"), True, id="http-connect-env"),
    ],
)
def test_f15_t1_proxy_tunnels_mtproto_download(
    runner: TdlRunner,
    sandbox: Sandbox,
    server,
    auth: tuple[str, str] | None,
    via_env: bool,
) -> None:
    with (
        authenticated_cluster(runner, pty=True) as (cluster, env),
        server(auth_credentials=auth) as proxy,
    ):
        _, expected = seed_file(
            cluster, file_id=15101, file_name="proxy.bin", size=8192, seed=71
        )
        dest = sandbox.workdir / "proxy"
        dest.mkdir()
        args = ["dl", "-u", "https://t.me/testchannel/11", "-d", str(dest)]
        if via_env:
            env["TDLN_PROXY"] = proxy.url
        else:
            args.extend(["--proxy", proxy.url])
        runner.run(args, env=env).assert_ok()

        (download,) = [path for path in dest.iterdir() if path.is_file()]
        assert sha256_file(download) == expected
        assert proxy.accepted_targets
        if isinstance(proxy, MockSocks5Server) and auth:
            assert (*auth, True) in proxy.auth_attempts


def test_f15_t1_ntp_reports_measured_offset_in_debug_output(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster, MockNtpServer(clock_skew_seconds=5.0) as ntp:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _, sha_expected = seed_file(
            cluster,
            dc_id=1,
            file_id=15104,
            file_name="ntp_probe.bin",
            size=4096,
            seed=74,
            msg_id=11,
        )

        dl_dir = sandbox.workdir / "dl_ntp"
        dl_dir.mkdir(parents=True, exist_ok=True)
        result = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "--ntp",
                ntp.addr,
                "--debug",
                "-d",
                str(dl_dir),
            ],
            env={**env, "RUST_LOG": "tdl_engine=debug"},
        ).assert_ok()

        assert len(ntp.requests_received) >= 1
        measurement = re.search(
            r"measured SNTP clock offset.*offset_ms=(-?\d+)", result.stderr
        )
        assert measurement and int(measurement[1]) > 0, result.stderr
        files = [p for p in dl_dir.iterdir() if p.is_file()]
        assert len(files) == 1
        assert sha256_file(files[0]) == sha_expected


def test_f15_t1_reconnect_timeout_recovers_from_single_transient_disconnect(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, sha_expected = seed_file(
            cluster,
            dc_id=1,
            file_id=15105,
            file_name="reconnect_ok.bin",
            size=1024 * 1024,
            seed=75,
            msg_id=11,
        )
        cluster.faults.inject_tcp_reset("upload.getFile", times=1)

        dl_dir = sandbox.workdir / "dl_reconnect"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "--reconnect-timeout",
                "30s",
                "-d",
                str(dl_dir),
            ],
            env=env,
        ).assert_ok()

        assert any("tcp_reset" in h for h in cluster.faults.triggered_history)
        files = [p for p in dl_dir.iterdir() if p.is_file()]
        assert len(files) == 1
        assert sha256_file(files[0]) == sha_expected


def test_f15_t1_unreachable_proxy_error_names_endpoint_without_credentials(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (_cluster, env):
        res = runner.run(
            [
                "chat",
                "ls",
                "--json",
                "--proxy",
                "socks5://secretuser:secretpass@127.0.0.1:1",
            ],
            env=env,
            check=False,
        )
        assert res.returncode == 4, f"expect exit 4, got {res.returncode}: {res.stderr}"
        assert "via proxy socks5://127.0.0.1:1" in res.stderr, res.stderr
        assert "secretuser" not in res.stderr
        assert "secretpass" not in res.stderr
