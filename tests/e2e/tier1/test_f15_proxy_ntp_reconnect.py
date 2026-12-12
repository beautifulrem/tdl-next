"""Feature F15 (Tier 1) covers proxy tunneling, NTP offset measurement and reconnects."""

from __future__ import annotations

import hashlib
import re
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import (
    MockHttpProxyServer,
    MockNtpServer,
    MockSocks5Server,
    MultiDcMockCluster,
)
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_state import seed_mock_media

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f15_t1_socks5_no_auth_proxy_tunnels_mtproto_download(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster, MockSocks5Server() as socks:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=15101,
            file_name="socks_noauth.bin",
            size=8192,
            seed=71,
            msg_id=11,
        )

        dl_dir = sandbox.workdir / "dl_socks_noauth"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "--proxy",
                socks.url,
                "-d",
                str(dl_dir),
            ],
            env=env,
        ).assert_ok()

        files = [p for p in dl_dir.iterdir() if p.is_file()]
        assert len(files) == 1
        assert hashlib.sha256(files[0].read_bytes()).hexdigest() == sha_expected
        assert len(socks.accepted_targets) >= 1


def test_f15_t1_socks5_authenticated_proxy_tunnels_mtproto_download(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with (
        MultiDcMockCluster() as cluster,
        MockSocks5Server(auth_credentials=("tdluser", "tdlpass")) as socks,
    ):
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=15102,
            file_name="socks_auth.bin",
            size=8192,
            seed=72,
            msg_id=11,
        )

        dl_dir = sandbox.workdir / "dl_socks_auth"
        dl_dir.mkdir(parents=True, exist_ok=True)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "--proxy",
                socks.url,
                "-d",
                str(dl_dir),
            ],
            env=env,
        ).assert_ok()

        files = [p for p in dl_dir.iterdir() if p.is_file()]
        assert len(files) == 1
        assert hashlib.sha256(files[0].read_bytes()).hexdigest() == sha_expected
        assert ("tdluser", "tdlpass", True) in socks.auth_attempts
        assert len(socks.accepted_targets) >= 1


def test_f15_t1_http_connect_proxy_with_basic_auth_and_env_var(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with (
        MultiDcMockCluster() as cluster,
        MockHttpProxyServer(auth_credentials=("u1", "p1"), use_tls=False) as http_proxy,
    ):
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=15103,
            file_name="http_proxy.bin",
            size=8192,
            seed=73,
            msg_id=11,
        )

        dl_dir_flag = sandbox.workdir / "dl_http_flag"
        dl_dir_flag.mkdir(parents=True, exist_ok=True)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "--proxy",
                http_proxy.url,
                "-d",
                str(dl_dir_flag),
            ],
            env=env,
        ).assert_ok()
        assert len(http_proxy.accepted_targets) >= 1
        files1 = [p for p in dl_dir_flag.iterdir() if p.is_file()]
        assert len(files1) == 1
        assert hashlib.sha256(files1[0].read_bytes()).hexdigest() == sha_expected

        before = len(http_proxy.accepted_targets)
        dl_dir_env = sandbox.workdir / "dl_http_env"
        dl_dir_env.mkdir(parents=True, exist_ok=True)
        env_with_proxy = {**env, "TDLN_PROXY": http_proxy.url}
        runner.run(
            ["dl", "-u", "https://t.me/testchannel/11", "-d", str(dl_dir_env)],
            env=env_with_proxy,
        ).assert_ok()
        assert len(http_proxy.accepted_targets) > before
        files2 = [p for p in dl_dir_env.iterdir() if p.is_file()]
        assert len(files2) == 1
        assert hashlib.sha256(files2[0].read_bytes()).hexdigest() == sha_expected


def test_f15_t1_ntp_reports_measured_offset_in_debug_output(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster, MockNtpServer(clock_skew_seconds=5.0) as ntp:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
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
        assert hashlib.sha256(files[0].read_bytes()).hexdigest() == sha_expected


def test_f15_t1_reconnect_timeout_recovers_from_single_transient_disconnect(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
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
        assert hashlib.sha256(files[0].read_bytes()).hexdigest() == sha_expected


def test_f15_t1_unreachable_proxy_error_names_endpoint_without_credentials(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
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
