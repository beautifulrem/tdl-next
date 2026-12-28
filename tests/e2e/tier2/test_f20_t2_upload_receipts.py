from __future__ import annotations

import json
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
        runner.run([*args, "--topic", "12"], env=env, check=True)
        assert len(cluster.state.sent_media) == 2
        runner.run([*retry, "--restart"], env=env, check=True)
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


def test_failed_upload_reports_what_was_sent(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Message IDs stay available from the failed run and from the retry that skips them."""
    args = ["up", "-c", "testchannel", "--json"]
    for seed, name in enumerate(("a.bin", "b.bin")):
        write_media_file(sandbox.workdir / name, 4096, seed=seed)
        args += ["-p", name]
    with authenticated_cluster(runner) as (cluster, env):
        # The first send succeeds and the second one is rejected.
        cluster.faults.inject_stall("messages.sendMedia", stall_seconds=0.0, times=1)
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.sendMedia",
                action="rpc_error",
                error_code=403,
                error_message="CHAT_WRITE_FORBIDDEN",
                remaining=1,
            )
        )
        failed = runner.run(args, env=env)
        retry = runner.run(args, env=env).assert_ok().json()

    assert failed.returncode == 5, failed.stderr
    # b.bin reached the server, but it was not sent.
    assert "uploaded: b.bin" in failed.stderr and "done:" not in failed.stderr
    summary = json.loads(failed.stdout)
    assert summary["incomplete"] and not retry["incomplete"]
    assert [item["source_path"] for item in summary["uploaded"]] == ["a.bin"]
    assert retry["skipped"] == summary["uploaded"]
    assert [item["source_path"] for item in retry["uploaded"]] == ["b.bin"]


@pytest.mark.parametrize("block_first_write", [True, False])
@pytest.mark.parametrize("failure", ["FAIL, 'simulated write failure'", "IGNORE"])
def test_upload_receipt_write_failure_does_not_repeat_delivery(
    runner: TdlRunner, sandbox: Sandbox, block_first_write: bool, failure: str
) -> None:
    source, _ = write_media_file(sandbox.workdir / "receipt.bin", 65536, seed=255)
    args = ["up", "-p", str(source), "-c", "testchannel", "--rm", "--json"]
    with authenticated_cluster(runner) as (cluster, env):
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
            failed = runner.run(args, env=env)
            assert failed.returncode != 0
            assert source.is_file()
            assert len(cluster.state.sent_media) == (0 if block_first_write else 1)
            assert bool(failed.stdout) != block_first_write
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
        assert "pending.bin'" in retry.stderr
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
            for refused in (failed, retry):
                assert "first.bin' and 1 more" in refused.stderr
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
        assert "do not have permission to send messages" in result.stderr
        assert "receipt rollback blocked" in result.stderr
        assert "--restart" in runner.run(args, env=env).assert_exit(4).stderr
        assert sha256_file(source) == expected and not cluster.state.sent_media
