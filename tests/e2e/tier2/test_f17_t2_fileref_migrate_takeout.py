from __future__ import annotations

import json
import signal
import sqlite3
import time
from contextlib import closing
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule
from helpers_cluster import (
    authenticated_cluster,
    download_seeded_file,
    seed_file,
)
from helpers_media import non_part_files, part_files
from helpers_pty import wait_for_cluster_rpc
from helpers_state import tdln_db

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


@pytest.mark.parametrize("change", ["none", "size", "payload", "staged_clone"])
def test_checked_download_revalidates_refreshed_media(
    runner: TdlRunner, sandbox: Sandbox, change: str
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        staged = change == "staged_clone"
        seed_file(cluster, file_id=17132, size=16384, noforwards=staged)
        out = sandbox.workdir / "checked"
        url = "https://t.me/c/2001/11"
        args = ["fwd", "--from", url] if staged else ["dl", "-u", url, "-d", str(out)]
        args.extend(["--size", "4096", "-t", "1", "--json", "--json-errors"])
        plan = sandbox.workdir / "plan.json"
        plan.write_text(runner.run([*args, "--dry-run"], env=env, check=True).stdout)
        cluster.clear_audit()
        cluster.faults.inject_stall("upload.getFile", stall_seconds=1, times=1)
        cluster.faults.inject_file_reference_expired()
        proc = runner.spawn([*args, "--expect-plan", str(plan)], env=env)
        assert wait_for_cluster_rpc(cluster, "upload.getFile")
        if change in ("size", "staged_clone"):
            seed_file(cluster, file_id=17132, size=8192, noforwards=staged)
        elif change == "payload":
            seed_file(cluster, file_id=17133, size=16384)
        result = runner.collect(proc)
        assert cluster.state.rpc_names.count("channels.getMessages") >= 2
        if change == "none":
            assert result.assert_ok().json()["completed"][0]["total_bytes"] == 16384
        else:
            result.assert_exit(1)
            error = json.loads(result.stderr.splitlines()[-1])
            assert error["code"] == "plan_changed" and error["phase"] == "execution"
            assert not result.stdout and not cluster.state.sent_media
            assert not out.exists() or not non_part_files(out)


def test_f17_t2_multiple_consecutive_fileref_expirations_recover(
    runner: TdlRunner,
) -> None:
    """Multiple FILE_REFERENCE_EXPIRED faults across a multi-chunk download refresh and succeed."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=17101,
            dc_id=2,
            size=1_572_864,
            seed=120,
            file_name="multi_ref.bin",
        )
        cluster.faults.inject_file_reference_expired(times=2)

        download_seeded_file(runner, env, expected_sha)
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
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(
            cluster,
            file_id=17109,
            dc_id=2,
            size=256 * 1024,
            seed=129,
            file_name="refresh.bin",
        )
        db = tdln_db(sandbox)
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
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(cluster, file_id=17120, msg_id=11, seed=120)
        db = tdln_db(sandbox)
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


@pytest.mark.parametrize(
    "rpc, code, error, exit_code, media",
    [
        (
            "upload.getFile",
            400,
            "FILE_REFERENCE_EXPIRED",
            4,
            (2, 17102, 256, 121, "perm_ref.bin"),
        ),
        (
            "upload.getFile",
            303,
            "FILE_MIGRATE_99",
            6,
            (2, 17103, 128, 122, "bad_dc.bin"),
        ),
        (
            "auth.exportAuthorization",
            403,
            "CHANNEL_PRIVATE",
            5,
            (4, 17105, 128, 124, "exp_err.bin"),
        ),
    ],
    ids=["expired-reference", "invalid-migration", "export-failed"],
)
def test_f17_t2_permanent_transfer_failures_do_not_publish(
    runner: TdlRunner,
    sandbox: Sandbox,
    rpc: str,
    code: int,
    error: str,
    exit_code: int,
    media: tuple[int, int, int, int, str],
) -> None:
    dc, file_id, size_kib, seed, name = media
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir()
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(
            cluster,
            file_id=file_id,
            dc_id=dc,
            size=size_kib * 1024,
            seed=seed,
            file_name=name,
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name=rpc,
                action="rpc_error",
                error_code=code,
                error_message=error,
                remaining=None,
            )
        )
        res = runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            timeout=15.0,
        )
        assert any(error in item for item in cluster.faults.triggered_history)
        res.assert_exit(exit_code)
        assert not non_part_files(out_dir, recursive=False)


def test_f17_t2_takeout_finish_called_on_cancel(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Canceling `dl --takeout` mid-transfer still invokes account.finishTakeoutSession."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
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
        cluster.clear_audit()

        proc = runner.spawn(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--takeout"],
            env=env,
        )
        deadline = time.monotonic() + 8.0
        ready = False
        while time.monotonic() < deadline:
            rpcs = set(cluster.state.rpc_names)
            if "account.initTakeoutSession" in rpcs and "upload.getFile" in rpcs:
                ready = True
                break
            time.sleep(0.05)
        assert ready, (
            f"Expected initTakeoutSession and upload.getFile before SIGINT, "
            f"audit_log={cluster.state.audit_log}"
        )
        assert proc.poll() is None, f"Process exited prematurely with {proc.returncode}"

        res = runner.collect(proc, sig=signal.SIGINT, timeout=5.0)
        assert res.returncode == 130, (
            f"Expected SIGINT exit 130, got {res.returncode}:\n{res.stderr}"
        )
        assert "account.finishTakeoutSession" in cluster.state.rpc_names, (
            f"Expected finishTakeoutSession on cancel, audit_log={cluster.state.audit_log}"
        )
