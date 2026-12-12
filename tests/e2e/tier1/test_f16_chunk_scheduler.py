from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f16_t1_small_file_below_chunk_size(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Files smaller than one 512 KiB chunk download in a single aligned request."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster, file_id=16001, dc_id=2, size=10_240, seed=10, file_name="small.bin"
        )
        cluster.state.audit_log.clear()

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir)],
            env=env,
            check=True,
        )

        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 1
        assert files[0].stat().st_size == 10_240
        assert sha256_file(files[0]) == expected_sha
        get_calls = [
            e for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
        ]
        assert len(get_calls) == 1


def test_f16_t1_exact_512kib_and_1mib_boundaries(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Exact 512 KiB and 1 MiB payloads download cleanly with zero alignment errors."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha_512k = seed_file(
            cluster,
            file_id=16002,
            dc_id=2,
            size=524_288,
            seed=11,
            msg_id=11,
            file_name="512k.bin",
        )
        _, sha_1m = seed_file(
            cluster,
            file_id=16003,
            dc_id=2,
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


def test_f16_t1_multi_mib_unaligned_tail_file(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Multi-MiB file with an unaligned tail splits across <= 512 KiB aligned requests."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)
    target_size = 2_500_003

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=16004,
            dc_id=2,
            size=target_size,
            seed=13,
            file_name="unaligned_tail.bin",
        )
        cluster.state.audit_log.clear()

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "-t", "4"],
            env=env,
            check=True,
        )

        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 1
        assert files[0].stat().st_size == target_size
        assert sha256_file(files[0]) == expected_sha
        get_calls = [
            e for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
        ]
        assert len(get_calls) >= 5


def test_f16_t1_queries_app_config_and_threads_limit_flags(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Batch downloads honor -l/-t concurrency flags and query help.getAppConfig hints."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        expected_shas: set[str] = set()
        urls: list[str] = []
        for idx in range(3):
            msg_id = 11 + idx
            _, sha = seed_file(
                cluster,
                file_id=16010 + idx,
                dc_id=2,
                size=524_288,
                seed=20 + idx,
                msg_id=msg_id,
                file_name=f"batch_{idx}.bin",
            )
            expected_shas.add(sha)
            urls.extend(["-u", f"https://t.me/c/2001/{msg_id}"])

        runner.run(
            ["dl", *urls, "-d", str(out_dir), "-l", "2", "-t", "2"],
            env=env,
            check=True,
        )

        actual_shas = {sha256_file(p) for p in non_part_files(out_dir, recursive=False)}
        assert actual_shas == expected_shas
        rpc_names = {e.rpc_name for e in cluster.state.audit_log}
        assert "help.getAppConfig" in rpc_names


def test_f16_t1_delay_flag_enforces_pacing(runner: TdlRunner, sandbox: Sandbox) -> None:
    """--delay introduces measurable pacing between sequential/queued tasks."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha1 = seed_file(
            cluster,
            file_id=16020,
            dc_id=2,
            size=65_536,
            seed=30,
            msg_id=11,
            file_name="d1.bin",
        )
        _, sha2 = seed_file(
            cluster,
            file_id=16021,
            dc_id=2,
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
        actual_shas = {sha256_file(p) for p in non_part_files(out_dir, recursive=False)}
        assert actual_shas == {sha1, sha2}
