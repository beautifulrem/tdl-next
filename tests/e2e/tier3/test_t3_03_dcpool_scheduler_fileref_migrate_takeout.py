"""Tier 3 Pair 3: DC Pool Media/RPC Isolation + Chunk Scheduler + FILE_REFERENCE_EXPIRED / FILE_MIGRATE_X / --takeout."""

from __future__ import annotations

import json
import time
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files
from helpers_pty import wait_for_cluster_rpc

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


def test_t3_media_rpc_isolation_under_file_migrate_and_fileref_expired(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """Media lanes stay isolated from RPC lanes across FILE_REFERENCE_EXPIRED and FILE_MIGRATE_4."""
    out_dir = sandbox.workdir / "out_mig_ref"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=30301,
            dc_id=2,
            size=2 * 1024 * 1024,
            seed=310,
            msg_id=11,
            file_name="mig_ref_2m.bin",
        )
        cluster.faults.inject_file_migrate(target_dc=4, times=1, file_id=30301)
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
        cluster.state.audit_log.clear()

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-d",
                str(out_dir),
                "-t",
                "4",
                "--pool",
                "4",
            ],
            env=env,
            timeout=25.0,
            check=True,
        )

        files = non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert any(
            "FILE_REFERENCE_EXPIRED" in h for h in cluster.faults.triggered_history
        )
        assert any(
            "upload.getFile@2:rpc_error:FILE_MIGRATE_4" in h
            for h in cluster.faults.triggered_history
        ), f"Expected FILE_MIGRATE_4 on DC2, history={cluster.faults.triggered_history}"

        assert cluster.state.has_isolated_media_sessions(), (
            f"Expected disjoint media {cluster.state.media_session_ids()} and "
            f"RPC {cluster.state.rpc_session_ids()} sessions"
        )
        dc2_gets = [
            e
            for e in cluster.state.audit_log
            if e.rpc_name == "upload.getFile" and e.dc_id == 2
        ]
        dc4_gets = [
            e
            for e in cluster.state.audit_log
            if e.rpc_name == "upload.getFile" and e.dc_id == 4
        ]
        assert dc2_gets and all(e.is_media_only for e in dc2_gets)
        assert dc4_gets and all(e.is_media_only for e in dc4_gets)

        refresh_rpcs = [
            e
            for e in cluster.state.audit_log
            if e.rpc_name in ("messages.getMessages", "channels.getMessages")
        ]
        assert refresh_rpcs and all(not e.is_media_only for e in refresh_rpcs)


def test_t3_takeout_init_delay_and_flood_wait_concurrent_dc2_dc4(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """Concurrent DC2+DC4 `--takeout` download recovers from TAKEOUT_INIT_DELAY_1 and FLOOD_WAIT_1."""
    out_dir = sandbox.workdir / "out_takeout_dc"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha_dc2 = seed_file(
            cluster,
            file_id=30302,
            dc_id=2,
            size=512 * 1024,
            seed=311,
            msg_id=11,
            file_name="to_dc2.bin",
        )
        _, sha_dc4 = seed_file(
            cluster,
            file_id=30303,
            dc_id=4,
            size=512 * 1024,
            seed=312,
            msg_id=12,
            file_name="to_dc4.bin",
        )
        cluster.faults.inject_takeout_init_delay(seconds=1, times=1)
        cluster.faults.inject_flood_wait("upload.getFile", seconds=1, times=1)
        cluster.state.audit_log.clear()

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "https://t.me/c/2001/12",
                "--takeout",
                "-l",
                "2",
                "-t",
                "2",
                "-d",
                str(out_dir),
            ],
            env=env,
            timeout=25.0,
            check=True,
        )

        assert {sha256_file(p) for p in non_part_files(out_dir)} == {sha_dc2, sha_dc4}
        assert any(
            "TAKEOUT_INIT_DELAY_1" in h for h in cluster.faults.triggered_history
        )
        assert any("FLOOD_WAIT_1" in h for h in cluster.faults.triggered_history)

        rpcs = [e.rpc_name for e in cluster.state.audit_log]
        assert "account.initTakeoutSession" in rpcs
        assert "account.finishTakeoutSession" in rpcs
        get_entries = [
            e for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
        ]
        assert get_entries and all(e.takeout_id is not None for e in get_entries)
        assert not cluster.state.active_takeouts


def test_t3_flood_premium_wait_throttles_media_without_rpc_lockup(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """FLOOD_PREMIUM_WAIT on DC2 media lane does not block concurrent RPC queries on DC1."""
    out_dir = sandbox.workdir / "out_fpw"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=30304,
            dc_id=2,
            size=1024 * 1024,
            seed=313,
            msg_id=11,
            file_name="fpw_1m.bin",
        )
        cluster.faults.inject_flood_premium_wait("upload.getFile", seconds=2, times=1)
        cluster.state.audit_log.clear()

        proc = runner.spawn(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
        )
        assert wait_for_cluster_rpc(cluster, "upload.getFile", timeout=10.0)
        time.sleep(0.05)

        ls_res = runner.run(
            ["chat", "ls", "-o", "json"],
            env=env,
            timeout=5.0,
            check=True,
        )
        dialogs = json.loads(ls_res.stdout)
        assert any(d.get("id") == 2001 for d in dialogs)
        # The listing has to land inside the download's 2s flood wait, not after it.
        assert proc.poll() is None, (
            "chat ls only returned after the throttled download finished"
        )

        stdout_b, stderr_b = proc.communicate(timeout=20.0)
        assert proc.returncode == 0, (
            f"dl failed ({proc.returncode}):\n"
            f"{stdout_b.decode('utf-8', errors='replace')}\n"
            f"{stderr_b.decode('utf-8', errors='replace')}"
        )

        files = non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert any(
            "FLOOD_PREMIUM_WAIT_2" in h for h in cluster.faults.triggered_history
        )
        assert cluster.state.has_isolated_media_sessions()
