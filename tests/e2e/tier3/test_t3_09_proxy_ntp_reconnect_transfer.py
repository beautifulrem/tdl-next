"""Tier 3 Pair 9: Proxy (SOCKS5 / HTTPS strict TLS) + NTP Skew + `--reconnect-timeout` + Transfer."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest
from harness.fixtures import write_media_file
from harness.mock_dc_client import MultiDcMockCluster
from harness.mock_net import MockHttpProxyServer, MockNtpServer, MockSocks5Server
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    reassemble_uploaded_parts,
    seed_file,
    sha256_bytes,
    sha256_file,
)
from helpers_m2 import assert_no_secrets_in_tree
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


@pytest.mark.feature("F04", "F15", "F16", "F19", "F20")
def test_t3_socks5_auth_ntp_skew_and_tcp_rst_reconnect_dl_and_up(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """Authenticated SOCKS5 + NTP clock skew + TCP reset reconnect succeed for both `dl` and `up`."""
    dl_dir = sandbox.workdir / "proxy_ntp_dl"
    dl_dir.mkdir(parents=True, exist_ok=True)
    up_path, up_sha = write_media_file(
        sandbox.workdir / "proxy_ntp_up.bin", 512 * 1024, seed=381
    )

    with (
        MultiDcMockCluster() as cluster,
        MockSocks5Server(auth_credentials=("pxuser", "pxpass")) as socks,
        MockNtpServer(clock_skew_seconds=3600.0) as ntp,
    ):
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, dl_sha = seed_file(
            cluster,
            file_id=30901,
            dc_id=2,
            size=512 * 1024,
            seed=380,
            msg_id=11,
            file_name="proxy_dl.bin",
        )
        cluster.faults.inject_tcp_reset("upload.getFile", times=1)
        cluster.faults.inject_tcp_reset("upload.saveFilePart", times=1)

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "--proxy",
                socks.url,
                "--ntp",
                ntp.addr,
                "--reconnect-timeout",
                "15s",
                "-d",
                str(dl_dir),
            ],
            env=env,
            timeout=25.0,
            check=True,
        )
        dl_files = non_part_files(dl_dir)
        assert len(dl_files) == 1
        assert sha256_file(dl_files[0]) == dl_sha

        runner.run(
            [
                "up",
                "-p",
                str(up_path),
                "-c",
                "testchannel",
                "--proxy",
                socks.url,
                "--ntp",
                ntp.addr,
                "--reconnect-timeout",
                "15s",
            ],
            env=env,
            timeout=25.0,
            check=True,
        )
        assert len(cluster.state.sent_media) == 1
        fid = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid)) == up_sha

        assert ("pxuser", "pxpass", True) in socks.auth_attempts
        assert len(socks.accepted_targets) >= 2
        assert len(ntp.requests_received) >= 1
        reset_events = [h for h in cluster.faults.triggered_history if "tcp_reset" in h]
        assert len(reset_events) >= 2


@pytest.mark.feature("F09", "F15", "F19")
def test_t3_https_proxy_self_signed_tls_rejected_during_transfer(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """HTTPS proxy with untrusted self-signed cert is rejected strictly without secret leaks."""
    dl_dir = sandbox.workdir / "https_tls_reject"
    dl_dir.mkdir(parents=True, exist_ok=True)

    with (
        MultiDcMockCluster() as cluster,
        MockHttpProxyServer(use_tls=True) as https_proxy,
    ):
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=30902,
            dc_id=2,
            size=32_768,
            seed=382,
            msg_id=11,
            file_name="tls_fail.bin",
        )

        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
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

        auth_key_hexes = [ak.hex() for ak in cluster.state.auth_keys.values()]
        for ak_hex in auth_key_hexes:
            assert ak_hex not in res.stdout
            assert ak_hex not in res.stderr
        assert_no_secrets_in_tree(sandbox.root, auth_key_hexes)
