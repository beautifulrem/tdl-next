"""Feature F10 (Tier 1): SQLite WAL persistence & crash recovery (chunk bitmaps, SIGKILL)."""

from __future__ import annotations

import hashlib
import signal
from typing import TYPE_CHECKING

import pytest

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

pytestmark = pytest.mark.tier1


def test_f10_t1_sqlite_uses_wal_mode_and_passes_integrity_check(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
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

        downloaded = [p for p in out_dir.rglob("*") if p.is_file()]
        assert len(downloaded) == 1
        assert hashlib.sha256(downloaded[0].read_bytes()).hexdigest() == sha_expected

        dbs = find_sqlite_dbs(sandbox)
        assert dbs, "Expected at least one SQLite database in sandbox"
        for db in dbs:
            journal_mode, integrity = inspect_sqlite_wal_and_integrity(db)
            assert journal_mode == "wal"
            assert integrity == "ok"


def test_f10_t1_sigkill_mid_download_leaves_part_and_resumes_only_remaining_chunks(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=7102,
            file_name="resume_2mb.bin",
            size=2 * 1024 * 1024,
            seed=22,
            msg_id=11,
        )
        seed_mock_media(
            cluster, file_id=7199, file_name="notes.txt", size=4096, msg_id=12
        )
        # Allow 1st upload.getFile to succeed, then stall on 2nd so SIGKILL hits mid-transfer
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=4.0, times=1)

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
        proc = runner.spawn(args, env=env)
        wait_chunks_committed(sandbox, out_dir)
        runner.kill_and_collect(proc, signal.SIGKILL)
        committed = wait_chunks_committed(sandbox, out_dir)

        assert list(out_dir.rglob("*.part")), (
            "Expected .part file after SIGKILL mid-download"
        )
        cluster.faults.clear()
        pre_resume_calls = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
        )

        result = runner.run(
            [*args, "--continue", "--jsonl"],
            env=env,
        ).assert_ok()

        post_resume_calls = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
        )
        resumed_chunks = post_resume_calls - pre_resume_calls
        assert 1 <= resumed_chunks < 4, (
            f"Expected < 4 remaining chunks after resume, got {resumed_chunks}"
        )
        assert not list(out_dir.rglob("*.part"))
        final_files = [p for p in out_dir.rglob("*") if p.is_file()]
        assert len(final_files) == 1
        assert hashlib.sha256(final_files[0].read_bytes()).hexdigest() == sha_expected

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
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
            file_id=7103,
            file_name="restart_2mb.bin",
            size=2 * 1024 * 1024,
            seed=33,
            msg_id=11,
        )
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=4.0, times=1)

        out_dir = sandbox.workdir / "out_restart"
        out_dir.mkdir(parents=True, exist_ok=True)
        proc = runner.spawn(
            ["dl", "-u", "https://t.me/testchannel/11", "-t", "1", "-d", str(out_dir)],
            env=env,
        )
        wait_chunks_committed(sandbox, out_dir)
        runner.kill_and_collect(proc, signal.SIGKILL)

        cluster.faults.clear()
        pre_restart_calls = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
        )

        result = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-t",
                "1",
                "-d",
                str(out_dir),
                "--restart",
                "--jsonl",
            ],
            env=env,
        ).assert_ok()

        post_restart_calls = sum(
            1 for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
        )
        assert (post_restart_calls - pre_restart_calls) >= 4
        final_files = [p for p in out_dir.rglob("*") if p.is_file()]
        assert len(final_files) == 1
        assert hashlib.sha256(final_files[0].read_bytes()).hexdigest() == sha_expected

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
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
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
        final_files = [p for p in out_dir.rglob("*") if p.is_file()]
        assert len(final_files) == 1
        assert hashlib.sha256(final_files[0].read_bytes()).hexdigest() == sha_expected

        dbs = find_sqlite_dbs(sandbox)
        assert dbs
        for db in dbs:
            journal_mode, integrity = inspect_sqlite_wal_and_integrity(db)
            assert journal_mode == "wal"
            assert integrity == "ok"


def test_f10_t1_concurrent_read_while_active_transfer_writes_wal(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster, pty=True)
        _msg, _data, sha_expected = seed_mock_media(
            cluster,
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

        stdout_b, stderr_b = proc.communicate(timeout=20.0)
        assert proc.returncode == 0, (
            f"Background dl failed ({proc.returncode}):\n"
            f"{stdout_b.decode('utf-8', errors='replace')}\n"
            f"{stderr_b.decode('utf-8', errors='replace')}"
        )
        final_files = [p for p in out_dir.rglob("*") if p.is_file()]
        assert len(final_files) == 1
        assert hashlib.sha256(final_files[0].read_bytes()).hexdigest() == sha_expected
