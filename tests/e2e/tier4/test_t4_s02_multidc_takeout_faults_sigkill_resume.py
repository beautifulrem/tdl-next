"""Tier 4 Scenario 02: Multi-DC large-file download with takeout, faults, SIGKILL, and resume."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule
from helpers_cluster import authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files, part_files
from helpers_state import (
    assert_healthy_databases,
    interrupt_download_after_commit,
)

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

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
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
        cluster.faults.inject_file_migrate(target_dc=4, times=1, file_id=40201)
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
        cluster.clear_audit()
        args = [
            "dl",
            "-u",
            "https://t.me/c/2001/11",
            "--takeout",
            "-t",
            "4",
            "-d",
            str(out_dir),
        ]
        committed = interrupt_download_after_commit(
            runner, cluster, args, env, out_dir, dc_id=4, timeout=25
        )
        assert part_files(out_dir)
        assert not non_part_files(out_dir)
        assert_healthy_databases(sandbox)
        result = runner.run([*args, "--continue", "--json"], env=env).assert_ok()
        (completed,) = result.json()["completed"]
        assert completed["resumed_bytes"] == committed
        assert not part_files(out_dir), (
            "Expected .part removed after atomic finalization"
        )
        final_files = non_part_files(out_dir)
        assert len(final_files) == 1
        assert sha256_file(final_files[0]) == expected_sha

        history = "\n".join(cluster.faults.triggered_history)
        assert "TAKEOUT_INIT_DELAY_1" in history
        assert "FILE_MIGRATE_4" in history
        assert "FILE_REFERENCE_EXPIRED" in history
        assert "FLOOD_WAIT_1" in history

        rpcs = cluster.state.rpc_names
        assert "account.initTakeoutSession" in rpcs
        assert "account.finishTakeoutSession" in rpcs
        assert "messages.getMessages" in rpcs or "channels.getMessages" in rpcs

        get_entries = cluster.state.rpc_calls("upload.getFile")
        assert get_entries and all(e.takeout_id is not None for e in get_entries)
        assert cluster.state.has_isolated_media_sessions()
        assert all(e.is_media_only for e in get_entries if e.dc_id in (2, 4)), (
            f"Expected dedicated media_only DC connections for upload.getFile: {get_entries}"
        )
