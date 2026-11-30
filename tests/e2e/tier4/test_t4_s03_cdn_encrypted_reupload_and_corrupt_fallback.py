"""Tier 4 Scenario 03: Encrypted CDN download with reuploadCdnFile and corrupted hash handling."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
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

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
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
        cluster.state.audit_log.clear()
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_valid)],
            env=env,
            timeout=20.0,
            check=True,
        )

        valid_files = non_part_files(out_valid)
        assert len(valid_files) == 1
        assert sha256_file(valid_files[0]) == sha_valid
        assert not part_files(out_valid)
        rpcs_valid = {e.rpc_name for e in cluster.state.audit_log}
        assert "help.getCdnConfig" in rpcs_valid
        assert "upload.reuploadCdnFile" in rpcs_valid
        assert "upload.getCdnFileHashes" in rpcs_valid
        assert any(
            e.rpc_name == "upload.getCdnFile" and e.dc_id == 203
            for e in cluster.state.audit_log
        )

        # 2. Corrupted CDN FileHash triggers master DC2 upload.getFile fallback cleanly.
        cluster.faults.clear()
        cluster.state.audit_log.clear()
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/12", "-d", str(out_corrupt_fb)],
            env=env,
            timeout=20.0,
            check=True,
        )

        fb_files = non_part_files(out_corrupt_fb)
        assert len(fb_files) == 1
        assert sha256_file(fb_files[0]) == sha_corrupt
        rpc_seq = [e.rpc_name for e in cluster.state.audit_log]
        assert "upload.getCdnFile" in rpc_seq
        first_cdn = rpc_seq.index("upload.getCdnFile")
        assert any(
            e.rpc_name == "upload.getFile" and e.dc_id == 2
            for e in cluster.state.audit_log[first_cdn + 1 :]
        )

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
        assert fail_res.returncode != 0
        assert not non_part_files(out_corrupt_nofb)
