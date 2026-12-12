from __future__ import annotations

import signal
import sqlite3
import time
from contextlib import closing
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files, part_files
from helpers_state import find_sqlite_dbs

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
            cluster,
            file_id=17101,
            dc_id=2,
            size=1_572_864,
            seed=120,
            file_name="multi_ref.bin",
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


@pytest.mark.parametrize(
    "fault", ["FILE_REFERENCE_EXPIRED", "FILE_MIGRATE_4", "FLOOD_WAIT_1"]
)
def test_f17_t2_transfer_update_failure_prevents_publication(
    runner: TdlRunner, sandbox: Sandbox, fault: str
) -> None:
    """Reject a transfer update without interfering with task creation or failure recording."""
    out_dir = sandbox.workdir / "out"
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=17109,
            dc_id=2,
            size=256 * 1024,
            seed=129,
            file_name="refresh.bin",
        )
        (db,) = [p for p in find_sqlite_dbs(sandbox) if p.name == "tdln.sqlite"]
        # Reject only the post-claim metadata write, not task creation or failure recording.
        with closing(sqlite3.connect(db)) as conn:
            if fault == "FLOOD_WAIT_1":
                conn.execute(
                    "CREATE TRIGGER reject_wait BEFORE UPDATE OF state ON tasks "
                    "WHEN NEW.state = 'waiting_rate_limit' "
                    "BEGIN SELECT RAISE(ABORT, 'transfer update rejected'); END"
                )
            else:
                conn.execute(
                    "CREATE TRIGGER reject_media BEFORE UPDATE OF media_json ON tasks "
                    "WHEN OLD.state = 'running' "
                    "BEGIN SELECT RAISE(ABORT, 'transfer update rejected'); END"
                )
            conn.commit()
        if fault == "FLOOD_WAIT_1":
            cluster.faults.inject_flood_wait("upload.getFile", seconds=1, times=1)
        elif fault == "FILE_REFERENCE_EXPIRED":
            cluster.faults.inject_file_reference_expired()
        else:
            cluster.faults.inject_file_migrate(target_dc=4, file_id=17109)
        result = runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--jsonl"],
            env=env,
            timeout=15.0,
        )
        assert any(fault in item for item in cluster.faults.triggered_history)
        result.assert_exit(5)
        assert not result.stdout.strip()
        assert "transfer update rejected" in result.stderr
        assert not non_part_files(out_dir, recursive=False)
        assert len(part_files(out_dir, recursive=False)) == 1
        with closing(sqlite3.connect(db)) as conn:
            assert conn.execute("SELECT state FROM tasks").fetchall() == [("failed",)]


def test_failed_transition_keeps_both_transfer_and_storage_errors(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(cluster, file_id=17120, msg_id=11, seed=120)
        (db,) = [p for p in find_sqlite_dbs(sandbox) if p.name == "tdln.sqlite"]
        with closing(sqlite3.connect(db)) as conn:
            conn.execute(
                "CREATE TRIGGER reject_failure BEFORE UPDATE OF state ON tasks "
                "WHEN NEW.state = 'failed' "
                "BEGIN SELECT RAISE(ABORT, 'rejected task failure'); END"
            )
            conn.commit()
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=400,
                error_message="MEDIA_INVALID",
                remaining=None,
            )
        )
        result = runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(sandbox.workdir / "out")],
            env=env,
        )
        assert "MEDIA_INVALID" in result.stderr
        assert "rejected task failure" in result.stderr
        result.assert_exit(5)


def test_f17_t2_permanent_fileref_expiry_fails_cleanly_no_infinite_loop(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Unrefreshable FILE_REFERENCE_EXPIRED (e.g., deleted origin) aborts with non-zero exit."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=17102,
            dc_id=2,
            size=256 * 1024,
            seed=121,
            file_name="perm_ref.bin",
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
            cluster,
            file_id=17103,
            dc_id=2,
            size=128 * 1024,
            seed=122,
            file_name="bad_dc.bin",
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
            cluster,
            file_id=17104,
            dc_id=2,
            size=1024 * 1024,
            seed=123,
            file_name="cancel_to.bin",
        )
        cluster.faults.inject_stall(
            "upload.getFile", stall_seconds=10.0, dc_id=2, times=4
        )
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
            e.rpc_name == "account.finishTakeoutSession"
            for e in cluster.state.audit_log
        ), (
            f"Expected finishTakeoutSession on cancel, audit_log={cluster.state.audit_log}"
        )


def test_f17_t2_auth_export_failure_on_migrate_fails_cleanly(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """auth.exportAuthorization failure during foreign-DC transfer exits non-zero without hang."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=17105,
            dc_id=4,
            size=128 * 1024,
            seed=124,
            file_name="exp_err.bin",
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
