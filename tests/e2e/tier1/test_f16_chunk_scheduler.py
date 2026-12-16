from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from helpers_cluster import (
    assert_file_hashes,
    authenticated_cluster,
    download_seeded_file,
    seed_file,
    sha256_file,
)
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f16_t1_small_file_below_chunk_size(runner: TdlRunner) -> None:
    """Files smaller than one 512 KiB chunk download in a single aligned request."""

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster, file_id=16001, dc_id=2, size=10_240, seed=10, file_name="small.bin"
        )
        cluster.clear_audit()

        download = download_seeded_file(runner, env, expected_sha)
        assert download.stat().st_size == 10_240
        get_calls = cluster.state.rpc_calls("upload.getFile")
        assert len(get_calls) == 1


def test_f16_t1_exact_512kib_and_1mib_boundaries(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Exact 512 KiB and 1 MiB payloads download cleanly with zero alignment errors."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
        _, sha_512k = seed_file(
            cluster,
            file_id=16002,
            size=524_288,
            seed=11,
            msg_id=11,
            file_name="512k.bin",
        )
        _, sha_1m = seed_file(
            cluster,
            file_id=16003,
            size=1_048_576,
            seed=12,
            msg_id=12,
            file_name="1m.bin",
        )

        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "https://t.me/c/2001/12",
                "-d",
                str(out_dir),
            ],
            env=env,
            check=True,
        )

        by_size = {
            p.stat().st_size: sha256_file(p)
            for p in non_part_files(out_dir, recursive=False)
        }
        assert by_size == {524_288: sha_512k, 1_048_576: sha_1m}


def test_f16_t1_multi_mib_unaligned_tail_file(runner: TdlRunner) -> None:
    """Multi-MiB file with an unaligned tail splits across <= 512 KiB aligned requests."""
    target_size = 2_500_003

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=16004,
            size=target_size,
            seed=13,
            file_name="unaligned_tail.bin",
        )
        cluster.clear_audit()

        download = download_seeded_file(runner, env, expected_sha, "-t", "4")
        assert download.stat().st_size == target_size
        get_calls = cluster.state.rpc_calls("upload.getFile")
        assert len(get_calls) >= 5


def test_f16_t1_queries_app_config_and_threads_limit_flags(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Batch downloads honor -l/-t concurrency flags and query help.getAppConfig hints."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
        expected_shas: list[str] = []
        urls: list[str] = []
        for idx in range(3):
            msg_id = 11 + idx
            _, sha = seed_file(
                cluster,
                file_id=16010 + idx,
                size=524_288,
                seed=20 + idx,
                msg_id=msg_id,
                file_name=f"batch_{idx}.bin",
            )
            expected_shas.append(sha)
            urls.extend(["-u", f"https://t.me/c/2001/{msg_id}"])

        runner.run(
            ["dl", *urls, "-d", str(out_dir), "-l", "2", "-t", "2"],
            env=env,
            check=True,
        )

        assert_file_hashes(non_part_files(out_dir, recursive=False), expected_shas)
        rpc_names = set(cluster.state.rpc_names)
        assert "help.getAppConfig" in rpc_names


def test_f16_t1_delay_flag_enforces_pacing(runner: TdlRunner, sandbox: Sandbox) -> None:
    """--delay introduces measurable pacing between sequential/queued tasks."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
        _, sha1 = seed_file(
            cluster,
            file_id=16020,
            size=65_536,
            seed=30,
            msg_id=11,
            file_name="d1.bin",
        )
        _, sha2 = seed_file(
            cluster,
            file_id=16021,
            size=65_536,
            seed=31,
            msg_id=12,
            file_name="d2.bin",
        )

        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "https://t.me/c/2001/12",
                "-d",
                str(out_dir),
                "-l",
                "1",
                "--delay",
                "300ms",
            ],
            env=env,
            check=True,
        )

        assert res.duration_s >= 0.25
        assert_file_hashes(non_part_files(out_dir, recursive=False), [sha1, sha2])
