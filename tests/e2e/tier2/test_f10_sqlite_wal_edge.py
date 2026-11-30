"""Feature F10 (Tier 2): Corrupt SQLite/WAL handling, missing/mismatched `.part`, repeated SIGKILL."""

from __future__ import annotations

import hashlib
import signal
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_corrupted_sqlite
from harness.mock_dc_client import MultiDcMockCluster
from helpers_state import (
    find_sqlite_dbs,
    inspect_sqlite_wal_and_integrity,
    seed_authenticated_env,
    seed_mock_media,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def _wait_until_chunk_and_part(
    cluster: MultiDcMockCluster,
    out_dir: Path,
    *,
    min_chunks: int,
    timeout: float = 10.0,
) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        fetched = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
        )
        parts = list(out_dir.rglob("*.part"))
        if fetched >= min_chunks and parts:
            return
        time.sleep(0.03)
    raise TimeoutError(
        f"Timed out waiting for >= {min_chunks} upload.getFile calls and .part file"
    )


def test_f10_t2_corrupted_sqlite_db_detected_without_panic(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        dbs = find_sqlite_dbs(sandbox)
        assert dbs, "Expected SQLite DB to exist after login"
        for db in dbs:
            write_corrupted_sqlite(db)

        acct_res = runner.run(["account", "ls", "--json"])
        assert acct_res.returncode != 0
        assert "panicked at" not in (acct_res.stdout + acct_res.stderr).lower()

        dl_res = runner.run(
            ["dl", "-u", "https://t.me/testchannel/11", "-d", str(sandbox.workdir / "out")],
            env=env,
        )
        assert dl_res.returncode != 0
        assert "panicked at" not in (dl_res.stdout + dl_res.stderr).lower()


def test_f10_t2_truncated_or_garbage_wal_file_recovery(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        seed_authenticated_env(cluster, sandbox, tdl_bin)

    dbs = find_sqlite_dbs(sandbox)
    assert dbs
    for db in dbs:
        wal_path = Path(f"{db}-wal")
        wal_path.write_bytes(b"\xde\xad\xbe\xef" * 128)

    res = runner.run(["account", "ls", "--json"])
    combined = (res.stdout + res.stderr).lower()
    assert "panicked at" not in combined
    if res.returncode == 0:
        assert res.json() is not None
    else:
        assert len(combined.strip()) > 0


def test_f10_t2_missing_part_file_on_continue_falls_back_cleanly(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=7203,
            file_name="missing_part.bin",
            size=2 * 1024 * 1024,
            seed=66,
            msg_id=11,
        )
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=4.0, times=1)

        out_dir = sandbox.workdir / "out_missing_part"
        out_dir.mkdir(parents=True, exist_ok=True)
        proc = runner.spawn(
            ["dl", "-u", "https://t.me/testchannel/11", "-t", "1", "-d", str(out_dir)],
            env=env,
        )
        _wait_until_chunk_and_part(cluster, out_dir, min_chunks=1)
        time.sleep(0.15)
        runner.kill_and_collect(proc, signal.SIGKILL)

        # Delete .part files while SQLite chunk bitmap still records partial progress
        part_files = list(out_dir.rglob("*.part"))
        assert part_files
        for part in part_files:
            part.unlink()

        cluster.faults.clear()
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-t",
                "1",
                "-d",
                str(out_dir),
                "--continue",
            ],
            env=env,
        ).assert_ok()

        final_files = [p for p in out_dir.rglob("*") if p.is_file()]
        assert len(final_files) == 1
        assert hashlib.sha256(final_files[0].read_bytes()).hexdigest() == sha_expected


def test_f10_t2_size_or_hash_mismatch_part_file_restarts_cleanly(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=7204,
            file_name="corrupt_part.bin",
            size=2 * 1024 * 1024,
            seed=77,
            msg_id=11,
        )
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=4.0, times=1)

        out_dir = sandbox.workdir / "out_corrupt_part"
        out_dir.mkdir(parents=True, exist_ok=True)
        proc = runner.spawn(
            ["dl", "-u", "https://t.me/testchannel/11", "-t", "1", "-d", str(out_dir)],
            env=env,
        )
        _wait_until_chunk_and_part(cluster, out_dir, min_chunks=1)
        time.sleep(0.15)
        runner.kill_and_collect(proc, signal.SIGKILL)

        part_files = list(out_dir.rglob("*.part"))
        assert part_files
        # Corrupt/truncate the .part file on disk before resuming
        for part in part_files:
            part.write_bytes(b"CORRUPTED_PART_HEADER")

        cluster.faults.clear()
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-t",
                "1",
                "-d",
                str(out_dir),
                "--continue",
            ],
            env=env,
        ).assert_ok()

        final_files = [p for p in out_dir.rglob("*") if p.is_file()]
        assert len(final_files) == 1
        assert hashlib.sha256(final_files[0].read_bytes()).hexdigest() == sha_expected


def test_f10_t2_repeated_sigkill_cycles_preserve_db_integrity(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = seed_authenticated_env(cluster, sandbox, tdl_bin)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=7205,
            file_name="multi_kill_4mb.bin",
            size=4 * 1024 * 1024,
            seed=88,
            msg_id=11,
        )
        out_dir = sandbox.workdir / "out_multi_kill"
        out_dir.mkdir(parents=True, exist_ok=True)

        # Cycle 1: SIGKILL after >= 1 chunk
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=4.0, times=1)
        proc1 = runner.spawn(
            ["dl", "-u", "https://t.me/testchannel/11", "-t", "1", "-d", str(out_dir)],
            env=env,
        )
        _wait_until_chunk_and_part(cluster, out_dir, min_chunks=1)
        time.sleep(0.15)
        runner.kill_and_collect(proc1, signal.SIGKILL)

        # Cycle 2: --continue, then SIGKILL after >= 1 more chunk
        cluster.faults.clear()
        before_cycle2 = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
        )
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=4.0, times=1)
        proc2 = runner.spawn(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-t",
                "1",
                "-d",
                str(out_dir),
                "--continue",
            ],
            env=env,
        )
        _wait_until_chunk_and_part(cluster, out_dir, min_chunks=before_cycle2 + 1)
        time.sleep(0.15)
        runner.kill_and_collect(proc2, signal.SIGKILL)

        # Cycle 3: final --continue to completion
        cluster.faults.clear()
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-t",
                "1",
                "-d",
                str(out_dir),
                "--continue",
            ],
            env=env,
        ).assert_ok()

        assert not list(out_dir.rglob("*.part"))
        final_files = [p for p in out_dir.rglob("*") if p.is_file()]
        assert len(final_files) == 1
        assert hashlib.sha256(final_files[0].read_bytes()).hexdigest() == sha_expected

        dbs = find_sqlite_dbs(sandbox)
        assert dbs
        for db in dbs:
            journal_mode, integrity = inspect_sqlite_wal_and_integrity(db)
            assert journal_mode == "wal"
            assert integrity == "ok"
