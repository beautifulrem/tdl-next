from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from helpers_cluster import (
    assert_file_hashes,
    authenticated_cluster,
    download_seeded_file,
    seed_file,
)
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f17_t1_file_reference_expired_refreshes_and_completes(
    runner: TdlRunner,
) -> None:
    """FILE_REFERENCE_EXPIRED triggers origin message refresh and succeeds seamlessly."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=17001,
            dc_id=2,
            size=256 * 1024,
            seed=40,
            file_name="ref.bin",
        )
        cluster.faults.inject_file_reference_expired(times=1)
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha)
        rpc_names = cluster.state.rpc_names
        assert (
            "channels.getMessages" in rpc_names or "messages.getMessages" in rpc_names
        )
        assert any(
            "FILE_REFERENCE_EXPIRED" in item
            for item in cluster.faults.triggered_history
        )


def test_f17_t1_file_migrate_to_dc4_redirects(runner: TdlRunner) -> None:
    """FILE_MIGRATE_4 redirects upload.getFile to DC4 with auth export/import."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=17002,
            dc_id=2,
            size=256 * 1024,
            seed=41,
            file_name="dc4_mig.bin",
        )
        cluster.faults.inject_file_migrate(target_dc=4, times=1, file_id=17002)
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha)
        assert any(
            "upload.getFile@2:rpc_error:FILE_MIGRATE_4" in h
            for h in cluster.faults.triggered_history
        ), f"Expected FILE_MIGRATE_4 on DC2, history={cluster.faults.triggered_history}"
        get_dcs = [e.dc_id for e in cluster.state.rpc_calls("upload.getFile")]
        assert 2 in get_dcs and 4 in get_dcs, (
            f"Expected DC2 -> DC4 migration, got {get_dcs}"
        )
        assert get_dcs.index(2) < get_dcs.index(4), (
            f"Expected initial upload.getFile on DC2 before DC4, got {get_dcs}"
        )
        rpc_names = set(cluster.state.rpc_names)
        assert "auth.exportAuthorization" in rpc_names
        assert "auth.importAuthorization" in rpc_names


def test_f17_t1_takeout_session_lifecycle_complete(runner: TdlRunner) -> None:
    """--takeout initializes takeout session, wraps transfers in invokeWithTakeout, and finishes."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=17003,
            dc_id=2,
            size=256 * 1024,
            seed=42,
            file_name="takeout.bin",
        )
        cluster.clear_audit()

        download_seeded_file(runner, env, expected_sha, "--takeout")

        rpc_names = cluster.state.rpc_names
        assert "account.initTakeoutSession" in rpc_names
        assert "account.finishTakeoutSession" in rpc_names
        get_entries = cluster.state.rpc_calls("upload.getFile")
        assert get_entries and all(e.takeout_id is not None for e in get_entries)


def test_f17_t1_takeout_init_delay_retries_and_succeeds(runner: TdlRunner) -> None:
    """Transient TAKEOUT_INIT_DELAY_X retries and completes takeout download cleanly."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=17004,
            dc_id=2,
            size=128 * 1024,
            seed=43,
            file_name="delay_to.bin",
        )
        cluster.faults.inject_takeout_init_delay(seconds=1, times=1)

        download_seeded_file(runner, env, expected_sha, "--takeout")
        assert any(
            "TAKEOUT_INIT_DELAY_1" in item for item in cluster.faults.triggered_history
        )


def test_f17_t1_takeout_batch_shares_takeout_session(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Multiple files downloaded under --takeout reuse a single active takeout_id."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
        _, sha1 = seed_file(
            cluster,
            file_id=17005,
            dc_id=2,
            size=128 * 1024,
            seed=44,
            msg_id=11,
            file_name="t1.bin",
        )
        _, sha2 = seed_file(
            cluster,
            file_id=17006,
            dc_id=2,
            size=128 * 1024,
            seed=45,
            msg_id=12,
            file_name="t2.bin",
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
                "--takeout",
            ],
            env=env,
            check=True,
        )

        assert_file_hashes(
            non_part_files(out_dir, recursive=False),
            [
                sha1,
                sha2,
            ],
        )
        takeout_ids = {e.takeout_id for e in cluster.state.rpc_calls("upload.getFile")}
        assert len(takeout_ids) == 1 and None not in takeout_ids
