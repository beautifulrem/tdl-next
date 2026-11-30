from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def _non_part_files(directory: Path) -> list[Path]:
    return sorted(
        p for p in directory.iterdir() if p.is_file() and not p.name.endswith((".part", ".tmp"))
    )


def test_f18_t2_corrupted_file_hash_triggers_master_dc_fallback(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Corrupted CDN FileHash digests are rejected and fall back to master DC upload.getFile."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18101,
            dc_id=2,
            size=512 * 1024,
            seed=130,
            file_name="cdn_corrupt.bin",
            cdn_enabled=True,
            cdn_corrupt_hash=True,
        )
        cluster.state.audit_log.clear()

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha

        rpc_names = [e.rpc_name for e in cluster.state.audit_log]
        assert "upload.getCdnFile" in rpc_names
        first_cdn_idx = rpc_names.index("upload.getCdnFile")
        assert any(
            e.rpc_name == "upload.getFile" and e.dc_id == 2
            for e in cluster.state.audit_log[first_cdn_idx + 1 :]
        ), "Expected fallback upload.getFile on master DC2 after CDN FileHash mismatch"


def test_f18_t2_repeated_cdn_reupload_needed_recovers(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Repeated upload.cdnFileReuploadNeeded responses recover cleanly with valid SHA-256."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18102,
            dc_id=2,
            size=256 * 1024,
            seed=131,
            file_name="cdn_reup2.bin",
            cdn_enabled=True,
        )
        cluster.faults.inject_cdn_reupload_needed(times=2)

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha


def test_f18_t2_file_token_invalid_falls_back_to_master_dc(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """FILE_TOKEN_INVALID on upload.getCdnFile triggers master-DC fallback and succeeds."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18103,
            dc_id=2,
            size=256 * 1024,
            seed=132,
            file_name="cdn_tok.bin",
            cdn_enabled=True,
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getCdnFile",
                action="rpc_error",
                error_code=400,
                error_message="FILE_TOKEN_INVALID",
                remaining=None,
            )
        )

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha


def test_f18_t2_cdn_tcp_reset_and_flood_wait_recover(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """CDN DC203 recovers from transient TCP reset and FLOOD_WAIT_1 without corruption."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=18104,
            dc_id=2,
            size=512 * 1024,
            seed=133,
            file_name="cdn_net.bin",
            cdn_enabled=True,
        )
        cluster.faults.inject_tcp_reset("upload.getCdnFile", dc_id=203, times=1)
        cluster.faults.inject_flood_wait("upload.getCdnFile", seconds=1, times=1)

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            timeout=20.0,
            check=True,
        )

        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
