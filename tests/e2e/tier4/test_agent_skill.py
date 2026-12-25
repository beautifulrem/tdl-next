"""Tier 4: agent workflow checks, driven by the examples in the guide of the skill."""

from __future__ import annotations

import contextlib
import json
import os
import re
import select
import shlex
import shutil
import signal
import sqlite3
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MockUser
from helpers_cluster import authenticated_cluster, login, seed_file
from helpers_state import find_sqlite_dbs, wait_chunks_committed

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import CliResult, TdlRunner
    from harness.mock_dc_client import MultiDcMockCluster

pytestmark = pytest.mark.tier4

_SKILL = Path(__file__).resolve().parents[3] / "skills/tdl-next/references/guide.md"


def example(prefix: str) -> list[str]:
    lines = [
        line
        for line in _SKILL.read_text(encoding="utf-8").splitlines()
        if line.startswith("tdln " + prefix)
    ]
    assert len(lines) == 1, lines
    return shlex.split(re.split(" [>|] ", lines[0])[0])[1:]


def test_agent_skill_export_filter_and_resume(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """The documented account/export/filtered-dl/rerun examples work verbatim on a mock DC."""
    with authenticated_cluster(runner) as (cluster, env):
        assert any(
            a["namespace"] == "default"
            for a in runner.run(example("account ls "), env=env, check=True).json()
        )
        for mid in (11, 12):
            seed_file(
                cluster,
                file_id=48000 + mid,
                msg_id=mid,
                file_name=f"{mid}.mp4",
                mime_type="video/mp4",
                seed=mid,
            )
        seed_file(
            cluster,
            file_id=48013,
            msg_id=13,
            file_name="other.txt",
            mime_type="text/plain",
        )
        chats = example("chat ls ")
        chats[chats.index("news")] = "testchannel"
        (chat,) = runner.run(chats, env=env, check=True).json()
        assert {"target", "type", "visible_name", "username"} <= chat.keys()
        export = example("chat export -c '@telegram' -T last -i 500 ")
        export[export.index("@telegram")] = chat["target"]
        assert runner.run(export, env=env, check=True).json()["exported_count"] >= 3
        read = example("chat export -c '@telegram' -T last -i 20 ")
        read[read.index("@telegram")] = chat["target"]
        messages = runner.run(read, env=env, check=True).json()["messages"]
        assert {"id", "date", "text"} <= messages[0].keys()
        cap = runner.run(example("schema dl "), env=env, check=True).json()
        assert cap["schema_version"] == 1 and cap["cli"]["name"] == "download"
        plan = runner.run(example("dl --dry-run "), env=env, check=True).json()
        assert plan["dry_run_count"] == 2 and not (sandbox.workdir / "preview").exists()
        filtered = example("dl -f out.json -d ./media --mime ")
        data = runner.run(filtered, env=env, check=True).json()
        assert (
            len(data["completed"]) == 2
            and data["skipped_filtered"] >= 1
            and not data["failed"]
        )
        for row in data["completed"]:
            dest = Path(row["destination"])
            if not dest.is_absolute():
                dest = sandbox.workdir / dest
            assert dest.stat().st_size == row["total_bytes"] == 65536
        args = example("dl -f out.json -d ./out ")
        *items, summary = runner.run(args, env=env, check=True).jsonl()
        assert summary["completed"] == items and len(items) >= 3
        cluster.clear_audit()
        (again,) = runner.run(args, env=env, check=True).jsonl()
        assert again["skipped_existing"] == len(items) and not again["failed"]
        assert "upload.getFile" not in cluster.state.rpc_names


def _assert_no_transfer_rows(sandbox: Sandbox) -> None:
    dbs = find_sqlite_dbs(sandbox)
    assert len(dbs) == 1, dbs
    db = dbs[0]
    with contextlib.closing(
        sqlite3.connect(db.resolve().as_uri() + "?mode=ro", uri=True)
    ) as conn:
        assert conn.execute("SELECT COUNT(*) FROM tasks").fetchone() == (0,)
        assert conn.execute("SELECT COUNT(*) FROM transfer_history").fetchone() == (0,)


def test_agent_download_preview(runner: TdlRunner, sandbox: Sandbox) -> None:
    """dl --dry-run resolves destinations without creating dirs, tasks, or chunk RPCs."""
    with authenticated_cluster(runner) as (cluster, env):
        for fid, mid, name in (
            (48111, 11, "one.bin"),
            (48112, 12, "other.txt"),
            (48113, 13, "two.bin"),
        ):
            seed_file(
                cluster, file_id=fid, msg_id=mid, file_name=name, size=8192, seed=mid
            )
        base = [
            "dl",
            "-u",
            "https://t.me/testchannel/11",
            "-u",
            "https://t.me/testchannel/12",
            "--include",
            "bin",
            "-d",
            "./missing/deep",
            "--restart",
        ]
        cluster.clear_audit()
        (plan,) = runner.run(
            [*base, "--dry-run", "--jsonl"], env=env, check=True
        ).jsonl()
        assert (
            plan["dry_run"]
            and plan["dry_run_count"] == 1
            and plan["skipped_filtered"] == 1
        )
        assert plan["dry_run_items"][0]["total_bytes"] == 8192 and plan[
            "dry_run_items"
        ][0]["destination"].endswith("one.bin")
        assert not (sandbox.workdir / "missing").exists()
        assert "upload.getFile" not in cluster.state.rpc_names
        _assert_no_transfer_rows(sandbox)

        bad = runner.run(
            [*base, "--template", "../escape", "--dry-run", "--jsonl"], env=env
        )
        assert bad.returncode != 0 and not (sandbox.workdir / "missing").exists()
        runner.run([*base, "--serve", "--dry-run"], env=env).assert_exit(2)
        runner.run([*base, "--takeout", "--dry-run"], env=env).assert_exit(2)

        conflict = runner.run(
            [
                *base,
                "-u",
                "https://t.me/testchannel/13",
                "--template",
                "same.bin",
                "--dry-run",
                "--json",
                "--json-errors",
            ],
            env=env,
        ).assert_exit(1)
        assert (
            conflict.json()["dry_run_count"] == 1
            and len(conflict.json()["failed"]) == 1
        )
        assert json.loads(conflict.stderr.splitlines()[-1])["code"] == "batch_failed"

        real = runner.run([*base, "--json"], env=env, check=True).json()["completed"][0]
        assert real["destination"] == plan["dry_run_items"][0]["destination"]
        again = runner.run(
            [*base, "--skip-same", "--dry-run", "--json"], env=env, check=True
        ).json()
        assert again["skipped_existing"] == 1 and again["dry_run_count"] == 0


def _assert_nothing_uploaded(cluster: MultiDcMockCluster) -> None:
    assert not any(
        rpc.startswith(("upload.", "messages.send")) for rpc in cluster.state.rpc_names
    )


def _assert_changed(result: CliResult, field: str) -> None:
    result.assert_exit(1)
    assert not result.stdout
    error = json.loads(result.stderr.splitlines()[-1])
    assert error["code"] == "plan_changed" and error["retryable"] is False
    assert field in {change["field"] for change in error["changes"]}


def test_checked_plan_account_and_integrity(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(cluster, file_id=48911, msg_id=11)
        args = ["dl", "-u", "https://t.me/c/2001/11", "--json", "--json-errors"]
        preview = runner.run([*args, "--dry-run"], env=env, check=True)
        saved = sandbox.workdir / "plan.json"
        saved.write_text(preview.stdout)
        checked = [*args, "--expect-plan", str(saved)]
        cluster.state.self_user = MockUser(
            id=2002, username="other", phone="8613800000002"
        )
        login(runner, cluster, ns="other", phone="+8613800000002").assert_ok()
        cluster.clear_audit()
        wrong = runner.run([*checked, "-n", "other"], env=env)
        _assert_changed(wrong, "account_id")
        _assert_changed(wrong, "namespace")
        assert "upload.getFile" not in cluster.state.rpc_names

        cluster.clear_audit()
        plan = preview.json()
        plan["dry_run_items"][0]["unexpected"] = "sentinel" * 8192
        saved.write_text(json.dumps(plan))
        damaged = runner.run(checked, env=env).assert_exit(2)
        assert json.loads(damaged.stderr.splitlines()[-1])["code"] == "invalid_plan"
        assert "sentinel" not in damaged.stderr and not damaged.stdout
        assert "channels.getMessages" not in cluster.state.rpc_names


def test_checked_download(runner: TdlRunner, sandbox: Sandbox) -> None:
    """One fresh metadata pass, with no writes when any item or decision differs."""
    with authenticated_cluster(runner) as (cluster, env):
        for mid in (11, 12, 13, 14):
            name = "same.bin" if mid < 13 else "other.txt"
            seed_file(
                cluster, file_id=49000 + mid, msg_id=mid, file_name=name, seed=mid
            )
        base = ["dl", "--include", "bin", "-d", "./new/deep", "--overwrite"]
        links = [f"https://t.me/testchannel/{mid}" for mid in (11, 12, 13)]
        base.extend(["-u", ",".join(links)])
        saved = sandbox.workdir / "plan.json"
        preview = runner.run([*base, "--dry-run", "--jsonl"], env=env, check=True)
        saved.write_text(preview.stdout)
        (plan,) = preview.jsonl()
        assert plan["operation"] == "download" and plan["plan_version"] == 1
        assert plan["skipped_items"][0]["message_id"] == 13
        check = ["--expect-plan", str(saved), "--progress-jsonl"]
        cluster.clear_audit()
        for override in (
            {"operation": "other"},
            {"plan_version": 99},
            {"failed": [{}]},
        ):
            saved.write_text(json.dumps({**plan, **override}))
            invalid = runner.run([*base, *check], env=env).assert_exit(2)
            assert json.loads(invalid.stderr.splitlines()[-1])["code"] == "invalid_plan"
        saved.write_text(preview.stdout)
        changed = [*base[:-1], base[-1].replace("/13", "/14")]
        _assert_changed(runner.run([*changed, *check], env=env), "skipped_items")
        _assert_changed(runner.run([*base, *check, "--restart"], env=env), "restart")
        seed_file(cluster, file_id=49912, msg_id=12, file_name="same.bin", seed=77)
        _assert_changed(runner.run([*base, *check], env=env), "dry_run_items")
        assert not (sandbox.workdir / "new").exists()
        seed_file(cluster, file_id=49012, msg_id=12, file_name="same.bin", seed=12)
        target = Path(plan["dry_run_items"][1]["destination"])
        target.parent.mkdir(parents=True)
        target.write_bytes(b"do not overwrite")
        _assert_changed(runner.run([*base, *check], env=env), "dry_run_items")
        assert target.read_bytes() == b"do not overwrite"
        assert "upload.getFile" not in cluster.state.rpc_names
        _assert_no_transfer_rows(sandbox)
        target.unlink()
        cluster.clear_audit()
        *items, summary = runner.run(
            [*base, *check, "-t", "1"], env=env, check=True
        ).jsonl()
        assert cluster.state.rpc_names.count("channels.getMessages") == 1
        assert len(items) == 2 and summary["completed"] == items
        assert {it["destination"] for it in items} == {
            it["destination"] for it in plan["dry_run_items"]
        }


def test_checked_download_keeps_the_approved_directory(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        size = 2 * 1024 * 1024
        seed_file(cluster, file_id=49111, msg_id=11, file_name="one.bin", size=size)
        seed_file(cluster, file_id=49112, msg_id=12, file_name="two.bin")
        approved, other = sandbox.workdir / "approved", sandbox.workdir / "other"
        approved.mkdir()
        other.mkdir()
        alias = sandbox.workdir / "alias"
        alias.symlink_to(approved)
        links = "https://t.me/testchannel/11,https://t.me/testchannel/12"
        args = ["dl", "-u", links, "-d", str(alias), "-l", "1", "--json"]
        saved = sandbox.workdir / "plan.json"
        saved.write_text(runner.run([*args, "--dry-run"], env=env, check=True).stdout)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=3.0, times=1)
        proc = runner.spawn([*args, "--expect-plan", str(saved)], env=env)
        wait_chunks_committed(sandbox, approved)
        alias.unlink()
        alias.symlink_to(other)
        # The first item is still held, so the second starts after the change.
        assert not list(approved.glob("*.bin"))
        runner.collect(proc, timeout=25).assert_ok()
        assert len(list(approved.glob("*.bin"))) == 2 and not list(other.iterdir())


def test_checked_skip_same(runner: TdlRunner, sandbox: Sandbox) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(cluster, file_id=49211, msg_id=11, file_name="one.bin", size=8192)
        args = ["dl", "-u", "https://t.me/testchannel/11", "--skip-same", "--json"]
        target = sandbox.workdir / "downloads" / "2001_11_one.bin"
        target.parent.mkdir()
        target.write_bytes(bytes(8192))
        result = runner.run([*args, "--dry-run"], env=env, check=True)
        assert result.json()["dry_run_count"] == 0
        saved = sandbox.workdir / "skip.json"
        saved.write_text(result.stdout)
        checked = [*args, "--expect-plan", str(saved), "--json-errors"]
        cluster.clear_audit()
        assert runner.run(checked, env=env, check=True).json()["skipped_existing"] == 1
        target.unlink()
        _assert_changed(runner.run(checked, env=env), "skipped_existing")
        assert "upload.getFile" not in cluster.state.rpc_names
        _assert_no_transfer_rows(sandbox)


def test_agent_upload_preview(runner: TdlRunner, sandbox: Sandbox) -> None:
    """up --dry-run plans batches without sending media or writing task state."""
    videos = sandbox.workdir / "videos"
    videos.mkdir()
    for name in ("a.bin", "b.bin", "c.txt"):
        payload = b"\x5a" * 8192 if name.endswith(".bin") else b"text"
        (videos / name).write_bytes(payload)
    with authenticated_cluster(runner) as (cluster, env):
        base = [
            "up",
            "-p",
            "./videos",
            "-c",
            "me",
            "--group",
            "--include",
            "bin",
            "--json",
        ]
        cluster.clear_audit()
        preview = runner.run([*example("up --dry-run "), "--rm"], env=env, check=True)
        plan = preview.json()
        assert "plan_id" not in plan
        assert not any("source_sha256" in it for it in plan["dry_run_items"])
        assert (
            plan["dry_run"] and plan["dry_run_count"] == 2 and plan["remove_requested"]
        )
        assert {Path(it["source_path"]).name for it in plan["dry_run_items"]} == {
            "a.bin",
            "b.bin",
        }
        assert plan["would_remove_count"] == 2
        assert {Path(p).name for p in plan["would_remove_files"]} == {"a.bin", "b.bin"}
        assert {it["batch"] for it in plan["dry_run_items"]} == {1}
        assert not any(
            rpc.startswith(("upload.", "messages.send", "messages.upload"))
            for rpc in cluster.state.rpc_names
        )
        _assert_no_transfer_rows(sandbox)
        assert (videos / "a.bin").exists() and (videos / "b.bin").exists()

        runner.run(base, env=env, check=True)
        cluster.clear_audit()
        again = runner.run([*base, "--rm", "--dry-run"], env=env, check=True).json()
        assert again["skipped_idempotent"] == 2 and again["dry_run_count"] == 0
        restart = runner.run(
            [*base, "--rm", "--restart", "--dry-run"], env=env, check=True
        ).json()
        assert restart["dry_run_count"] == 2
        plain = runner.run([*base, "--dry-run"], env=env, check=True).json()
        assert plain["skipped_idempotent"] == 2 and plain["dry_run_count"] == 0
        assert not any(
            rpc.startswith(("upload.", "messages.send", "messages.upload"))
            for rpc in cluster.state.rpc_names
        )
        assert (videos / "a.bin").exists() and (videos / "b.bin").exists()
        assert plain["would_remove_files"] == [] and plain["would_remove_count"] == 0
        assert again["would_remove_count"] == 2
        real = runner.run([*base, "--rm"], env=env, check=True).json()
        assert (
            real["removed_files"] == again["would_remove_files"]
            and real["skipped_idempotent"] == 2
        )
        assert (videos / "c.txt").exists()


def test_checked_upload(runner: TdlRunner, sandbox: Sandbox) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        folder = sandbox.workdir / "files"
        folder.mkdir()
        first, last = folder / "a.bin", folder / "z.bin"
        first.write_bytes(b"a" * 8192)
        last.write_bytes(b"z" * 8192)
        thumb = folder / "z.thumb"
        thumb.write_bytes(bytes.fromhex("ffd8ffe00010ffd9"))
        args = ["up", "-p", str(folder), "--caption", "private caption", "--json"]
        saved = sandbox.workdir / "up.json"
        make_plan = [*args, "--rm", "--dry-run", "--plan"]
        preview = runner.run(make_plan, env=env, check=True)
        saved.write_text(preview.stdout)
        assert "private caption" not in preview.stdout
        assert preview.json()["would_remove_count"] == 3
        check = ["--expect-plan", str(saved), "--json-errors"]
        cluster.clear_audit()
        _assert_changed(runner.run([*args, *check], env=env), "remove_requested")
        # Same size and modification time, so only the digest differs.
        for file in (last, thumb):
            original = file.read_bytes()
            stat = file.stat()
            file.write_bytes(original[:-1] + b"!")
            os.utime(file, ns=(stat.st_atime_ns, stat.st_mtime_ns))
            _assert_changed(
                runner.run([*args, "--rm", *check], env=env), "dry_run_items"
            )
            file.write_bytes(original)
            os.utime(file, ns=(stat.st_atime_ns, stat.st_mtime_ns))
        # The same relative path names another copy when run from another directory.
        copy = sandbox.workdir / "copy"
        shutil.copytree(folder, copy / "files")
        moved = ["-p", "files", *args[3:], "--rm"]
        relative = runner.run(
            ["up", *moved, "--dry-run", "--plan"], env=env, check=True
        )
        saved.write_text(relative.stdout)
        elsewhere = runner.run(["up", *moved, *check], env=env, cwd=copy)
        _assert_changed(elsewhere, "sources_id")
        saved.write_text(preview.stdout)
        aside = sandbox.workdir / "aside"
        folder.rename(aside)
        folder.mkdir()
        _assert_changed(runner.run([*args, "--rm", *check], env=env), "dry_run_items")
        folder.rmdir()
        aside.rename(folder)
        assert len(list(folder.iterdir())) == 3
        _assert_nothing_uploaded(cluster)
        sent = runner.run([*args, "--rm", *check], env=env, check=True).json()
        assert len(sent["uploaded"]) == 2 and not list(folder.iterdir())


def test_checked_upload_after_delivery(runner: TdlRunner, sandbox: Sandbox) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        source = sandbox.workdir / "item.bin"
        source.write_bytes(b"payload")
        args = ["up", "-p", str(source), "--json"]
        saved = sandbox.workdir / "plan.json"
        checked = [*args, "--rm", "--expect-plan", str(saved), "--json-errors"]
        make_plan = [*args, "--rm", "--dry-run", "--plan"]
        saved.write_text(runner.run(make_plan, env=env, check=True).stdout)
        runner.run(args, env=env, check=True)
        cluster.clear_audit()
        _assert_changed(runner.run(checked, env=env), "skipped_idempotent")
        _assert_nothing_uploaded(cluster)
        assert source.exists()
        saved.write_text(runner.run(make_plan, env=env, check=True).stdout)
        # Another run delivers new content under the same name.
        source.write_bytes(b"changed")
        runner.run(args, env=env, check=True)
        cluster.clear_audit()
        _assert_changed(runner.run(checked, env=env), "skipped_items")
        assert source.exists()
        saved.write_text(runner.run(make_plan, env=env, check=True).stdout)
        summary = runner.run(checked, env=env, check=True).json()
        assert summary["skipped_idempotent"] == 1 and not source.exists()
        _assert_changed(runner.run(checked, env=env), "skipped_items")
        _assert_nothing_uploaded(cluster)


@pytest.mark.parametrize("mode", ["direct", "clone"])
def test_checked_forward(runner: TdlRunner, sandbox: Sandbox, mode: str) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        for mid in (11, 12):
            seed_file(cluster, file_id=49300 + mid, msg_id=mid, text="original")
        args = ["fwd", "--mode", mode, "--json", "--single"]
        for mid in (11, 12):
            args.extend(["--from", f"https://t.me/c/2001/{mid}"])
        saved = sandbox.workdir / "fwd.json"
        preview = runner.run([*args, "--dry-run"], env=env, check=True)
        saved.write_text(preview.stdout)
        assert "original" not in preview.stdout
        check = [*args, "--expect-plan", str(saved), "--json-errors"]
        cluster.clear_audit()
        _assert_changed(runner.run([*check, "--silent"], env=env), "dry_run_items")
        _assert_changed(runner.run([*check, "--edit", "updated"], env=env), "edit_id")
        seed_file(cluster, file_id=49312, msg_id=12, text="changed")
        _assert_changed(runner.run(check, env=env), "dry_run_items")
        assert not any(
            rpc.startswith(("upload.", "messages.send", "messages.forward"))
            for rpc in cluster.state.rpc_names
        )
        seed_file(cluster, file_id=49312, msg_id=12, text="original")
        sent = runner.run(check, env=env, check=True).json()
        assert len(sent["sent_message_ids"]) == 2 and sent["dry_run_count"] == 0


def test_checked_forward_does_not_fall_back_to_clone(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(cluster, file_id=49411, msg_id=11)
        args = ["fwd", "--from", "https://t.me/c/2001/11", "--json", "--json-errors"]
        saved = sandbox.workdir / "direct.json"
        saved.write_text(runner.run([*args, "--dry-run"], env=env, check=True).stdout)
        cluster.clear_audit()
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.forwardMessages",
                action="rpc_error",
                error_code=400,
                error_message="CHAT_FORWARDS_RESTRICTED",
                remaining=None,
            )
        )
        result = runner.run([*args, "--expect-plan", str(saved)], env=env)
        assert result.returncode != 0 and not cluster.state.sent_media
        assert runner.run(args, env=env, check=True).json()["cloned_count"] == 1


def test_agent_progress_while_running(runner: TdlRunner, sandbox: Sandbox) -> None:
    """--progress-jsonl streams JSONL progress on stderr while --jsonl stays on stdout."""
    with authenticated_cluster(runner) as (cluster, env):
        size = 2 * 1024 * 1024
        seed_file(cluster, file_id=48601, msg_id=11, file_name="live.bin", size=size)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=3.0, times=1)
        args = example("dl --progress-jsonl ")
        args[args.index("https://t.me/telegram/458")] = "https://t.me/testchannel/11"
        proc = runner.spawn(args, env=env)
        assert proc.stderr is not None
        # Deterministic barrier: first chunk committed but second fetch held. Bounded
        # read before process completion.
        wait_chunks_committed(sandbox, sandbox.workdir / "events")
        data = b""
        for _ in range(8):
            assert select.select([proc.stderr], [], [], 5.0)[0]
            part = os.read(proc.stderr.fileno(), 16384)
            assert part
            data += part
            if any(
                0 < json.loads(line).get("bytes_done", 0) < size
                for line in data.split(b"\n")[:-1]
            ):
                break
        assert proc.poll() is None
        assert any(
            0 < json.loads(line).get("bytes_done", 0) < size
            for line in data.split(b"\n")[:-1]
        )
        stdout, rest = proc.communicate(timeout=25)
        assert proc.returncode == 0
        item, summary = map(json.loads, stdout.splitlines())
        assert summary["completed"] == [item]
        events = [json.loads(line) for line in (data + rest).splitlines()]
        assert all(e["schema_version"] == 1 for e in events)
        last = events[-1]
        assert (
            last["type"] == "progress"
            and last["kind"] == "download"
            and last["task_id"] == item["task_id"]
        )
        assert (
            last["state"] == "completed"
            and last["bytes_done"] == last["total_bytes"] == size
        )
        sent = runner.run(
            ["up", "-p", item["destination"], "-c", "me", "--progress-jsonl", "--json"],
            env=env,
            check=True,
        )
        assert len(sent.json()["uploaded"]) == 1
        up_events = [json.loads(line) for line in sent.stderr.splitlines()]
        assert (
            up_events[-1]["kind"] == "upload" and up_events[-1]["state"] == "completed"
        )
        err = runner.run(["dl", "--progress-jsonl"], env=env).assert_exit(2)
        assert json.loads(err.stderr)["code"] == "usage" and not err.stdout

        # One item fails (DC-scoped RPC fault) while another succeeds: partial failure
        # keeps the JSONL summary on stdout and ends stderr with a type:error record.
        seed_file(
            cluster,
            file_id=48612,
            msg_id=12,
            file_name="doomed.bin",
            size=8192,
            dc_id=4,
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=500,
                error_message="RPC_CALL_FAIL",
                dc_id=4,
                remaining=None,
            )
        )
        partial = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/testchannel/11",
                "-u",
                "https://t.me/testchannel/12",
                "-d",
                "./partial",
                "--progress-jsonl",
            ],
            env=env,
        )
        assert partial.returncode == 1 and partial.stdout.strip()
        assert json.loads(partial.stderr.splitlines()[-1])["type"] == "error"
        item, summary = partial.jsonl()
        assert summary["completed"] == [item] and len(summary["failed"]) == 1
        events = [json.loads(line) for line in partial.stderr.splitlines()]
        assert events[-1]["code"] == "batch_failed" and events[-1]["exit_code"] == 1
        assert events[-1]["retryable"] is False and "retry_after" not in events[-1]
        assert any(e.get("state") == "failed" for e in events)
        runner.run([*args, "--dry-run"], env=env).assert_exit(2)


def test_agent_signal_then_preview_does_not_restart(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """SIGINT mid-download commits a resumable .part; --dry-run plans without side effects."""
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(
            cluster,
            file_id=48688,
            msg_id=11,
            file_name="pause.bin",
            size=2 * 1024 * 1024,
        )
        args = ["dl", "-u", "https://t.me/testchannel/11", "-d", "./paused", "-t", "1"]
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=4.0, times=1)
        proc = runner.spawn([*args, "--progress-jsonl"], env=env)
        out = sandbox.workdir / "paused"
        wait_chunks_committed(sandbox, out)
        result = runner.collect(proc, sig=signal.SIGINT, timeout=15).assert_exit(130)
        events = [json.loads(line) for line in result.stderr.splitlines()]
        assert (
            events[-1]["type"] == "error"
            and events[-1]["category"] == "signal"
            and events[-1]["exit_code"] == 130
            and events[-1]["retryable"] is False
            and "retry_after" not in events[-1]
        )
        assert any(e.get("state") == "running" for e in events)
        committed = wait_chunks_committed(sandbox, out)
        cluster.faults.clear()
        cluster.clear_audit()
        plan = runner.run(
            [*args, "--restart", "--dry-run", "--json"], env=env, check=True
        ).json()
        assert plan["dry_run_count"] == 1
        assert "upload.getFile" not in cluster.state.rpc_names
        saved = sandbox.workdir / "resume.json"
        saved.write_text(json.dumps(plan))
        checked = [*args, "--expect-plan", str(saved), "--json-errors"]
        _assert_changed(runner.run(checked, env=env), "restart")
        assert wait_chunks_committed(sandbox, out) == committed
        finished = runner.run(
            [*args, "--continue", "--json"], env=env, check=True
        ).json()["completed"][0]
        assert finished["resumed_bytes"] == committed > 0


def test_agent_read_only_commands_do_not_reconcile(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """chat ls and dl/fwd --dry-run leave an interrupted task's state untouched."""
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(
            cluster,
            file_id=48699,
            msg_id=11,
            file_name="cut.bin",
            size=2 * 1024 * 1024,
        )
        out = sandbox.workdir / "cut"
        out.mkdir()
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=4.0, times=1)
        proc = runner.spawn(
            ["dl", "-u", "https://t.me/testchannel/11", "-d", str(out), "-t", "1"],
            env=env,
        )
        wait_chunks_committed(sandbox, out)
        runner.collect(proc, sig=signal.SIGKILL, timeout=15)
        cluster.faults.clear()

        def states() -> list[tuple[str, str | None]]:
            with contextlib.closing(
                sqlite3.connect(
                    find_sqlite_dbs(sandbox)[0].resolve().as_uri() + "?mode=ro",
                    uri=True,
                )
            ) as db:
                return db.execute("SELECT state,last_error FROM tasks").fetchall()

        for command in (
            ["chat", "ls"],
            ["fwd", "--from", "https://t.me/testchannel/11", "--dry-run"],
            ["dl", "-u", "https://t.me/testchannel/11", "--dry-run"],
        ):
            before = states()
            assert before == [("running", None)]
            runner.run([*command, "--json"], env=env, check=True)
            assert states() == before

        args = ["dl", "-u", "https://t.me/testchannel/11", "-d", str(out), "--json"]
        saved = sandbox.workdir / "after-kill.json"
        saved.write_text(runner.run([*args, "--dry-run"], env=env, check=True).stdout)
        checked = [*args, "--expect-plan", str(saved), "--json-errors"]
        _assert_changed(runner.run([*checked, "--restart"], env=env), "restart")
        resumed = runner.run(checked, env=env, check=True).json()
        assert resumed["completed"][0]["resumed_bytes"] > 0
