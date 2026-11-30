from __future__ import annotations

import signal
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def _non_part_files(directory: Path) -> list[Path]:
    return sorted(
        p for p in directory.iterdir() if p.is_file() and not p.name.endswith((".part", ".tmp"))
    )


def test_f04_t2_takeout_init_error_no_deadlock(runner: TdlRunner, sandbox: Sandbox) -> None:
    """Takeout RPC failure must not self-deadlock the DC pool (Go dcpool.go regression)."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(cluster, file_id=4101, dc_id=2, size=65_536, seed=101, file_name="to_err.bin")
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="account.initTakeoutSession",
                action="rpc_error",
                error_code=400,
                error_message="TAKEOUT_INVALID",
                remaining=None,
            )
        )

        res = runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--takeout"],
            env=env,
            timeout=15.0,
        )

        assert res.returncode != 0
        assert not _non_part_files(out_dir)


def test_f04_t2_pool_1_still_isolates_rpc_from_media(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Even with --pool 1, media transfers use an isolated media session_id separate from RPC."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster, file_id=4102, dc_id=2, size=1024 * 1024, seed=102, file_name="pool1.bin"
        )
        cluster.state.audit_log.clear()

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--pool", "1", "-t", "1"],
            env=env,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert len(cluster.state.media_session_ids(dc_id=2)) == 1
        assert cluster.state.has_isolated_media_sessions()


def test_f04_t2_pool_zero_clamped_or_rejected_safely(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """--pool 0 must either clamp safely to >= 1 lane or exit non-zero without panic/unbounded lanes."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster, file_id=4103, dc_id=2, size=256 * 1024, seed=103, file_name="pool0.bin"
        )
        cluster.state.audit_log.clear()

        res = runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--pool", "0"],
            env=env,
            timeout=15.0,
        )

        if res.returncode == 0:
            files = _non_part_files(out_dir)
            assert len(files) == 1
            assert sha256_file(files[0]) == expected_sha
            assert 1 <= len(cluster.state.media_session_ids(dc_id=2)) <= 2
        else:
            assert res.returncode > 0, f"Process terminated abnormally with {res.returncode}"


def test_f04_t2_mid_transfer_tcp_reset_recovers_lane(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """A mid-transfer TCP reset on a media lane triggers reconnect/re-acquire and succeeds."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster, file_id=4104, dc_id=2, size=2 * 1024 * 1024, seed=104, file_name="rst.bin"
        )
        cluster.faults.inject_tcp_reset("upload.getFile", dc_id=2, times=1)

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--pool", "2", "-t", "2"],
            env=env,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert any("tcp_reset" in item for item in cluster.faults.triggered_history)


def test_f04_t2_cancellation_via_sigint_leaves_no_orphan_or_deadlock(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """SIGINT during stalled media transfers cancels cleanly without deadlock or finalized output."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster, file_id=4105, dc_id=2, size=2 * 1024 * 1024, seed=105, file_name="cancel.bin"
        )
        cluster.faults.inject_stall("upload.getFile", stall_seconds=10.0, dc_id=2, times=4)
        cluster.state.audit_log.clear()

        proc = runner.spawn(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--pool", "2"],
            env=env,
        )
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline:
            if any(e.rpc_name == "upload.getFile" for e in cluster.state.audit_log):
                break
            time.sleep(0.05)

        res = runner.kill_and_collect(proc, sig=signal.SIGINT, timeout=5.0)
        assert res.returncode != 0
        assert not _non_part_files(out_dir)
