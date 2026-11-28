from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def _non_part_files(directory: Path) -> list[Path]:
    return sorted(
        p for p in directory.iterdir() if p.is_file() and not p.name.endswith((".part", ".tmp"))
    )


def test_f16_t2_flood_wait_recovers_and_succeeds(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """FLOOD_WAIT_1 on upload.getFile honors wait/backoff and completes with valid SHA-256."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster, file_id=16101, dc_id=2, size=512 * 1024, seed=110, file_name="fw.bin"
        )
        cluster.faults.inject_flood_wait("upload.getFile", seconds=1, times=1)

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            timeout=20.0,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert any("FLOOD_WAIT_1" in item for item in cluster.faults.triggered_history)


def test_f16_t2_flood_premium_wait_recovers(runner: TdlRunner, sandbox: Sandbox) -> None:
    """FLOOD_PREMIUM_WAIT_1 is honored without bypass and completes with valid SHA-256."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster, file_id=16102, dc_id=2, size=512 * 1024, seed=111, file_name="fpw.bin"
        )
        cluster.faults.inject_flood_premium_wait("upload.getFile", seconds=1, times=1)

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            timeout=20.0,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert any("FLOOD_PREMIUM_WAIT_1" in item for item in cluster.faults.triggered_history)


def test_f16_t2_one_byte_and_1mib_plus_1_boundary(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """1-byte and 1 MiB + 1 byte boundary sizes obey single-1MiB-boundary alignment."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha_1b = seed_file(
            cluster, file_id=16103, dc_id=2, size=1, seed=112, msg_id=11, file_name="one_byte.bin"
        )
        _, sha_1m1 = seed_file(
            cluster,
            file_id=16104,
            dc_id=2,
            size=1_048_577,
            seed=113,
            msg_id=12,
            file_name="one_mib_plus_one.bin",
        )

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "https://t.me/c/2001/12",
                "-d",
                str(out_dir),
            ],
            env=env,
            check=True,
        )

        by_size = {p.stat().st_size: sha256_file(p) for p in _non_part_files(out_dir)}
        assert by_size == {1: sha_1b, 1_048_577: sha_1m1}


def test_f16_t2_retry_exhaustion_exits_nonzero(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Permanent RPC failure exhausts retries, exits non-zero, and never finalizes output."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster, file_id=16105, dc_id=2, size=256 * 1024, seed=114, file_name="exhaust.bin"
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
        assert not _non_part_files(out_dir)


def test_f16_t2_invalid_threads_zero_rejected(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Invalid --threads 0 is rejected cleanly with non-zero exit without panic."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster, file_id=16106, dc_id=2, size=65_536, seed=115, file_name="bad_threads.bin"
        )

        res = runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--threads", "0"],
            env=env,
            timeout=15.0,
        )

        assert res.returncode > 0
        assert not _non_part_files(out_dir)
