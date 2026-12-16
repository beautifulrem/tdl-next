from __future__ import annotations

import signal
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule
from helpers_cluster import (
    authenticated_cluster,
    download_seeded_file,
    seed_file,
)
from helpers_media import non_part_files
from helpers_pty import wait_for_cluster_rpc

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f04_t2_takeout_init_error_no_deadlock(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Takeout RPC failure must not self-deadlock the DC pool (Go dcpool.go regression)."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
        seed_file(
            cluster,
            file_id=4101,
            dc_id=2,
            size=65_536,
            seed=101,
            file_name="to_err.bin",
        )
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

        res.assert_exit(2)
        assert "TAKEOUT_INVALID" in res.stderr
        assert any(
            "TAKEOUT_INVALID" in event for event in cluster.faults.triggered_history
        )
        assert not non_part_files(out_dir, recursive=False)


def test_f04_t2_pool_1_still_isolates_rpc_from_media(runner: TdlRunner) -> None:
    """Even with --pool 1, media transfers use an isolated media session_id separate from RPC."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=4102,
            dc_id=2,
            size=1024 * 1024,
            seed=102,
            file_name="pool1.bin",
        )
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha, "--pool", "1", "-t", "1")
        assert len(cluster.state.media_session_ids(dc_id=2)) == 1
        assert cluster.state.has_isolated_media_sessions()


def test_f04_t2_pool_zero_clamped_or_rejected_safely(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """--pool 0 must be rejected cleanly with exit code 2 and no panic."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    res = runner.run(
        ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--pool", "0"],
        timeout=15.0,
    )
    res.assert_exit(2)
    combined = res.stdout + res.stderr
    assert "panicked at" not in combined.lower()
    assert "pool_size" in combined


def test_f04_t2_mid_transfer_tcp_reset_recovers_lane(runner: TdlRunner) -> None:
    """A mid-transfer TCP reset on a media lane triggers reconnect/re-acquire and succeeds."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=4104,
            dc_id=2,
            size=2 * 1024 * 1024,
            seed=104,
            file_name="rst.bin",
        )
        cluster.faults.inject_tcp_reset("upload.getFile", dc_id=2, times=1)

        download_seeded_file(runner, env, expected_sha, "--pool", "2", "-t", "2")
        assert any("tcp_reset" in item for item in cluster.faults.triggered_history)


def test_f04_t2_cancellation_via_sigint_leaves_no_orphan_or_deadlock(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """SIGINT during stalled media transfers cancels cleanly without deadlock or finalized output."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
        seed_file(
            cluster,
            file_id=4105,
            dc_id=2,
            size=2 * 1024 * 1024,
            seed=105,
            file_name="cancel.bin",
        )
        cluster.faults.inject_stall(
            "upload.getFile", stall_seconds=10.0, dc_id=2, times=4
        )
        cluster.clear_audit()

        proc = runner.spawn(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--pool", "2"],
            env=env,
        )
        assert wait_for_cluster_rpc(cluster, "upload.getFile", timeout=8.0), (
            f"Expected upload.getFile before SIGINT, audit_log={cluster.state.audit_log}"
        )
        assert proc.poll() is None, f"Process exited prematurely with {proc.returncode}"

        res = runner.collect(proc, sig=signal.SIGINT, timeout=5.0)
        assert res.returncode == 130, (
            f"Expected SIGINT exit 130, got {res.returncode}:\n{res.stderr}"
        )
        assert not non_part_files(out_dir, recursive=False)
