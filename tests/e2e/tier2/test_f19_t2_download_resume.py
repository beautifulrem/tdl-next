from __future__ import annotations

import json
import os
import select
import signal
import sqlite3
import subprocess
import sys
import time
from contextlib import closing
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule
from helpers_cluster import authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files, part_files
from helpers_pty import wait_for_cluster_rpc
from helpers_state import tdln_db, wait_chunks_committed

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


@pytest.mark.skipif(
    os.name != "posix" or os.geteuid() == 0, reason="requires directory permissions"
)
@pytest.mark.parametrize(
    "checked, failure",
    [
        (False, None),
        (True, None),
        (False, "read"),
        (False, "paused"),
        (True, "paused"),
        (False, "completed"),
    ],
)
def test_download_reports_a_rename_when_the_directory_cannot_sync(
    runner: TdlRunner, sandbox: Sandbox, checked: bool, failure: str | None
) -> None:
    out = sandbox.workdir / "out"
    out.mkdir()
    args = ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out)]
    with authenticated_cluster(runner) as (cluster, env):
        _, digest = seed_file(cluster, file_id=19605, size=8192)
        # A second attempt after a terminal task gets a separate retry ID.
        (first,) = runner.run([*args, "--json"], env=env, check=True).json()[
            "completed"
        ]
        assert "sync_pending" not in first
        Path(first["destination"]).unlink()
        cluster.clear_audit()
        if checked:
            plan = sandbox.workdir / "plan.json"
            plan.write_text(
                runner.run([*args, "--dry-run", "--json"], env=env, check=True).stdout
            )
            args.extend(["--expect-plan", str(plan)])
        if failure in {"paused", "completed"}:
            with closing(sqlite3.connect(tdln_db(sandbox))) as db:
                db.execute(
                    "CREATE TRIGGER block_state BEFORE UPDATE OF state ON tasks "
                    f"WHEN NEW.state='{failure}' BEGIN SELECT RAISE(ABORT,'write refused'); END"
                )
        cluster.faults.inject_stall("upload.getFile", stall_seconds=1, times=1)
        proc = runner.spawn([*args, "--progress-jsonl"], env=env)
        assert wait_for_cluster_rpc(cluster, "upload.getFile")
        # Permit rename but deny opening the directory for the following sync.
        if failure == "read":
            (part,) = part_files(out)
            part.chmod(0o200)
        pending = checked or failure in {"paused", "completed"}
        out.chmod(0o300)
        try:
            result = runner.collect(proc).assert_exit(5 if pending else 0)
        finally:
            out.chmod(0o700)
        item, summary = result.jsonl()
        assert summary["completed"] == [item]
        if failure == "read":
            Path(item["destination"]).chmod(0o600)
        assert sha256_file(Path(item["destination"])) == digest
        last = json.loads(result.stderr.splitlines()[-1])
        assert item["task_id"] != first["task_id"]
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            retry = "SELECT value_json FROM app_metadata WHERE key GLOB 'dl_retry:*'"
            state, reason = db.execute(
                "SELECT state, last_error FROM tasks WHERE id=?", (item["task_id"],)
            ).fetchone()
            assert db.execute(
                "SELECT count(*) FROM transfer_history WHERE task_id=? AND final_state='completed'",
                (item["task_id"],),
            ).fetchone() == (int(not pending),)
            if not pending:
                assert state == "completed" and db.execute(retry).fetchone() is None
                assert "sync_pending" not in item and not summary.get("partial")
                if item.get("file_only_sync"):
                    assert (
                        last["type"] == "warning" and item["task_id"] in last["message"]
                    )
                    assert str(out) not in result.stderr
                else:
                    assert sys.platform == "darwin" and last["state"] == "completed"
                return
            assert item["sync_pending"] and "file_only_sync" not in item
            assert last["category"] == "storage" and summary["partial"]
            if checked:
                assert summary["outcomes"][0]["warning"]
            assert db.execute(retry).fetchone() == (item["task_id"],)
            if failure == "paused":
                assert (
                    state == "failed"
                    and "sync pending" in reason
                    and "write refused" in reason
                )
            else:
                assert state == "paused"
            if failure in {"paused", "completed"}:
                db.execute("DROP TRIGGER block_state")
            # A checked transfer still needs directory sync before completion.
            cluster.clear_audit()
            if sys.platform in {"linux", "darwin"}:
                out.chmod(0o300)
            reconcile = ["up", "-p", item["destination"]]
            try:
                runner.run(reconcile, env=env, check=True)
            finally:
                out.chmod(0o700)
            if checked and sys.platform == "linux":
                assert db.execute(retry).fetchone() == (item["task_id"],)
                runner.run(reconcile, env=env, check=True)
                assert len(cluster.state.sent_media) == 1
            assert db.execute(
                "SELECT state FROM tasks WHERE id=?", (item["task_id"],)
            ).fetchone() == ("completed",)
            assert db.execute(retry).fetchone() is None
            assert "upload.getFile" not in cluster.state.rpc_names


@pytest.mark.skipif(
    os.name != "posix" or os.geteuid() == 0, reason="requires directory permissions"
)
@pytest.mark.parametrize("nested", [False, True])
def test_checked_download_requires_directory_sync_before_fetching(
    runner: TdlRunner, sandbox: Sandbox, nested: bool
) -> None:
    root = sandbox.workdir / "out"
    root.mkdir()
    out = root / "new/base" if nested else root
    args = ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out), "--json"]
    if nested:
        args.extend(["--template", "sub/dir/file.bin"])
    with authenticated_cluster(runner) as (cluster, env):
        _, digest = seed_file(cluster, file_id=19607, size=8192)
        plan = sandbox.workdir / "plan.json"
        plan.write_text(runner.run([*args, "--dry-run"], env=env, check=True).stdout)
        checked = [*args, "--expect-plan", str(plan)]
        root.chmod(0o300)
        try:
            runner.run(checked, env=env).assert_exit(5)
            if nested:
                # The directory now exists but its parent still cannot sync.
                assert (out / "sub/dir").is_dir()
                runner.run(checked, env=env).assert_exit(5)
        finally:
            root.chmod(0o700)
        assert "upload.getFile" not in cluster.state.rpc_names
        assert not any(p.is_file() for p in root.rglob("*"))
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            assert not db.execute(
                "SELECT 1 FROM tasks WHERE kind='download'"
            ).fetchone()
        (item,) = runner.run(checked, env=env, check=True).json()["completed"]
        assert sha256_file(Path(item["destination"])) == digest
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            assert not db.execute(
                "SELECT 1 FROM app_metadata WHERE key GLOB 'dl_dir_sync:*'"
            ).fetchone()


def test_publication_retry_reports_completion_in_a_fresh_process(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    args = ["dl", "-u", "https://t.me/c/2001/11", "--overwrite", "--progress-jsonl"]
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(sandbox))) as db,
    ):
        seed_file(cluster, file_id=19606, size=8192)
        db.execute(
            "CREATE TRIGGER block_completion BEFORE UPDATE OF state ON tasks "
            "WHEN NEW.state='completed' BEGIN SELECT RAISE(ABORT,'interrupted'); END"
        )
        runner.run(args, env=env).assert_exit(5)
        (task_id,) = db.execute("SELECT id FROM tasks WHERE state='failed'").fetchone()
        # Let startup reconciliation fail, then allow the command to finish the retry.
        cluster.clear_audit()
        cluster.faults.inject_stall("channels.getMessages", stall_seconds=1, times=1)
        proc = runner.spawn(args, env=env)
        assert wait_for_cluster_rpc(cluster, "channels.getMessages")
        db.execute("DROP TRIGGER block_completion")
        done = runner.collect(proc).assert_exit(0)
        assert "upload.getFile" not in cluster.state.rpc_names
        assert done.jsonl()[0]["resumed_bytes"] == 8192
        (completed,) = [
            e
            for e in map(json.loads, done.stderr.splitlines())
            if e["type"] == "progress" and e["state"] == "completed"
        ]
        assert completed["task_id"] == task_id
        assert completed["bytes_done"] == completed["total_bytes"] == 8192


@pytest.mark.parametrize(
    "stored,rewrite",
    [("failed", False), ("running", False), ("paused", False), ("failed", True)],
)
def test_checked_reconciliation_finishes_a_published_file_without_resuming(
    runner: TdlRunner, sandbox: Sandbox, stored: str, rewrite: bool
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, digest = seed_file(
            cluster, file_id=19604, size=65536, magic_prefix=b"\x89PNG\r\n\x1a\n"
        )
        args = ["dl", "-u", "https://t.me/c/2001/11", "--json"]
        if rewrite:
            args.extend(["--template", "file.bin", "--rewrite-ext", "--overwrite"])
        plan = sandbox.workdir / "plan.json"
        plan.write_text(runner.run([*args, "--dry-run"], env=env, check=True).stdout)
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            blocked = "'completed','failed'" if stored == "running" else "'completed'"
            db.execute(
                "CREATE TRIGGER block_completion BEFORE UPDATE OF state ON tasks "
                f"WHEN NEW.kind = 'download' AND NEW.state IN ({blocked}) "
                "BEGIN SELECT RAISE(ABORT, 'interrupted'); END"
            )
            receipt = (
                runner.run([*args, "--expect-plan", str(plan)], env=env)
                .assert_exit(5)
                .json()
            )
            if stored == "paused":
                # A signal during directory sync leaves the published file for reconciliation.
                db.execute("UPDATE tasks SET state = 'paused' WHERE state = 'failed'")
                db.commit()
            ((task_id, state, dest, staging),) = db.execute(
                "SELECT id, state, destination, staging_path FROM tasks"
            )
            assert state == stored and sha256_file(Path(dest)) == digest
            # Legacy readers must see an inaccessible stage, not a missing
            # one that lets them attempt completion and abort the entire scan.
            with pytest.raises(ValueError, match="null"):
                os.stat(staging)
            assert receipt["partial"] and not receipt["failed"]
            (item,) = receipt["completed"]
            (outcome,) = receipt["outcomes"]
            assert item["task_id"] == outcome["task_id"] == str(task_id)
            assert item["destination"] == dest and outcome["plan_index"] == 0
            assert "interrupted" in outcome["warning"]
            upload = ["up", "-p", dest, "--json"]
            cluster.clear_audit()
            if rewrite:
                # The planned .bin is still vacant. The recorded .png is not.
                assert Path(dest).name == "file.png"
                retried = runner.run(
                    [*args, "--expect-plan", str(plan), "--json-errors"], env=env
                )
                retried.assert_exit(1)
                assert (
                    json.loads(retried.stderr.splitlines()[-1])["code"]
                    == "plan_changed"
                )
                assert "upload.getFile" not in cluster.state.rpc_names
                assert not part_files(Path(dest).parent)
            for expected in (stored, "completed"):
                if expected == "completed":
                    db.execute("DROP TRIGGER block_completion")
                    # Older clients would certify a visible file without syncing it.
                    with pytest.raises(sqlite3.IntegrityError, match="expect-plan"):
                        db.execute(
                            "UPDATE tasks SET state='completed' WHERE kind='download'"
                        )
                    db.rollback()
                plan.write_text(
                    runner.run(
                        [*upload, "--dry-run", "--plan"], env=env, check=True
                    ).stdout
                )
                runner.run([*upload, "--expect-plan", str(plan)], env=env, check=True)
                assert len(cluster.state.sent_media) == 1
                assert db.execute(
                    "SELECT state FROM tasks WHERE kind = 'download'"
                ).fetchone() == (expected,)
            assert "upload.getFile" not in cluster.state.rpc_names


@pytest.mark.parametrize("flags", [[], ["--overwrite"], ["--skip-same"]])
@pytest.mark.parametrize("mapped", [False, True])
@pytest.mark.parametrize("rewrite", [False, True])
def test_checked_retry_only_verifies_the_published_file(
    runner: TdlRunner, sandbox: Sandbox, flags: list[str], mapped: bool, rewrite: bool
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        media, digest = seed_file(
            cluster, file_id=19608, size=65536, magic_prefix=b"\x89PNG\r\n\x1a\n"
        )
        args = [
            "dl",
            "-u",
            "https://t.me/c/2001/11",
            "--template",
            "saved.bin",
            "--json",
            "--json-errors",
            *flags,
        ]
        if rewrite:
            args.append("--rewrite-ext")
        if mapped:
            prior = runner.run(args, env=env, check=True).json()["completed"][0]
            Path(prior["destination"]).unlink()
        plan = sandbox.workdir / "retry.json"
        check = [*args, "--expect-plan", str(plan)]
        plan.write_text(runner.run([*args, "--dry-run"], env=env, check=True).stdout)
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            blocked = (
                "'completed','failed'" if "--skip-same" in flags else "'completed'"
            )
            db.execute(
                "CREATE TRIGGER interrupt BEFORE UPDATE OF state ON tasks "
                f"WHEN NEW.state IN ({blocked}) BEGIN SELECT RAISE(ABORT, 'interrupted'); END"
            )
            (item,) = runner.run(check, env=env).assert_exit(5).json()["completed"]
            db.execute("DROP TRIGGER interrupt")
            path = Path(item["destination"])
            assert path.name == ("saved.png" if rewrite else "saved.bin")
            cluster.clear_audit()
            runner.run(check, env=env).assert_exit(1)
            preview = runner.run([*args, "--dry-run"], env=env, check=True)
            (row,) = preview.json()["dry_run_items"]
            assert row["destination"] == str(path) and row["destination_state"]
            assert row["verify_task_id"] == item["task_id"]
            if not mapped and not flags:
                text = runner.run(
                    [a for a in args if a != "--json"] + ["--dry-run"],
                    env=env,
                    check=True,
                ).stdout
                assert "1 to verify" in text and path.name in text
            plan.write_text(preview.stdout)
            original = path.read_bytes()
            if "--overwrite" in flags and not rewrite:
                media.data = original[:4096]
                resized = runner.run([*args, "--dry-run"], env=env, check=True).json()
                (fresh,) = resized["dry_run_items"]
                assert fresh["total_bytes"] == 4096 and "verify_task_id" not in fresh
                media.data = original
            stat = path.stat()
            path.write_bytes(original[:-1] + bytes([original[-1] ^ 1]))
            os.utime(path, ns=(stat.st_atime_ns, stat.st_mtime_ns))
            missing = mapped and not flags
            if missing:
                db.execute("DELETE FROM app_metadata WHERE key GLOB 'download_crc:*'")
                db.commit()
            refused = runner.run(check, env=env).assert_exit(1)
            assert json.loads(refused.stderr.splitlines()[-1])["code"] == "plan_changed"
            assert sha256_file(path) != digest
            assert "upload.getFile" not in cluster.state.rpc_names
            if missing:
                assert db.execute(
                    "SELECT state FROM tasks WHERE id=?", (item["task_id"],)
                ).fetchone() == ("failed",)
                return
            path.write_bytes(original)
            if mapped:
                # Interruption after linking the final name but before unlinking the stage.
                (stage,) = db.execute(
                    "SELECT staging_path FROM tasks WHERE id=?", (item["task_id"],)
                ).fetchone()
                os.link(path, stage.split(":", 1)[1])
            plan.write_text(
                runner.run([*args, "--dry-run"], env=env, check=True).stdout
            )
            result = runner.run(check, env=env, check=True).json()
            (verified,) = result["completed"]
            assert verified["task_id"] == item["task_id"]
            assert verified["resumed_bytes"] == len(original)
            assert result["outcomes"] == [{"plan_index": 0, "task_id": item["task_id"]}]
            assert path.stat().st_ino == stat.st_ino and sha256_file(path) == digest
            assert not part_files(path.parent)
            assert "upload.getFile" not in cluster.state.rpc_names
            assert not db.execute(
                "SELECT 1 FROM app_metadata WHERE key GLOB 'dl_retry:*'"
            ).fetchone()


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


@pytest.mark.parametrize("limit", [1, 2])
@pytest.mark.parametrize("fail_write", [False, True])
def test_checked_cancel_reports_published_downloads(
    runner: TdlRunner, sandbox: Sandbox, limit: int, fail_write: bool
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        args = ["dl", "--limit", str(limit), "--delay", "20s"]
        for mid in (11, 12):
            seed_file(cluster, file_id=49800 + mid, msg_id=mid, size=16384)
            args.extend(["-u", f"https://t.me/c/2001/{mid}"])
        plan = sandbox.workdir / "batch.json"
        preview = runner.run([*args, "--dry-run", "--json"], env=env, check=True)
        plan.write_text(preview.stdout)
        if fail_write:
            with closing(sqlite3.connect(tdln_db(sandbox))) as db:
                # The signal can arrive on either side of directory sync.
                db.execute(
                    "CREATE TRIGGER block_result BEFORE UPDATE OF state ON tasks "
                    "WHEN NEW.state IN ('completed', 'paused') "
                    "BEGIN SELECT RAISE(ABORT, 'write failed'); END"
                )
        proc = runner.spawn(
            [*args, "--expect-plan", str(plan), "--progress-jsonl"], env=env
        )
        # With two slots the first result is waiting in the join set during the delay.
        published = Path(preview.json()["dry_run_items"][0]["destination"])
        deadline = time.monotonic() + 10
        while not published.exists():
            assert proc.poll() is None and time.monotonic() < deadline
            time.sleep(0.02)
        result = runner.collect(proc, sig=signal.SIGINT, timeout=15)
        result.assert_exit(5 if fail_write else 130)
        item, receipt = result.jsonl()
        assert receipt["plan_id"] == preview.json()["plan_id"]
        assert receipt["completed"] == [item] and receipt["partial"]
        (outcome,) = receipt["outcomes"]
        assert outcome["plan_index"] == 0 and outcome["task_id"] == item["task_id"]
        error = json.loads(result.stderr.splitlines()[-1])
        if fail_write:
            assert (
                error["category"] == "storage" and "write failed" in outcome["warning"]
            )
        else:
            assert error["category"] == "signal"
            with closing(sqlite3.connect(tdln_db(sandbox))) as db:
                (state,) = db.execute(
                    "SELECT state FROM tasks WHERE id=?", (item["task_id"],)
                ).fetchone()
            assert ("warning" in outcome) == (state == "paused")
        assert cluster.state.rpc_names.count("upload.getFile") == 1


@pytest.mark.skipif(os.name != "posix", reason="requires POSIX pipes and signals")
@pytest.mark.parametrize(
    ("stream", "resume_reader"),
    [("pipe", False), ("pipe", True), ("pty", False), ("inline", False)],
)
def test_checked_interrupt_with_stalled_progress(
    runner: TdlRunner, sandbox: Sandbox, stream: str, resume_reader: bool
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(cluster, file_id=49813, msg_id=11, size=8192)
        args = ["dl", "-u", "https://t.me/c/2001/11"]
        preview = runner.run([*args, "--dry-run", "--json"], env=env, check=True)
        plan = sandbox.workdir / "plan.json"
        plan.write_text(preview.stdout)
        published = Path(preview.json()["dry_run_items"][0]["destination"])
        # Block progress until the receipt is available or the process exits.
        read, write = os.pipe() if stream == "pipe" else os.openpty()
        flags = (
            ["--jsonl", "--json-errors"] if stream == "inline" else ["--progress-jsonl"]
        )
        with os.fdopen(read, "rb") as events, os.fdopen(write, "wb") as stderr:
            os.set_blocking(write, False)
            filled = 0
            with pytest.raises(BlockingIOError):
                while True:
                    filled += os.write(write, bytes(4096))
            if stream != "pipe":
                import termios

                # A PTY may free buffer space even while the master is unread.
                termios.tcflow(write, termios.TCOOFF)
            os.set_blocking(write, True)
            with subprocess.Popen(
                [runner.bin_path, *args, "--expect-plan", plan, *flags],
                env=sandbox.env(runner.base_env | env),
                cwd=sandbox.workdir,
                stderr=stderr,
                stdout=subprocess.PIPE,
            ) as proc:
                try:
                    stderr.close()
                    assert proc.stdout is not None
                    deadline = time.monotonic() + 10
                    while not published.exists():
                        assert proc.poll() is None and time.monotonic() < deadline
                        time.sleep(0.02)
                    proc.send_signal(signal.SIGINT)
                    if resume_reader:
                        assert select.select([proc.stdout], [], [], 5)[0]
                        events.read(filled)
                    assert proc.wait(timeout=5) == 130
                    item, receipt = map(json.loads, proc.stdout)
                    assert receipt["completed"] == [item]
                    if resume_reader:
                        assert [json.loads(line)["type"] for line in events] == [
                            "progress",
                            "error",
                        ]
                finally:
                    if proc.poll() is None:
                        proc.kill()


@pytest.mark.skipif(os.name != "posix", reason="requires a directory symlink")
def test_checked_queue_rejects_a_redirected_directory(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    root = sandbox.workdir
    before, after, link = root / "before", root / "after", root / "target"
    before.mkdir()
    after.mkdir()
    link.symlink_to(before, target_is_directory=True)
    with authenticated_cluster(runner) as (cluster, env):
        args = ["dl", "-d", str(link), "--limit", "1", "--json"]
        for mid in (11, 12):
            seed_file(cluster, file_id=49700 + mid, msg_id=mid, size=16384)
            args.extend(["-u", f"https://t.me/c/2001/{mid}"])
        plan = root / "queue.json"
        plan.write_text(runner.run([*args, "--dry-run"], env=env, check=True).stdout)
        cluster.clear_audit()
        cluster.faults.inject_stall("upload.getFile", stall_seconds=1, times=1)
        proc = runner.spawn(
            [*args, "--expect-plan", str(plan), "--json-errors"], env=env
        )
        assert wait_for_cluster_rpc(cluster, "upload.getFile")
        link.unlink()
        link.symlink_to(after, target_is_directory=True)
        result = runner.collect(proc).assert_exit(1)
        summary = result.json()
        assert len(summary["completed"]) == 1 and not list(after.iterdir())
        assert cluster.state.rpc_names.count("upload.getFile") == 1
        refused = summary["outcomes"][1]
        error = json.loads(result.stderr.splitlines()[-1])
        assert error["code"] == refused["code"] == "plan_changed"
        assert error["phase"] == refused["phase"] == "execution"
        assert error["changes"] == refused["changes"]
        assert error["changes"][0]["field"] == "destination"


@pytest.mark.parametrize("rewrite", [False, True])
@pytest.mark.parametrize(
    "existing,overwrite", [(False, False), (False, True), (True, True)]
)
def test_checked_overwrite_only_replaces_the_reviewed_file(
    runner: TdlRunner, sandbox: Sandbox, rewrite: bool, existing: bool, overwrite: bool
) -> None:
    out = sandbox.workdir / "out"
    out.mkdir()
    original = out / "file.bin"
    target = out / ("file.png" if rewrite else "file.bin")
    if existing:
        original.write_bytes(b"previously")
        os.utime(original, (-2, -2))
    args = [
        "dl",
        "-u",
        "https://t.me/c/2001/11",
        "-d",
        str(out),
        "--template",
        "file.bin",
        "--json",
        "--json-errors",
    ]
    if overwrite:
        args.append("--overwrite")
    if rewrite:
        args.append("--rewrite-ext")
    with authenticated_cluster(runner) as (cluster, env):
        _, digest = seed_file(
            cluster,
            file_id=19601,
            size=65536,
            seed=87,
            magic_prefix=b"\x89PNG\r\n\x1a\n",
        )
        plan = sandbox.workdir / "plan.json"
        plan.write_text(runner.run([*args, "--dry-run"], env=env, check=True).stdout)
        cluster.clear_audit()
        cluster.faults.inject_stall("upload.getFile", stall_seconds=1, times=1)
        proc = runner.spawn([*args, "--expect-plan", str(plan)], env=env)
        assert wait_for_cluster_rpc(cluster, "upload.getFile")
        target.write_bytes(b"unreviewed")
        # Even a same-length edit before the Unix epoch invalidates approval.
        os.utime(target, (-1, -1))
        result = runner.collect(proc).assert_exit(1)
        error = json.loads(result.stderr.splitlines()[-1])
        assert error["code"] == "plan_changed" and error["phase"] == "execution"
        assert target.read_bytes() == b"unreviewed"
        assert len(part_files(out)) == 1
        # An older client writes Running before it updates the resume policy.
        with (
            closing(sqlite3.connect(tdln_db(sandbox))) as db,
            pytest.raises(sqlite3.IntegrityError, match="--expect-plan"),
        ):
            db.execute("UPDATE tasks SET state = 'running' WHERE state = 'failed'")
        # Even --overwrite cannot silently drop a checked task's policy.
        cluster.clear_audit()
        if not overwrite:
            args.append("--overwrite")
        refused = runner.run(args, env=env).assert_exit(2)
        assert "--expect-plan" in refused.stderr
        assert target.read_bytes() == b"unreviewed"
        assert "upload.getFile" not in cluster.state.rpc_names
        start_over = rewrite and existing
        if start_over:
            args.append("--restart")
        else:
            if rewrite:
                target.unlink()  # The preview cannot approve a sniffed name.
            plan.write_text(
                runner.run([*args, "--dry-run"], env=env, check=True).stdout
            )
            args.extend(["--expect-plan", str(plan)])
        runner.run(args, env=env, check=True)
        assert sha256_file(target) == digest
        assert not list(out.glob(".tdln-rm-*.stage"))
        assert ("upload.getFile" in cluster.state.rpc_names) == start_over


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
        # An older partial can have a bitmap and header but no range checks.
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            assert db.execute(
                "DELETE FROM app_metadata WHERE key GLOB 'download_crc:*'"
            ).rowcount
            db.commit()
        args = ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--continue"]
        saved = sandbox.workdir / "resume.json"
        saved.write_text(
            runner.run([*args, "--dry-run", "--json"], env=env, check=True).stdout
        )
        cluster.clear_audit()
        rejected = runner.run([*args, "--expect-plan", str(saved)], env=env)
        assert "--restart" in rejected.assert_exit(2).stderr
        assert "upload.getFile" not in cluster.state.rpc_names
        receipt = runner.run([*args, "--json"], env=env, check=True).json()
        assert receipt["completed"][0]["resumed_bytes"] == committed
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
