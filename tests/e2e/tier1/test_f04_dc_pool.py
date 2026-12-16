from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_media_file
from helpers_cluster import (
    assert_file_hashes,
    authenticated_cluster,
    download_seeded_file,
    seed_file,
    uploaded_hashes,
)
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f04_t1_media_routes_to_media_only_dc(runner: TdlRunner) -> None:
    """Media downloads on DC2 must route upload.getFile to the media_only DC2 endpoint."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster, file_id=4001, dc_id=2, size=512 * 1024, seed=1, file_name="dc2.bin"
        )
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha, "--pool", "4")

        get_file_entries = cluster.state.rpc_calls("upload.getFile")
        assert get_file_entries, "Expected upload.getFile calls in audit_log"
        assert all(e.dc_id == 2 and e.is_media_only for e in get_file_entries), (
            f"Expected all DC2 media calls on media_only endpoint, got: {get_file_entries}"
        )


def test_f04_t1_distinct_media_vs_rpc_session_ids(runner: TdlRunner) -> None:
    """Media transfer session_ids must be completely disjoint from main RPC session_ids."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=4002,
            dc_id=2,
            size=2 * 1024 * 1024,
            seed=2,
            file_name="iso.bin",
        )
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha, "--pool", "4", "-t", "4")
        assert cluster.state.has_isolated_media_sessions(), (
            f"Media sessions {cluster.state.media_session_ids()} must be disjoint "
            f"from RPC sessions {cluster.state.rpc_session_ids()}"
        )


def test_f04_t1_multi_lane_pool_scaling(runner: TdlRunner) -> None:
    """With --pool 4 -t 4 on a multi-MiB file, multiple isolated media session_ids are used."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=4003,
            dc_id=2,
            size=4 * 1024 * 1024,
            seed=3,
            file_name="multi.bin",
        )
        cluster.faults.inject_stall(
            "upload.getFile", stall_seconds=0.15, dc_id=2, times=2
        )
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha, "--pool", "4", "-t", "4")
        media_sessions = cluster.state.media_session_ids(dc_id=2)
        assert len(media_sessions) >= 2, (
            f"Expected >= 2 concurrent media lanes for --pool 4 -t 4, got {media_sessions}"
        )


def test_f04_t1_multi_dc_transfer_exports_and_imports_auth(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Batch downloads across DC2 and DC4 export/import auth and isolate per-DC media lanes."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
        _, sha_dc2 = seed_file(
            cluster,
            file_id=4004,
            dc_id=2,
            size=256 * 1024,
            seed=4,
            msg_id=11,
            file_name="dc2.bin",
        )
        _, sha_dc4 = seed_file(
            cluster,
            file_id=4005,
            dc_id=4,
            size=256 * 1024,
            seed=5,
            msg_id=12,
            file_name="dc4.bin",
        )
        cluster.clear_audit()

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "https://t.me/c/2001/12",
                "-d",
                str(out_dir),
                "--pool",
                "2",
                "-l",
                "2",
            ],
            env=env,
            check=True,
        )

        assert_file_hashes(non_part_files(out_dir, recursive=False), [sha_dc2, sha_dc4])
        assert cluster.state.media_session_ids(dc_id=2)
        assert cluster.state.media_session_ids(dc_id=4)
        rpc_names = set(cluster.state.rpc_names)
        assert "auth.exportAuthorization" in rpc_names
        assert "auth.importAuthorization" in rpc_names


def test_f04_t1_upload_uses_isolated_media_lanes(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Uploads must execute upload.saveFilePart on isolated media lanes separate from sendMedia."""
    src_path, expected_sha = write_media_file(
        sandbox.workdir / "upload_src.bin", 1024 * 1024, seed=6
    )

    with authenticated_cluster(runner) as (cluster, env):
        cluster.clear_audit()

        runner.run(
            ["up", "-p", str(src_path), "-c", "testchannel", "--pool", "2", "-t", "2"],
            env=env,
            check=True,
        )

        assert cluster.state.sent_media, "Expected messages.sendMedia recorded"
        assert cluster.state.has_isolated_media_sessions()
        assert uploaded_hashes(cluster) == [expected_sha]
