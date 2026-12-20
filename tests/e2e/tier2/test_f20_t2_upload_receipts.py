from __future__ import annotations

import json
import os
import signal
import sqlite3
import time
from contextlib import closing
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_media_file
from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import (
    authenticated_cluster,
    bootstrap_authenticated_cluster,
    sha256_file,
)
from helpers_pty import wait_for_cluster_rpc
from helpers_state import tdln_db

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


@pytest.mark.parametrize("explicit_first", [True, False])
def test_general_topic_upload_shares_receipt_with_default(
    runner: TdlRunner, sandbox: Sandbox, explicit_first: bool
) -> None:
    source, _ = write_media_file(sandbox.workdir / "general.bin", 4096, seed=25)
    args = ["up", "-p", str(source), "-c", "testchannel", "--json"]
    explicit = [*args, "--topic", "1"]
    first, retry = (explicit, args) if explicit_first else (args, explicit)
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2001].forum = True
        env = bootstrap_authenticated_cluster(runner, cluster)
        runner.run(first, env=env, check=True)
        for extra in (["--dry-run"], []):
            result = runner.run([*retry, *extra], env=env, check=True).json()
            assert result["skipped_idempotent"] == 1
            assert len(cluster.state.sent_media) == 1
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            receipt = (
                "SELECT value_json, updated_at_ms FROM app_metadata "
                "WHERE key GLOB 'upload_idem:*'"
            )
            # Simulate a clock correction after the first send.
            db.execute(
                "UPDATE app_metadata SET updated_at_ms = updated_at_ms + 86400000 "
                "WHERE key GLOB 'upload_idem:*'"
            )
            db.commit()
            (saved,) = db.execute(receipt)
            cluster.faults.add_rule(
                FaultRule(
                    rpc_name="messages.sendMedia",
                    error_code=406,
                    error_message="TOPIC_CLOSED",
                )
            )
            runner.run([*retry, "--restart"], env=env).assert_exit(5)
            assert db.execute(receipt).fetchone() == saved
            runner.run([*retry, "--restart"], env=env, check=True)
            assert db.execute(receipt).fetchone()[1] > saved[1]
        assert len(cluster.state.sent_media) == 2
        runner.run([*args, "--topic", "12"], env=env, check=True)
        assert len(cluster.state.sent_media) == 3
        runner.run([*first, "--rm"], env=env, check=True)
        assert not source.exists() and len(cluster.state.sent_media) == 3


@pytest.mark.parametrize(
    "receipt", ["truncated", "missing_fields", "missing_digests", "legacy"]
)
def test_existing_upload_receipt_is_not_treated_as_a_new_send(
    runner: TdlRunner, sandbox: Sandbox, receipt: str
) -> None:
    source, _ = write_media_file(sandbox.workdir / "receipt.bin", 8192, seed=20)
    args = ["up", "-p", str(source), "-c", "testchannel"]
    with authenticated_cluster(runner) as (cluster, env):
        runner.run(args, env=env, check=True)
        db = tdln_db(sandbox)
        with closing(sqlite3.connect(db)) as conn:
            ((key, raw),) = conn.execute(
                "SELECT key, value_json FROM app_metadata WHERE key GLOB 'upload_idem:*'"
            )
            record = json.loads(raw)
            if receipt == "truncated":
                raw = raw[:-1]
            elif receipt == "missing_fields":
                raw = "{}"
            else:
                del record["thumb_digests"]
                if receipt == "legacy":
                    del record["source_identities"]
                raw = json.dumps(record)
            conn.execute(
                "UPDATE app_metadata SET value_json = ? WHERE key = ?", (raw, key)
            )
            conn.commit()
            cluster.clear_audit()
            for more in (["--rm"], ["--dry-run", "--json"]):
                retry = runner.run([*args, *more], env=env)
                assert len(cluster.state.sent_media) == 1
                assert source.exists()
                if receipt == "legacy":
                    retry.assert_ok()
                else:
                    assert retry.returncode != 0 and "--restart" in retry.stderr
                assert conn.execute(
                    "SELECT value_json FROM app_metadata WHERE key = ?", (key,)
                ).fetchone() == (raw,)
            assert not any(
                rpc.startswith("upload.save") for rpc in cluster.state.rpc_names
            )
        runner.run([*args, "--restart"], env=env, check=True)
        assert len(cluster.state.sent_media) == 2


@pytest.mark.parametrize("block_first_write", [True, False])
@pytest.mark.parametrize("failure", ["FAIL, 'simulated write failure'", "IGNORE"])
@pytest.mark.parametrize("checked", [False, True])
def test_upload_receipt_write_failure_does_not_repeat_delivery(
    runner: TdlRunner,
    sandbox: Sandbox,
    block_first_write: bool,
    failure: str,
    checked: bool,
) -> None:
    source, _ = write_media_file(sandbox.workdir / "receipt.bin", 65536, seed=255)
    args = ["up", "-p", str(source), "-c", "testchannel", "--rm"]
    with authenticated_cluster(runner) as (cluster, env):
        attempt = args
        if checked:
            plan = sandbox.workdir / "plan.json"
            plan.write_text(
                runner.run([*args, "--dry-run", "--plan"], env=env, check=True).stdout
            )
            attempt = [*args, "--expect-plan", str(plan), "--json", "--json-errors"]
        db = tdln_db(sandbox)
        with closing(sqlite3.connect(db)) as conn:
            condition = (
                "1"
                if block_first_write
                else "json_extract(NEW.value_json, '$.completed') = 1"
            )
            conn.execute(
                f"CREATE TRIGGER reject_receipt BEFORE {'INSERT' if block_first_write else 'UPDATE'} ON app_metadata "
                f"WHEN NEW.key GLOB 'upload_idem:*' AND {condition} "
                f"BEGIN SELECT RAISE({failure}); END"
            )
            failed = runner.run(attempt, env=env)
            assert failed.returncode != 0
            assert source.is_file()
            assert len(cluster.state.sent_media) == (0 if block_first_write else 1)
            if checked and not block_first_write:
                summary = failed.json()
                assert summary["partial"] and not summary["removed_files"]
                assert summary["uploaded"][0]["sent_message_ids"] == [
                    summary["outcomes"][0]["sent_message_id"]
                ]
            else:
                assert not failed.stdout
            conn.execute("DROP TRIGGER reject_receipt")

        retry = runner.run(args, env=env)
        if block_first_write:
            retry.assert_ok()
            assert not source.exists()
        else:
            assert retry.returncode != 0 and "--restart" in retry.stderr
            general = runner.run([*args, "--topic", "1"], env=env)
            assert general.returncode != 0 and "--restart" in general.stderr
            assert source.exists()
        assert len(cluster.state.sent_media) == 1


@pytest.mark.parametrize("output", ["--json", "--jsonl"])
@pytest.mark.parametrize(
    "change", ["receipt", "source", "thumb", "missing", "replaced", "symlink"]
)
def test_checked_upload_rechecks_concurrent_receipt_under_lock(
    runner: TdlRunner, sandbox: Sandbox, change: str, output: str
) -> None:
    fcntl = pytest.importorskip("fcntl")
    folder = sandbox.workdir / "race"
    first, _ = write_media_file(folder / "a.bin", 8192, seed=266)
    source, _ = write_media_file(folder / "b.bin", 8192, seed=267)
    thumb = source.with_suffix(".thumb")
    thumb.write_bytes(bytes.fromhex("ffd8ffe00010ffd9"))
    with authenticated_cluster(runner) as (cluster, env):

        def checked(name: str, *args: str) -> list[str]:
            cmd = ["up", "-p", *args, output, "--json-errors"]
            plan = sandbox.workdir / name
            plan.write_text(
                runner.run([*cmd, "--dry-run", "--plan"], env=env, check=True).stdout
            )
            return [*cmd, "--expect-plan", str(plan)]

        single = checked("single.json", str(source))
        if change != "receipt":
            runner.run(single, env=env, check=True)
        both = checked("both.json", str(folder), "--rm")
        cluster.clear_audit()
        # Stop between batches after the whole plan has passed preflight.
        lockfile = tdln_db(sandbox).with_name("upload-rm.lock")
        lockfile.touch(mode=0o600)
        with lockfile.open("r+b") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            proc = runner.spawn(both, env=env)
            assert wait_for_cluster_rpc(cluster, "messages.sendMedia")
            if change == "receipt":
                runner.run(single, env=env, check=True)
            elif change in ("missing", "symlink"):
                first.rename(sandbox.workdir / "moved.bin")
                if change == "symlink":
                    first.symlink_to(source)
            elif change == "replaced":
                first.write_bytes(b"replacement")
            else:
                path = source if change == "source" else thumb
                saved = path.stat()
                path.write_bytes(path.read_bytes()[:-1] + b"!")
                os.utime(path, ns=(saved.st_atime_ns, saved.st_mtime_ns))
        blocked = runner.collect(proc).assert_exit(1)
        error = json.loads(blocked.stderr.splitlines()[-1])
        assert error["code"] == "plan_changed" and error["phase"] == "execution"
        field = {
            "receipt": "upload_receipt",
            "missing": "would_remove_files",
            "replaced": "would_remove_files",
            "symlink": "would_remove_files",
        }.get(change, "source_id")
        assert error["changes"][0]["field"] == field
        if output == "--jsonl":
            item, summary = blocked.jsonl()
            assert summary["uploaded"] == [item]
        else:
            summary = blocked.json()
        assert summary["partial"]
        assert summary["removed_files"] == (
            [] if field == "would_remove_files" else [str(first)]
        )
        assert (
            summary["plan_id"]
            == json.loads((sandbox.workdir / "both.json").read_text())["plan_id"]
        )
        (sent,) = summary["uploaded"]
        (outcome,) = summary["outcomes"]
        assert sent["source_path"] == str(first) and outcome["plan_index"] == 0
        assert sent["sent_message_ids"] == [outcome["sent_message_id"]]
        if change == "symlink":
            assert first.readlink() == source
            retry = checked("recovery.json", str(folder), "--rm")
            done = runner.run(retry, env=env, check=True).json()
            assert done["unconfirmed_removals"] == [str(first)]
            assert not done["removed_files"] and first.readlink() == source
        elif change == "replaced":
            retry = checked("recovery.json", str(folder), "--rm")
            done = runner.run(retry, env=env, check=True).json()
            assert done["previously_restored_files"] == [str(first.resolve())]
            assert first.read_bytes() == b"replacement" and not done["removed_files"]
        else:
            assert not first.exists()
        assert len(cluster.state.sent_media) == 2 and source.exists() and thumb.exists()


def test_interrupted_send_requires_a_deliberate_restart(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    source, _ = write_media_file(sandbox.workdir / "pending.bin", 65536, seed=256)
    args = ["up", "-p", str(source), "-c", "testchannel", "--rm"]
    with authenticated_cluster(runner) as (cluster, env):
        db = tdln_db(sandbox)
        cluster.faults.inject_stall("messages.sendMedia", stall_seconds=15, times=1)
        proc = runner.spawn(args, env=env)
        deadline = time.monotonic() + 10
        with closing(sqlite3.connect(db)) as conn:
            while not conn.execute(
                "SELECT 1 FROM app_metadata WHERE key GLOB 'upload_idem:*' "
                "AND json_extract(value_json, '$.completed') = 0"
            ).fetchone():
                assert proc.poll() is None and time.monotonic() < deadline
                time.sleep(0.02)
        runner.collect(proc, sig=signal.SIGKILL)
        cluster.faults.clear()
        retry = runner.run(args, env=env)
        assert retry.returncode != 0 and "--restart" in retry.stderr
        assert source.is_file() and not cluster.state.sent_media
        runner.run([*args, "--restart"], env=env, check=True)
        assert not source.exists()
        assert len(cluster.state.sent_media) == 1


@pytest.mark.parametrize("method", ["messages.uploadMedia", "messages.sendMultiMedia"])
def test_album_retry_distinguishes_preparation_from_uncertain_delivery(
    runner: TdlRunner, sandbox: Sandbox, method: str
) -> None:
    folder = sandbox.workdir / "retry-album"
    first, _ = write_media_file(folder / "first.bin", 8192, seed=10)
    second, _ = write_media_file(folder / "second.bin", 8192, seed=11)
    args = ["up", "-p", str(folder), "-c", "testchannel", "--group", "--rm"]
    with authenticated_cluster(runner) as (cluster, env):
        cluster.faults.add_rule(
            FaultRule(rpc_name=method, error_code=500, error_message="INTERNAL")
        )
        failed = runner.run(args, env=env)
        assert failed.returncode != 0
        assert not cluster.state.sent_media
        assert first.is_file() and second.is_file()
        retry = runner.run(args, env=env)
        if method == "messages.uploadMedia":
            retry.assert_ok()
            assert [m["rpc"] for m in cluster.state.sent_media] == [
                "messages.sendMultiMedia"
            ]
            assert not first.exists() and not second.exists()
        else:
            assert retry.returncode != 0 and "--restart" in retry.stderr
            assert not cluster.state.sent_media
            assert first.is_file() and second.is_file()


def test_interrupted_album_preparation_allows_normal_retry(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    folder = sandbox.workdir / "stalled-album"
    for name in ["a.bin", "b.bin"]:
        write_media_file(folder / name, 8192, seed=13)
    args = ["up", "-p", str(folder), "-c", "testchannel", "--group"]
    with authenticated_cluster(runner) as (cluster, env):
        cluster.faults.inject_stall("messages.uploadMedia", stall_seconds=15, times=1)
        proc = runner.spawn(args, env=env)
        try:
            deadline = time.monotonic() + 10
            while "messages.uploadMedia" not in cluster.state.rpc_names:
                assert proc.poll() is None and time.monotonic() < deadline
                time.sleep(0.02)
        finally:
            runner.collect(proc, sig=signal.SIGKILL)
        cluster.faults.clear()
        assert not cluster.state.sent_media
        runner.run(args, env=env, check=True)
        assert [m["rpc"] for m in cluster.state.sent_media] == [
            "messages.sendMultiMedia"
        ]


@pytest.mark.parametrize(
    ("message", "exit_code"),
    [
        ("TOPIC_CLOSED", 5),
        ("TOPIC_DELETED", 6),
        ("ALLOW_PAYMENT_REQUIRED", 5),
        ("UNKNOWN_RESPONSE", 4),
    ],
)
def test_upload_only_retries_definite_406_rejections(
    runner: TdlRunner, sandbox: Sandbox, message: str, exit_code: int
) -> None:
    source, _ = write_media_file(sandbox.workdir / "topic.bin", 4096, seed=26)
    args = ["up", "-p", str(source), "-c", "testchannel", "--topic", "12", "--rm"]
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2001].forum = True
        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.sendMedia", error_code=406, error_message=message
            )
        )
        failed = runner.run(args, env=env)
        failed.assert_exit(exit_code)
        assert source.exists() and not cluster.state.sent_media
        cluster.faults.clear()
        retry = runner.run(args, env=env)
        if message == "UNKNOWN_RESPONSE":
            assert retry.returncode != 0 and "--restart" in retry.stderr
            assert source.exists() and not cluster.state.sent_media
        else:
            retry.assert_ok()
            assert not source.exists() and len(cluster.state.sent_media) == 1


@pytest.mark.parametrize("restart", [False, True])
def test_explicit_rejection_and_receipt_rollback_failure_are_both_reported(
    runner: TdlRunner,
    sandbox: Sandbox,
    restart: bool,
) -> None:
    source, expected = write_media_file(sandbox.workdir / "source.bin", 4096)
    args = ["up", "-p", str(source), "-c", "testchannel"]
    with authenticated_cluster(runner) as (cluster, env):
        if restart:
            runner.run(args, env=env, check=True)
            cluster.clear_sent()
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.sendMedia",
                error_code=403,
                error_message="CHAT_WRITE_FORBIDDEN",
            )
        )
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            op = "UPDATE" if restart else "DELETE"
            condition = (
                "AND json_extract(NEW.value_json, '$.completed') = 1" if restart else ""
            )
            db.execute(
                f"CREATE TRIGGER reject_rollback BEFORE {op} ON app_metadata "
                f"WHEN OLD.key GLOB 'upload_idem:*' {condition} "
                "BEGIN SELECT RAISE(ABORT, 'receipt rollback blocked'); END"
            )
            flags = ["--restart"] if restart else []
            result = runner.run([*args, "--rm", *flags], env=env).assert_exit(5)
            db.execute("DROP TRIGGER reject_rollback")
        assert "CHAT_WRITE_FORBIDDEN" in result.stderr
        assert "receipt rollback blocked" in result.stderr
        assert "--restart" in runner.run(args, env=env).assert_exit(4).stderr
        assert sha256_file(source) == expected and not cluster.state.sent_media
