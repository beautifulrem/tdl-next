"""Feature F10 (Tier 1): SQLite WAL persistence & crash recovery (chunk bitmaps, SIGKILL)."""

from __future__ import annotations

import sqlite3
from contextlib import closing
from typing import TYPE_CHECKING

import pytest

from helpers_cluster import authenticated_cluster, seed_file, sha256_file
from helpers_state import (
    find_sqlite_dbs,
    inspect_sqlite_wal_and_integrity,
    interrupt_download_after_commit,
    tdln_db,
    wait_chunks_committed,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def test_f10_t1_sqlite_uses_wal_mode_and_passes_integrity_check(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, sha_expected = seed_file(
            cluster,
            dc_id=1,
            file_id=7101,
            file_name="wal_check.bin",
            size=1_048_576,
            seed=11,
            msg_id=11,
        )
        out_dir = sandbox.workdir / "out"
        runner.run(
            ["dl", "-u", "https://t.me/testchannel/11", "-d", str(out_dir)],
            env=env,
        ).assert_ok()

        (file,) = [p for p in out_dir.rglob("*") if p.is_file()]
        assert sha256_file(file) == sha_expected

        dbs = find_sqlite_dbs(sandbox)
        assert dbs, "Expected at least one SQLite database in sandbox"
        for db in dbs:
            assert inspect_sqlite_wal_and_integrity(db) == ("wal", "ok")


def test_f10_t1_sigkill_mid_download_leaves_part_and_resumes_only_remaining_chunks(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, sha_expected = seed_file(
            cluster,
            dc_id=1,
            file_id=7102,
            file_name="resume_2mb.bin",
            size=2 * 1024 * 1024,
            seed=22,
            msg_id=11,
        )
        seed_file(
            cluster, dc_id=1, file_id=7199, file_name="notes.txt", size=4096, msg_id=12
        )
        out_dir = sandbox.workdir / "out_resume"
        out_dir.mkdir(parents=True, exist_ok=True)
        args = [
            "dl",
            "-u",
            "https://t.me/testchannel/11",
            "-u",
            "https://t.me/testchannel/12",
            "--include",
            "bin",
            "-t",
            "1",
            "-d",
            str(out_dir),
        ]
        committed = interrupt_download_after_commit(runner, cluster, args, env, out_dir)
        assert list(out_dir.rglob("*.part")), "Expected .part file after SIGKILL"
        pre_resume_calls = cluster.state.rpc_names.count("upload.getFile")

        result = runner.run(
            [*args, "--continue", "--jsonl"],
            env=env,
        ).assert_ok()

        post_resume_calls = cluster.state.rpc_names.count("upload.getFile")
        resumed_chunks = post_resume_calls - pre_resume_calls
        assert 1 <= resumed_chunks < 4, (
            f"Expected < 4 remaining chunks after resume, got {resumed_chunks}"
        )
        assert not list(out_dir.rglob("*.part"))
        (file,) = [p for p in out_dir.rglob("*") if p.is_file()]
        assert sha256_file(file) == sha_expected

        item, summary = result.jsonl()
        assert item["resumed_bytes"] == committed
        assert 0 < committed < item["total_bytes"] == 2 * 1024 * 1024
        assert summary["completed"] == [item]
        assert summary["skipped_filtered"] == 1
        assert summary["failed"] == []
        assert "done: " in result.stderr and "resume_2mb.bin" in result.stderr


def test_f10_t1_restart_flag_discards_partial_bitmap_and_redownloads(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, sha_expected = seed_file(
            cluster,
            dc_id=1,
            file_id=7103,
            file_name="restart_2mb.bin",
            size=2 * 1024 * 1024,
            seed=33,
            msg_id=11,
        )
        out_dir = sandbox.workdir / "out_restart"
        out_dir.mkdir(parents=True, exist_ok=True)
        args = [
            "dl",
            "-u",
            "https://t.me/testchannel/11",
            "-t",
            "1",
            "-d",
            str(out_dir),
        ]
        interrupt_download_after_commit(runner, cluster, args, env, out_dir)
        pre_restart_calls = cluster.state.rpc_names.count("upload.getFile")

        result = runner.run([*args, "--restart", "--jsonl"], env=env).assert_ok()

        post_restart_calls = cluster.state.rpc_names.count("upload.getFile")
        assert (post_restart_calls - pre_restart_calls) >= 4
        (file,) = [p for p in out_dir.rglob("*") if p.is_file()]
        assert sha256_file(file) == sha_expected

        item, summary = result.jsonl()
        assert item["resumed_bytes"] == 0
        assert item["total_bytes"] == 2 * 1024 * 1024
        assert summary["completed"] == [item]
        assert summary["failed"] == []
        assert "done: " in result.stderr and "restart_2mb.bin" in result.stderr
        assert not list(out_dir.rglob("*.part"))


def test_f10_t1_completed_download_leaves_zero_stale_part_files_and_marks_task_completed(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, sha_expected = seed_file(
            cluster,
            dc_id=1,
            file_id=7104,
            file_name="clean_512k.bin",
            size=512 * 1024,
            seed=44,
            msg_id=11,
        )
        out_dir = sandbox.workdir / "out_clean"
        runner.run(
            ["dl", "-u", "https://t.me/testchannel/11", "-d", str(out_dir)],
            env=env,
        ).assert_ok()

        assert not list(out_dir.rglob("*.part"))
        (file,) = [p for p in out_dir.rglob("*") if p.is_file()]
        assert sha256_file(file) == sha_expected

        dbs = find_sqlite_dbs(sandbox)
        assert dbs
        for db in dbs:
            assert inspect_sqlite_wal_and_integrity(db) == ("wal", "ok")
        with closing(
            sqlite3.connect(tdln_db(sandbox).as_uri() + "?mode=ro", uri=True)
        ) as conn:
            rows = conn.execute(
                "SELECT t.state, b.completed_bytes, h.final_state, h.total_bytes "
                "FROM tasks t JOIN chunk_bitmaps b ON b.task_id=t.id "
                "JOIN transfer_history h ON h.task_id=t.id WHERE t.kind='download'"
            ).fetchall()
            assert rows == [
                ("completed", file.stat().st_size, "completed", file.stat().st_size)
            ]


def test_f10_t1_concurrent_read_while_active_transfer_writes_wal(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with authenticated_cluster(runner, pty=True) as (cluster, env):
        _, sha_expected = seed_file(
            cluster,
            dc_id=1,
            file_id=7105,
            file_name="concurrent_wal.bin",
            size=2 * 1024 * 1024,
            seed=55,
            msg_id=11,
        )
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=1.5, times=1)

        out_dir = sandbox.workdir / "out_concurrent"
        out_dir.mkdir(parents=True, exist_ok=True)
        proc = runner.spawn(
            ["dl", "-u", "https://t.me/testchannel/11", "-t", "1", "-d", str(out_dir)],
            env=env,
        )
        wait_chunks_committed(sandbox, out_dir)

        # The read must not queue behind the writer: it has to finish while the
        # download is still parked in its 1.5s stall, not after the download exits.
        runner.run(["account", "ls", "--json"], timeout=5.0).assert_ok()
        assert proc.poll() is None, (
            "account ls only returned after the download finished"
        )

        runner.collect(proc, timeout=20).assert_ok()
        (file,) = [p for p in out_dir.rglob("*") if p.is_file()]
        assert sha256_file(file) == sha_expected
