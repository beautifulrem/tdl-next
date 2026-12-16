"""Tier 3 Pair 4: Encrypted CDN + FileHash + Download Pipeline + SQLite WAL SIGKILL Chunk-Bitmap Resume."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from helpers_cluster import (
    assert_cdn_route,
    authenticated_cluster,
    download_seeded_file,
    seed_file,
    sha256_file,
)
from helpers_media import non_part_files, part_files
from helpers_state import (
    assert_healthy_databases,
    interrupt_download_after_commit,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


def test_t3_cdn_encrypted_sigkill_mid_transfer_wal_bitmap_continue_resume(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """SIGKILL mid-CDN transfer persists WAL chunk bitmap and resumes encrypted AES-256-CTR chunks."""
    out_dir = sandbox.workdir / "cdn_resume"
    out_dir.mkdir(parents=True, exist_ok=True)
    explicit_iv = b"\x22" * 12 + b"\xaa\xbb\xcc\xdd"

    with authenticated_cluster(runner) as (cluster, env):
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
        args = ["dl", "-u", "https://t.me/c/2001/11", "-t", "1", "-d", str(out_dir)]
        committed = interrupt_download_after_commit(
            runner,
            cluster,
            args,
            env,
            out_dir,
            rpc="upload.getCdnFile",
            dc_id=203,
            timeout=12,
        )
        assert part_files(out_dir)
        assert not non_part_files(out_dir)
        assert_healthy_databases(sandbox)
        pre_resume_cdn = cluster.state.rpc_names.count("upload.getCdnFile")

        result = runner.run(
            [*args, "--continue", "--json"], env=env, timeout=25
        ).assert_ok()
        (completed,) = result.json()["completed"]
        assert completed["resumed_bytes"] == committed

        post_resume_cdn = cluster.state.rpc_names.count("upload.getCdnFile")
        resumed_chunks = post_resume_cdn - pre_resume_cdn
        assert 1 <= resumed_chunks < 8, (
            f"Expected < 8 remaining CDN chunks on resume of 4 MiB file, got {resumed_chunks}"
        )
        assert not part_files(out_dir)
        files = non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha


def test_t3_cdn_reupload_needed_and_corrupted_hash_master_fallback(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """CDN handles reuploadCdnFile recovery and falls back to master DC on corrupted FileHash."""
    out_reup = sandbox.workdir / "cdn_reup"
    out_fb = sandbox.workdir / "cdn_fb"
    out_reup.mkdir(parents=True, exist_ok=True)
    out_fb.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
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
        cluster.clear_audit()
        download_seeded_file(runner, env, sha_reup, out=out_reup)
        assert not part_files(out_reup)
        assert "upload.reuploadCdnFile" in cluster.state.rpc_names

        cluster.clear_audit()
        download_seeded_file(runner, env, sha_corrupt, msg_id=12, out=out_fb)
        assert not part_files(out_fb)
        assert_cdn_route(cluster, fallback=True)
