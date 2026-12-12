"""Tier 4 Scenario 12: Authenticated SOCKS5 proxy + NTP clock skew + TCP RST reconnect resilience on dl & up."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_media_file
from harness.mock_dc_client import MockNtpServer, MockSocks5Server, MultiDcMockCluster
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    reassemble_uploaded_parts,
    seed_file,
    sha256_bytes,
    sha256_file,
)
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier4


def test_t4_s12_socks5_auth_ntp_skew_and_tcp_rst_resilience_dl_and_up(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S12: SOCKS5(auth) + NTP(+7200s skew) + transient TCP RST during multi-file dl and up."""
    dl_dir = sandbox.workdir / "s12_dl"
    up_dir = sandbox.workdir / "s12_up"
    dl_dir.mkdir(parents=True, exist_ok=True)
    up_dir.mkdir(parents=True, exist_ok=True)

    _, up_sha_a = write_media_file(up_dir / "up_a.bin", 256 * 1024, seed=1211)
    _, up_sha_b = write_media_file(up_dir / "up_b.bin", 128 * 1024, seed=1212)

    with (
        MultiDcMockCluster() as cluster,
        MockSocks5Server(auth_credentials=("proxyu", "proxyp")) as socks,
        MockNtpServer(clock_skew_seconds=7200.0) as ntp,
    ):
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, dl_sha_1 = seed_file(
            cluster,
            file_id=41201,
            dc_id=2,
            size=512 * 1024,
            seed=1201,
            msg_id=11,
            file_name="dl_1.bin",
        )
        _, dl_sha_2 = seed_file(
            cluster,
            file_id=41202,
            dc_id=2,
            size=256 * 1024,
            seed=1202,
            msg_id=12,
            file_name="dl_2.bin",
        )

        # 1. Multi-file download through SOCKS5 + NTP skew + TCP RST on upload.getFile.
        cluster.faults.inject_tcp_reset("upload.getFile", times=1)
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "https://t.me/c/2001/12",
                "--proxy",
                socks.url,
                "--ntp",
                ntp.addr,
                "--reconnect-timeout",
                "20s",
                "-d",
                str(dl_dir),
            ],
            env=env,
            timeout=30.0,
            check=True,
        )

        dl_files = non_part_files(dl_dir)
        assert len(dl_files) == 2
        assert {sha256_file(p) for p in dl_files} == {dl_sha_1, dl_sha_2}
        assert ("proxyu", "proxyp", True) in socks.auth_attempts
        assert len(socks.accepted_targets) >= 1
        assert len(ntp.requests_received) >= 1
        assert any(
            "upload.getFile" in h and "tcp_reset" in h
            for h in cluster.faults.triggered_history
        )

        # 2. Multi-file upload through SOCKS5 + NTP skew + TCP RST on upload.saveFilePart.
        cluster.faults.inject_tcp_reset("upload.saveFilePart", times=1)
        pre_targets = len(socks.accepted_targets)
        pre_ntp = len(ntp.requests_received)

        runner.run(
            [
                "up",
                "-p",
                str(up_dir),
                "-c",
                "testchannel",
                "--proxy",
                socks.url,
                "--ntp",
                ntp.addr,
                "--reconnect-timeout",
                "20s",
            ],
            env=env,
            timeout=30.0,
            check=True,
        )

        assert len(socks.accepted_targets) > pre_targets
        assert len(ntp.requests_received) > pre_ntp
        assert any(
            "upload.saveFilePart" in h and "tcp_reset" in h
            for h in cluster.faults.triggered_history
        )
        uploaded_shas = {
            sha256_bytes(reassemble_uploaded_parts(cluster, fid))
            for fid in cluster.state.uploaded_parts
        }
        assert uploaded_shas == {up_sha_a, up_sha_b}
        assert len(cluster.state.sent_media) == 2
