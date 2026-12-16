"""Tier 4 Scenario 03: Encrypted CDN download with reuploadCdnFile and corrupted hash handling."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule
from helpers_cluster import (
    assert_cdn_route,
    authenticated_cluster,
    download_seeded_file,
    seed_file,
)
from helpers_media import non_part_files, part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier4


def test_t4_s03_cdn_encrypted_reupload_and_corrupt_hash_fallback(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S03: AES-256-CTR + reuploadCdnFile + FileHash verification and corrupted CDN hash handling."""
    out_valid = sandbox.workdir / "s03_valid"
    out_corrupt_fb = sandbox.workdir / "s03_corrupt_fb"
    out_corrupt_nofb = sandbox.workdir / "s03_corrupt_nofb"
    for d in (out_valid, out_corrupt_fb, out_corrupt_nofb):
        d.mkdir(parents=True, exist_ok=True)

    nonzero_tail_iv = b"\x22" * 12 + b"\xaa\xbb\xcc\xdd"

    with authenticated_cluster(runner) as (cluster, env):
        _, sha_valid = seed_file(
            cluster,
            file_id=40301,
            dc_id=2,
            size=1_572_864,
            seed=301,
            msg_id=11,
            file_name="cdn_valid.bin",
            cdn_enabled=True,
            cdn_iv=nonzero_tail_iv,
        )
        _, sha_corrupt = seed_file(
            cluster,
            file_id=40302,
            dc_id=2,
            size=512 * 1024,
            seed=302,
            msg_id=12,
            file_name="cdn_corrupt.bin",
            cdn_enabled=True,
            cdn_corrupt_hash=True,
        )

        # 1. Valid encrypted CDN download with reuploadCdnFile recovery.
        cluster.faults.set_partial_cdn_hashes_max_blocks(8)
        cluster.faults.inject_cdn_reupload_needed(times=1)
        cluster.clear_audit()
        download_seeded_file(runner, env, sha_valid, out=out_valid, timeout=20)
        assert not part_files(out_valid)
        rpcs_valid = set(cluster.state.rpc_names)
        assert "help.getCdnConfig" in rpcs_valid
        assert "upload.reuploadCdnFile" in rpcs_valid
        assert "upload.getCdnFileHashes" in rpcs_valid
        assert any(e.dc_id == 203 for e in cluster.state.rpc_calls("upload.getCdnFile"))

        # 2. Corrupted CDN FileHash triggers master DC2 upload.getFile fallback cleanly.
        cluster.faults.clear()
        cluster.clear_audit()
        download_seeded_file(
            runner, env, sha_corrupt, msg_id=12, out=out_corrupt_fb, timeout=20
        )
        assert not part_files(out_corrupt_fb)
        assert_cdn_route(cluster, fallback=True)

        # 3. Corrupted CDN FileHash when master fallback is unavailable fails cleanly without finalizing .part.
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="stall",
                stall_seconds=0.01,
                remaining=1,
            )
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=400,
                error_message="FILE_ID_INVALID",
                remaining=None,
            )
        )
        fail_res = runner.run(
            ["dl", "-u", "https://t.me/c/2001/12", "-d", str(out_corrupt_nofb)],
            env=env,
            timeout=20.0,
        )
        fail_res.assert_exit(2)
        assert "FILE_ID_INVALID" in fail_res.stderr
        assert any(
            "FILE_ID_INVALID" in item for item in cluster.faults.triggered_history
        )
        assert not non_part_files(out_corrupt_nofb)
