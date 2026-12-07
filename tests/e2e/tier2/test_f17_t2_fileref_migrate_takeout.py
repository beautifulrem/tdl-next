from __future__ import annotations

import signal
import time
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_f17_t2_multiple_consecutive_fileref_expirations_recover(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Multiple FILE_REFERENCE_EXPIRED faults across a multi-chunk download refresh and succeed."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster, file_id=17101, dc_id=2, size=1_572_864, seed=120, file_name="multi_ref.bin"
        )
        cluster.faults.inject_file_reference_expired(times=2)

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        expirations = [
            h for h in cluster.faults.triggered_history if "FILE_REFERENCE_EXPIRED" in h
        ]
        assert len(expirations) == 2


def test_f17_t2_permanent_fileref_expiry_fails_cleanly_no_infinite_loop(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Unrefreshable FILE_REFERENCE_EXPIRED (e.g., deleted origin) aborts with non-zero exit."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster, file_id=17102, dc_id=2, size=256 * 1024, seed=121, file_name="perm_ref.bin"
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=400,
                error_message="FILE_REFERENCE_EXPIRED",
                remaining=None,
            )
        )

        res = runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            timeout=15.0,
        )

        assert res.returncode != 0
        assert not non_part_files(out_dir, recursive=False)


def test_f17_t2_file_migrate_invalid_dc_fails_cleanly(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """FILE_MIGRATE_99 pointing to a non-existent DC fails cleanly with non-zero exit."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster, file_id=17103, dc_id=2, size=128 * 1024, seed=122, file_name="bad_dc.bin"
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=303,
                error_message="FILE_MIGRATE_99",
                remaining=None,
            )
        )

        res = runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            timeout=15.0,
        )

        assert res.returncode != 0
        assert not non_part_files(out_dir, recursive=False)


def test_f17_t2_takeout_finish_called_on_cancel(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Canceling `dl --takeout` mid-transfer still invokes account.finishTakeoutSession."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster, file_id=17104, dc_id=2, size=1024 * 1024, seed=123, file_name="cancel_to.bin"
        )
        cluster.faults.inject_stall("upload.getFile", stall_seconds=10.0, dc_id=2, times=4)
        cluster.state.audit_log.clear()

        proc = runner.spawn(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--takeout"],
            env=env,
        )
        deadline = time.monotonic() + 8.0
        ready = False
        while time.monotonic() < deadline:
            rpcs = {e.rpc_name for e in cluster.state.audit_log}
            if "account.initTakeoutSession" in rpcs and "upload.getFile" in rpcs:
                ready = True
                break
            time.sleep(0.05)
        assert ready, (
            f"Expected initTakeoutSession and upload.getFile before SIGINT, "
            f"audit_log={cluster.state.audit_log}"
        )
        assert proc.poll() is None, f"Process exited prematurely with {proc.returncode}"

        res = runner.kill_and_collect(proc, sig=signal.SIGINT, timeout=5.0)
        assert res.returncode == 130, (
            f"Expected SIGINT exit 130, got {res.returncode}:\n{res.stderr}"
        )
        assert any(
            e.rpc_name == "account.finishTakeoutSession" for e in cluster.state.audit_log
        ), f"Expected finishTakeoutSession on cancel, audit_log={cluster.state.audit_log}"


def test_f17_t2_auth_export_failure_on_migrate_fails_cleanly(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """auth.exportAuthorization failure during foreign-DC transfer exits non-zero without hang."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster, file_id=17105, dc_id=4, size=128 * 1024, seed=124, file_name="exp_err.bin"
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="auth.exportAuthorization",
                action="rpc_error",
                error_code=403,
                error_message="CHANNEL_PRIVATE",
                remaining=None,
            )
        )

        res = runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            timeout=15.0,
        )

        assert res.returncode != 0
        assert not non_part_files(out_dir, recursive=False)
