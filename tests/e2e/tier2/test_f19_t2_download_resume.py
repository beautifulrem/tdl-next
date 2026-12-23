from __future__ import annotations

import json
import os
import signal
import sqlite3
import time
from contextlib import closing
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule
from helpers_cluster import authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files, part_files
from helpers_state import tdln_db, wait_chunks_committed

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_resume_refetches_only_the_corrupt_middle_chunk(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    block = 128 * 1024
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir()
    target = out_dir / "photo.png"
    target.write_bytes(b"occupied")
    args = [
        "dl",
        "-u",
        "https://t.me/c/2001/11",
        "-d",
        str(out_dir),
        "--template",
        "photo.bin",
        "--rewrite-ext",
        "--size",
        str(block),
        "--json",
    ]
    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=19102,
            size=3 * block,
            seed=141,
            file_name="photo.bin",
            magic_prefix=b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
        )
        runner.run(args, env=env).assert_exit(2)
        (staged,) = part_files(out_dir)
        # Keep the length, the first 4 KiB and the tail intact.
        with staged.open("r+b") as f:
            f.seek(block)
            f.write(bytes(block))
        cluster.clear_audit()
        receipt = runner.run([*args, "--overwrite"], env=env, check=True).json()
        assert sha256_file(target) == expected_sha
        assert receipt["completed"][0]["resumed_bytes"] == 2 * block
        assert cluster.state.rpc_names.count("upload.getFile") == 1
        assert not staged.exists()


def test_rewrite_conflict_reuses_staging(runner: TdlRunner, sandbox: Sandbox) -> None:
    """A --rewrite-ext name conflict keeps staged bytes; --overwrite reuses them offline."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)
    png_magic = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"
    args = [
        "dl",
        "-u",
        "https://t.me/c/2001/11",
        "-d",
        str(out_dir),
        "--template",
        "file.bin",
        "--rewrite-ext",
        "--json",
    ]

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=19101,
            size=65_536,
            seed=140,
            file_name="photo.bin",
            magic_prefix=png_magic,
        )
        target = out_dir / "file.png"
        target.write_bytes(b"old")

        for expected_chunks in (1, 0):
            cluster.clear_audit()
            failed = runner.run([*args, "--progress-jsonl"], env=env)
            failed.assert_exit(2)
            terminal = [
                evt
                for evt in map(json.loads, failed.stderr.splitlines())
                if evt.get("type") == "progress" and evt.get("state") == "failed"
            ]
            assert terminal and all(
                e["bytes_done"] == e["total_bytes"] == 65_536
                and e["active_workers"] == 0
                and e["chunks_done"] == e["total_chunks"] == expected_chunks
                for e in terminal
            ), terminal
            assert not (out_dir / "file.bin").exists() and target.read_bytes() == b"old"
            assert len(part_files(out_dir)) == 1
            if not expected_chunks:
                assert "upload.getFile" not in cluster.state.rpc_names

        if os.name == "posix" and os.geteuid() != 0:
            # The new process can verify the staged bytes, but cannot open
            # them for writing. The failure still reports the verified count.
            (staging,) = part_files(out_dir)
            staging.chmod(0o444)
            try:
                read_only = runner.run(
                    [*args, "--overwrite", "--progress-jsonl"], env=env
                )
            finally:
                staging.chmod(0o600)
            assert read_only.returncode != 0
            failed_events = [
                event
                for event in map(json.loads, read_only.stderr.splitlines())
                if event.get("type") == "progress" and event.get("state") == "failed"
            ]
            assert failed_events and all(
                e["bytes_done"] == e["total_bytes"] == 65_536 for e in failed_events
            ), failed_events
            assert target.read_bytes() == b"old"

        original = out_dir / "file.bin"
        original.write_bytes(b"keep this file")
        cluster.clear_audit()
        retry = runner.run(
            [*args, "--overwrite", "--progress-jsonl"], env=env, check=True
        )
        r = retry.json()
        terminal = [
            evt
            for evt in map(json.loads, retry.stderr.splitlines())
            if evt.get("type") == "progress" and evt.get("state") == "completed"
        ]
        assert terminal and all(
            e["chunks_done"] == e["total_chunks"] == 0
            and e["bytes_done"] == e["total_bytes"] == 65_536
            for e in terminal
        )
        assert original.read_bytes() == b"keep this file"
        assert r["completed"][0]["resumed_bytes"] == 65_536
        assert sha256_file(target) == expected_sha and not part_files(out_dir)
        assert "upload.getFile" not in cluster.state.rpc_names


def test_queued_download_reuses_a_retry_paused_by_another_process(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    out = sandbox.workdir / "queued"
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(cluster, file_id=19601, msg_id=11, file_name="first.bin")
        _, expected = seed_file(
            cluster, file_id=19602, msg_id=12, file_name="retry.bin", size=2 << 20
        )
        first = "https://t.me/c/2001/11"
        retry = "https://t.me/c/2001/12"
        args = ["dl", "-d", str(out), "-t", "1", "--template", "{{ .FileName }}"]
        runner.run([*args, "-u", retry], env=env, check=True)
        (out / "retry.bin").unlink()
        database = tdln_db(sandbox)

        with closing(sqlite3.connect(database)) as db:
            batch = runner.spawn(
                [*args, "-u", first, "-u", retry, "-l", "1", "--delay", "2s", "--json"],
                env=env,
            )
            deadline = time.monotonic() + 10
            while db.execute(
                "SELECT count(*) FROM tasks WHERE state='completed'"
            ).fetchone() != (2,):
                assert batch.poll() is None and time.monotonic() < deadline
                time.sleep(0.02)
            # Hold the batch between items until the independent retry is paused.
            batch.send_signal(signal.SIGSTOP)
            try:
                cluster.faults.inject_stall("upload.getFile", stall_seconds=0, times=1)
                cluster.faults.inject_stall("upload.getFile", stall_seconds=10, times=1)
                other = runner.spawn([*args, "-u", retry], env=env)
                wait_chunks_committed(sandbox, out)
                runner.collect(other, sig=signal.SIGINT, timeout=15).assert_exit(130)
                (paused,) = db.execute(
                    "SELECT id FROM tasks WHERE state='paused'"
                ).fetchall()
                committed = wait_chunks_committed(sandbox, out)
                cluster.faults.clear()
            finally:
                batch.send_signal(signal.SIGCONT)
            completed = (
                runner.collect(batch, timeout=20).assert_ok().json()["completed"]
            )
            assert [item["resumed_bytes"] for item in completed] == [0, committed]
            assert sha256_file(out / "retry.bin") == expected
            assert db.execute(
                "SELECT state FROM tasks WHERE id=?", paused
            ).fetchone() == ("completed",)
            assert not part_files(out)
            assert not db.execute(
                "SELECT 1 FROM app_metadata WHERE key GLOB 'dl_retry:*'"
            ).fetchone()


def test_interrupted_batch_reports_finished_files(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    args = ["dl", "-l", "1", "-d", "out", "--json"]
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(sandbox))) as db,
    ):
        for msg_id in (11, 12):
            seed_file(cluster, file_id=19300 + msg_id, msg_id=msg_id, size=4096)
            args += ["-u", f"https://t.me/c/2001/{msg_id}"]
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=10, times=1)
        batch = runner.spawn(args, env=env)
        deadline = time.monotonic() + 10
        while (
            db.execute("SELECT count(*) FROM tasks WHERE state='running'").fetchone(),
            db.execute("SELECT count(*) FROM tasks WHERE state='completed'").fetchone(),
        ) != ((1,), (1,)):
            assert batch.poll() is None and time.monotonic() < deadline
            time.sleep(0.02)
        result = runner.collect(batch, sig=signal.SIGINT, timeout=15).assert_exit(130)

    summary = result.json()
    (done,) = summary["completed"]
    assert (done["peer_kind"], done["peer_id"]) == ("channel", 2001)
    assert os.path.exists(done["destination"])
    assert summary["incomplete"]


def test_f19_t2_sigkill_continue_and_restart_resume(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """SIGKILL mid-download leaves partial state; --continue resumes and --restart redownloads."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with authenticated_cluster(runner) as (cluster, env):
        _, expected_sha = seed_file(
            cluster,
            file_id=19150,
            size=2 * 1024 * 1024,
            seed=190,
            file_name="resume.bin",
        )
        cluster.faults.inject_stall(
            "upload.getFile", stall_seconds=0.5, dc_id=2, times=8
        )

        proc1 = runner.spawn(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "-t", "1"],
            env=env,
        )
        wait_chunks_committed(sandbox, out_dir)
        runner.collect(proc1, sig=signal.SIGKILL, timeout=5.0)
        assert not non_part_files(out_dir, recursive=False)

        # A --continue whose first missing chunk never succeeds must still report the
        # validated resumed bytes instead of starting at zero progress.
        committed = wait_chunks_committed(sandbox, out_dir)
        cluster.faults.clear()
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=500,
                error_message="RPC_CALL_FAIL",
                remaining=None,
            )
        )
        failed = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-d",
                str(out_dir),
                "--continue",
                "-t",
                "1",
                "--progress-jsonl",
                "--reconnect-timeout",
                "2s",
            ],
            env=env,
            timeout=20.0,
        )
        assert failed.returncode != 0
        terminal = [
            evt
            for evt in map(json.loads, failed.stderr.splitlines())
            if evt.get("type") == "progress" and evt.get("state") == "failed"
        ]
        assert terminal and all(
            e["bytes_done"] == committed
            and committed > 0
            and e["chunks_done"] == 0
            and e["total_chunks"] > 0
            and e["active_workers"] == 0
            for e in terminal
        ), terminal

        cluster.faults.clear()
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--continue"],
            env=env,
            check=True,
        )
        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert not part_files(out_dir, recursive=False)

        # Remove finalized file, kill a second run mid-way, then verify --restart completes cleanly.
        files[0].unlink()
        cluster.faults.inject_stall(
            "upload.getFile", stall_seconds=0.5, dc_id=2, times=8
        )
        proc2 = runner.spawn(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "-t", "1"],
            env=env,
        )
        wait_chunks_committed(sandbox, out_dir)
        runner.collect(proc2, sig=signal.SIGKILL, timeout=5.0)

        cluster.faults.clear()
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--restart"],
            env=env,
            check=True,
        )
        restarted = non_part_files(out_dir, recursive=False)
        assert len(restarted) == 1
        assert sha256_file(restarted[0]) == expected_sha
        assert not part_files(out_dir, recursive=False)
