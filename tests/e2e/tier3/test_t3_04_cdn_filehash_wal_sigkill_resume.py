"""Tier 3 Pair 4: Encrypted CDN + FileHash + Download Pipeline + SQLite WAL SIGKILL Chunk-Bitmap Resume."""

from __future__ import annotations

import signal
import time
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_state import find_sqlite_dbs, inspect_sqlite_wal_and_integrity
from helpers_media import non_part_files, part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


@pytest.mark.feature("F10", "F16", "F18", "F19")
def test_t3_cdn_encrypted_sigkill_mid_transfer_wal_bitmap_continue_resume(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """SIGKILL mid-CDN transfer persists WAL chunk bitmap and resumes encrypted AES-256-CTR chunks."""
    out_dir = sandbox.workdir / "cdn_resume"
    out_dir.mkdir(parents=True, exist_ok=True)
    explicit_iv = b"\x22" * 12 + b"\xaa\xbb\xcc\xdd"

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=30401,
            dc_id=2,
            size=4 * 1024 * 1024,
            seed=320,
            msg_id=11,
            file_name="cdn_sigkill_4m.bin",
            cdn_enabled=True,
            cdn_iv=explicit_iv,
        )
        # Allow 1st CDN chunk cleanly, then stall on 2nd so SIGKILL lands mid-transfer.
        cluster.faults.inject_stall("upload.getCdnFile", stall_seconds=0.0, dc_id=203, times=1)
        cluster.faults.inject_stall("upload.getCdnFile", stall_seconds=5.0, dc_id=203, times=2)

        proc = runner.spawn(
            ["dl", "-u", "https://t.me/c/2001/11", "-t", "1", "-d", str(out_dir)],
            env=env,
        )
        deadline = time.monotonic() + 12.0
        while time.monotonic() < deadline:
            cdn_calls = sum(
                1 for e in cluster.state.audit_log if e.rpc_name == "upload.getCdnFile"
            )
            if cdn_calls >= 1 and part_files(out_dir):
                break
            time.sleep(0.03)
        else:
            runner.kill_and_collect(proc, signal.SIGKILL)
            raise TimeoutError("Timed out waiting for initial CDN chunk and .part staging file")

        time.sleep(0.15)
        runner.kill_and_collect(proc, signal.SIGKILL, timeout=5.0)

        assert part_files(out_dir), "Expected .part file after SIGKILL mid-CDN download"
        assert not non_part_files(out_dir), "Incomplete CDN .part must not finalize"

        dbs = find_sqlite_dbs(sandbox)
        assert dbs, "Expected SQLite DB after CDN transfer"
        for db in dbs:
            journal_mode, integrity = inspect_sqlite_wal_and_integrity(db)
            assert journal_mode == "wal"
            assert integrity == "ok"

        cluster.faults.clear()
        pre_resume_cdn = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "upload.getCdnFile"
        )

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-t", "1", "-d", str(out_dir), "--continue"],
            env=env,
            timeout=25.0,
            check=True,
        )

        post_resume_cdn = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "upload.getCdnFile"
        )
        resumed_chunks = post_resume_cdn - pre_resume_cdn
        assert 1 <= resumed_chunks < 8, (
            f"Expected < 8 remaining CDN chunks on resume of 4 MiB file, got {resumed_chunks}"
        )
        assert not part_files(out_dir)
        files = non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha


@pytest.mark.feature("F16", "F18", "F19")
def test_t3_cdn_reupload_needed_and_corrupted_hash_master_fallback(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """CDN handles reuploadCdnFile recovery and falls back to master DC on corrupted FileHash."""
    out_reup = sandbox.workdir / "cdn_reup"
    out_fb = sandbox.workdir / "cdn_fb"
    out_reup.mkdir(parents=True, exist_ok=True)
    out_fb.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha_reup = seed_file(
            cluster,
            file_id=30402,
            dc_id=2,
            size=512 * 1024,
            seed=321,
            msg_id=11,
            file_name="cdn_reup.bin",
            cdn_enabled=True,
        )
        _, sha_corrupt = seed_file(
            cluster,
            file_id=30403,
            dc_id=2,
            size=512 * 1024,
            seed=322,
            msg_id=12,
            file_name="cdn_corrupt.bin",
            cdn_enabled=True,
            cdn_corrupt_hash=True,
        )

        cluster.faults.inject_cdn_reupload_needed(times=1)
        cluster.state.audit_log.clear()
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_reup)],
            env=env,
            check=True,
        )
        reup_files = non_part_files(out_reup)
        assert len(reup_files) == 1
        assert sha256_file(reup_files[0]) == sha_reup
        assert any(e.rpc_name == "upload.reuploadCdnFile" for e in cluster.state.audit_log)

        cluster.state.audit_log.clear()
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/12", "-d", str(out_fb)],
            env=env,
            check=True,
        )
        fb_files = non_part_files(out_fb)
        assert len(fb_files) == 1
        assert sha256_file(fb_files[0]) == sha_corrupt
        assert not part_files(out_fb)
        rpcs = [e.rpc_name for e in cluster.state.audit_log]
        assert "upload.getCdnFile" in rpcs
        first_cdn_idx = rpcs.index("upload.getCdnFile")
        assert any(
            e.rpc_name == "upload.getFile" and e.dc_id == 2
            for e in cluster.state.audit_log[first_cdn_idx + 1 :]
        )
