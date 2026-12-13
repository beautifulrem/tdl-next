"""Feature F10 (Tier 2): Corrupt SQLite/WAL handling, missing/mismatched `.part`, repeated SIGKILL."""

from __future__ import annotations

import hashlib
import json
import signal
import sqlite3
import subprocess
import time
from contextlib import closing
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_corrupted_sqlite
from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster
from helpers_state import (
    find_sqlite_dbs,
    inspect_sqlite_wal_and_integrity,
    seed_mock_media,
    wait_chunks_committed,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_signal_during_shutdown_interrupts_a_busy_wal_checkpoint(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        (db,) = [p for p in find_sqlite_dbs(sandbox) if p.name == "tdln.sqlite"]
        target = sandbox.workdir / "history.json"
        with closing(sqlite3.connect(db)) as reader:
            # Pin a read snapshot through shutdown. The command can export
            # and persist its peer cache, but the WAL cannot be truncated.
            reader.execute("BEGIN")
            reader.execute("SELECT COUNT(*) FROM sqlite_schema").fetchone()
            proc = runner.spawn(
                [
                    "chat",
                    "export",
                    "-c",
                    "testchannel",
                    "-T",
                    "last",
                    "-i",
                    "1",
                    "--all",
                    "-o",
                    str(target),
                    "--json-errors",
                ],
                env=env,
            )
            deadline = time.monotonic() + 10
            while not target.exists():
                assert proc.poll() is None and time.monotonic() < deadline
                time.sleep(0.01)
            with pytest.raises(subprocess.TimeoutExpired):
                proc.wait(timeout=0.15)
            res = runner.kill_and_collect(proc, sig=signal.SIGTERM, timeout=2)
            res.assert_exit(143)
            assert json.loads(res.stderr.splitlines()[-1])["category"] == "signal"
            assert json.loads(target.read_text())["messages"][0]["id"] == 10
            reader.rollback()
            assert reader.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        runner.run(["account", "ls", "--json"], env=env, check=True)


def test_f10_t2_corrupted_sqlite_db_detected_without_panic(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        dbs = find_sqlite_dbs(sandbox)
        assert dbs, "Expected SQLite DB to exist after login"
        for db in dbs:
            write_corrupted_sqlite(db)

        acct_res = runner.run(["account", "ls", "--json"])
        assert acct_res.returncode != 0
        assert "panicked at" not in (acct_res.stdout + acct_res.stderr).lower()

        dl_res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-d",
                str(sandbox.workdir / "out"),
            ],
            env=env,
        )
        assert dl_res.returncode != 0
        assert "panicked at" not in (dl_res.stdout + dl_res.stderr).lower()


def test_f10_t2_truncated_or_garbage_wal_file_recovery(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        bootstrap_authenticated_cluster(runner, cluster, pty=True)

    dbs = find_sqlite_dbs(sandbox)
    assert dbs
    for db in dbs:
        wal_path = Path(f"{db}-wal")
        wal_path.write_bytes(b"\xde\xad\xbe\xef" * 128)

    res = runner.run(["account", "ls", "--json"])
    combined = (res.stdout + res.stderr).lower()
    assert "panicked at" not in combined
    res.assert_ok()
    accounts = res.json()
    assert isinstance(accounts, list)
    assert any(row.get("namespace") == "default" for row in accounts)
    for db in dbs:
        assert inspect_sqlite_wal_and_integrity(db) == ("wal", "ok")


def test_f10_t2_missing_part_file_on_continue_falls_back_cleanly(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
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
        wait_chunks_committed(sandbox, out_dir)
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
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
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
        wait_chunks_committed(sandbox, out_dir)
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
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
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
        committed = wait_chunks_committed(sandbox, out_dir)
        runner.kill_and_collect(proc1, signal.SIGKILL)

        # Cycle 2: --continue, then SIGKILL after >= 1 more chunk
        cluster.faults.clear()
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
        wait_chunks_committed(sandbox, out_dir, min_bytes=committed + 1)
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
