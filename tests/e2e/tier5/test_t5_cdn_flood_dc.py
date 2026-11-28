"""Tier 5: CDN FLOOD_WAIT on upload.getCdnFile attributes cooldown to redirect.dc_id."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest
from harness.mock_mtproto import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier5


def test_t5_cdn_flood_wait_attributes_rate_limit_to_cdn_dc_not_master_dc(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    out_dir = sandbox.workdir / "cdn_flood_out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=50201,
            dc_id=2,
            size=128 * 1024,
            seed=201,
            msg_id=11,
            file_name="cdn_flood_dc.bin",
            cdn_enabled=True,
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getCdnFile",
                action="rpc_error",
                error_code=420,
                error_message="FLOOD_WAIT_1",
                remaining=1,
            )
        )

        res = runner.run(
            ["--jsonl", "dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            timeout=20.0,
            check=True,
        )

        files = non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha

        assert "rate-limit FloodWait on DC 203" in res.stderr
        assert "rate-limit FloodWait on DC 2 " not in res.stderr
        assert "rate-limit FloodWait on DC 2(" not in res.stderr
