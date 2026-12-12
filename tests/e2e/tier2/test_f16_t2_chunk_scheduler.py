from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f16_t2_flood_wait_recovers_and_succeeds(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """FLOOD_WAIT_1 on upload.getFile honors wait/backoff and completes with valid SHA-256."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=16101,
            dc_id=2,
            size=512 * 1024,
            seed=110,
            file_name="fw.bin",
        )
        cluster.faults.inject_flood_wait("upload.getFile", seconds=1, times=1)

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            timeout=20.0,
            check=True,
        )

        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert any("FLOOD_WAIT_1" in item for item in cluster.faults.triggered_history)


def test_f16_t2_flood_premium_wait_recovers(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """FLOOD_PREMIUM_WAIT_1 is honored without bypass and completes with valid SHA-256."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=16102,
            dc_id=2,
            size=512 * 1024,
            seed=111,
            file_name="fpw.bin",
        )
        cluster.faults.inject_flood_premium_wait("upload.getFile", seconds=1, times=1)

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            timeout=20.0,
            check=True,
        )

        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert any(
            "FLOOD_PREMIUM_WAIT_1" in item for item in cluster.faults.triggered_history
        )


def test_f16_t2_retry_exhaustion_exits_nonzero(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Permanent RPC failure exhausts retries, exits non-zero, and never finalizes output."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=16105,
            dc_id=2,
            size=256 * 1024,
            seed=114,
            file_name="exhaust.bin",
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=500,
                error_message="RPC_CALL_FAIL",
                remaining=None,
            )
        )

        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-d",
                str(out_dir),
                "--reconnect-timeout",
                "2s",
            ],
            env=env,
            timeout=20.0,
        )

        assert res.returncode != 0
        assert not non_part_files(out_dir, recursive=False)
