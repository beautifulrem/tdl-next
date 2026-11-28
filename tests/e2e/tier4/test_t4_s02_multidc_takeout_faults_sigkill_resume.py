"""Tier 4 Scenario 02: Multi-DC large-file download with takeout, faults, SIGKILL, and resume."""

from __future__ import annotations

import signal
import time
from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import FaultRule, MultiDcMockCluster
from helpers_m2 import find_sqlite_dbs, inspect_sqlite_wal_and_integrity
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files, part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier4


def test_t4_s02_multidc_takeout_faults_sigkill_and_atomic_continue(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S02: --takeout + TAKEOUT_INIT_DELAY + FILE_MIGRATE_4 + FILE_REFERENCE_EXPIRED + FLOOD_WAIT + SIGKILL -> --continue."""
    out_dir = sandbox.workdir / "s02_dl"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        mock_file, expected_sha = seed_file(
            cluster,
            file_id=40201,
            dc_id=2,
            size=4 * 1024 * 1024,
            seed=202,
            msg_id=11,
            file_name="large_multidc.bin",
        )

        # 1. Takeout init delay on DC1.
        cluster.faults.inject_takeout_init_delay(seconds=1, times=1)
        # 2. First upload.getFile on DC2 triggers FILE_MIGRATE_4 and moves file to DC4.
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=303,
                error_message="FILE_MIGRATE_4",
                dc_id=2,
                remaining=1,
                on_trigger=lambda _st, _ctx: setattr(mock_file, "dc_id", 4),
            )
        )
        # 3. On DC4: FILE_REFERENCE_EXPIRED -> FLOOD_WAIT_1 -> allow chunk 0 -> stall mid-transfer.
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=400,
                error_message="FILE_REFERENCE_EXPIRED",
                dc_id=4,
                remaining=1,
            )
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=420,
                error_message="FLOOD_WAIT_1",
                dc_id=4,
                remaining=1,
            )
        )
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, dc_id=4, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=8.0, dc_id=4, times=8)

        cluster.state.audit_log.clear()
        proc = runner.spawn(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "--takeout",
                "-t",
                "4",
                "-d",
                str(out_dir),
            ],
            env=env,
        )

        deadline = time.monotonic() + 25.0
        while time.monotonic() < deadline:
            dc4_gets = sum(
                1
                for e in cluster.state.audit_log
                if e.rpc_name == "upload.getFile" and e.dc_id == 4
            )
            has_part = bool(part_files(out_dir))
            if dc4_gets >= 4 and has_part:
                break
            time.sleep(0.05)
        else:
            runner.kill_and_collect(proc, sig=signal.SIGKILL, timeout=5.0)
            raise AssertionError(
                f"Timed out waiting for DC4 chunk + .part; history={cluster.faults.triggered_history}"
            )

        time.sleep(0.15)
        runner.kill_and_collect(proc, sig=signal.SIGKILL, timeout=5.0)
        cluster.faults.clear()

        assert part_files(out_dir), "Expected .part staging file after SIGKILL"
        assert not non_part_files(out_dir), "Incomplete download must not finalize before completion"

        dbs = find_sqlite_dbs(sandbox)
        assert dbs
        for db in dbs:
            journal, integrity = inspect_sqlite_wal_and_integrity(db)
            assert journal == "wal"
            assert integrity == "ok"

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "--takeout",
                "--continue",
                "-t",
                "4",
                "-d",
                str(out_dir),
            ],
            env=env,
            timeout=30.0,
            check=True,
        )

        assert not part_files(out_dir), "Expected .part removed after atomic finalization"
        final_files = non_part_files(out_dir)
        assert len(final_files) == 1
        assert sha256_file(final_files[0]) == expected_sha

        history = "\n".join(cluster.faults.triggered_history)
        assert "TAKEOUT_INIT_DELAY_1" in history
        assert "FILE_MIGRATE_4" in history
        assert "FILE_REFERENCE_EXPIRED" in history
        assert "FLOOD_WAIT_1" in history

        rpcs = [e.rpc_name for e in cluster.state.audit_log]
        assert "account.initTakeoutSession" in rpcs
        assert "account.finishTakeoutSession" in rpcs
        assert "messages.getMessages" in rpcs or "channels.getMessages" in rpcs

        get_entries = [e for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"]
        assert get_entries and all(e.takeout_id is not None for e in get_entries)
        assert cluster.state.has_isolated_media_sessions()
        assert all(
            e.is_media_only for e in get_entries if e.dc_id in (2, 4)
        ), f"Expected dedicated media_only DC connections for upload.getFile: {get_entries}"
