from __future__ import annotations

import json
import signal
import sqlite3
import time
from contextlib import closing
from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import FaultRule, MockChannel, MultiDcMockCluster
from helpers_cluster import (
    authenticated_cluster,
    bootstrap_authenticated_cluster,
    seed_file,
    seed_forward_target,
)
from helpers_state import tdln_db

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


@pytest.mark.parametrize("topic", [1, 42])
def test_sending_to_a_forum_topic_root_uses_the_correct_reply_fields(
    runner: TdlRunner, topic: int
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2003] = MockChannel(
            id=2003,
            access_hash=444455556666,
            title="Forum",
            username="destination",
            megagroup=True,
            broadcast=False,
            forum=True,
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(cluster, file_id=2601, msg_id=11)
        args = ["fwd", "--to", "destination", "--topic", str(topic)]
        for mid in [10, 11]:
            args.extend(["--from", f"https://t.me/c/2001/{mid}"])
        runner.run([*args, "--mode", "direct"], env=env, check=True)
        root = None if topic == 1 else topic
        assert len(cluster.state.forwarded_messages) == 2
        for rec in cluster.state.forwarded_messages:
            assert rec["reply_to_top_id"] == root
            assert rec["reply_to_msg_id"] is None
        cluster.clear_sent()
        runner.run([*args, "--mode", "clone"], env=env, check=True)
        cloned = cluster.state.sent_media
        assert {rec["rpc"] for rec in cloned} == {
            "messages.sendMedia",
            "messages.sendMessage",
        }
        for rec in cloned:
            assert rec["reply_to_msg_id"] == root
            assert rec["reply_to_top_id"] is None
            assert rec["has_reply_to"] == (root is not None)


def test_read_only_sends_nothing_but_still_previews_and_downloads(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`TDLN_READ_ONLY=1` refuses a real upload or forward, and nothing else."""
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(cluster, file_id=2701, msg_id=11)
        source = sandbox.workdir / "note.bin"
        source.write_bytes(b"x" * 2048)
        locked = {**env, "TDLN_READ_ONLY": "1"}
        up = ["up", "-p", str(source), "-c", "me"]
        fwd = ["fwd", "--from", "https://t.me/c/2001/11", "--to", "me"]
        for command in (up, fwd):
            res = runner.run([*command, "--json", "--json-errors"], env=locked)
            error = json.loads(res.stderr.splitlines()[-1])
            assert (res.returncode, error["code"]) == (5, "policy"), res.stderr
            assert "TDLN_READ_ONLY" in error["message"]
            assert not res.stdout
            preview = runner.run(
                [*command, "--dry-run", "--json"], env=locked, check=True
            ).json()
            assert preview["dry_run_count"] == 1
        assert not cluster.state.sent_media
        assert not cluster.state.forwarded_messages

        download = ["dl", "-u", "https://t.me/c/2001/11", "-d", "out"]
        runner.run(download, env=locked, check=True)
        assert list((sandbox.workdir / "out").iterdir())

        res = runner.run(up, env={**env, "TDLN_READ_ONLY": "maybe"})
        assert res.returncode == 2, res.stderr
        assert not cluster.state.sent_media
        runner.run(up, env=env, check=True)
        assert cluster.state.sent_media


def test_direct_caption_removal_requires_explicit_author_choice(
    runner: TdlRunner,
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(cluster, file_id=21110, msg_id=10, noforwards=True)
        seed_file(cluster, file_id=21111, msg_id=11, text="keep private")
        first = ["fwd", "--drop-captions", "--from", "https://t.me/c/2001/10"]
        batch = [*first, "--from", "https://t.me/c/2001/11"]
        for extra in (["--dry-run"], []):
            result = runner.run([*batch, *extra], env=env)
            assert result.returncode == 2
            assert "--drop-author" in result.stderr and "--mode clone" in result.stderr
            assert not cluster.state.forwarded_messages
            assert not cluster.state.sent_media

        runner.run([*batch, "--drop-author"], env=env, check=True)
        records = cluster.state.forwarded_messages
        assert len(records) == 1
        assert records[0]["source_msg_ids"] == [11]
        assert cluster.state.sent_media
        assert all(r["drop_author"] and r["drop_media_captions"] for r in records)


def test_f21_t2_thread_zero_does_not_crash_or_send_invalid_reply_to(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`--to me` (Saved Messages, thread=0) omits ReplyToMsgID=0 instead of crashing (Go forwarder.go fix)."""
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(
            cluster,
            file_id=21101,
            size=32_768,
            seed=230,
            file_name="t0.bin",
        )

        for extra_flags in ([], ["--topic", "0"]):
            res_direct = runner.run(
                [
                    "forward",
                    "--from",
                    "https://t.me/c/2001/11",
                    "--to",
                    "me",
                    "--mode",
                    "direct",
                    *extra_flags,
                ],
                env=env,
                check=True,
            )
            assert "panicked at" not in res_direct.stderr
            res_clone = runner.run(
                [
                    "forward",
                    "--from",
                    "https://t.me/c/2001/11",
                    "--to",
                    "me",
                    "--mode",
                    "clone",
                    *extra_flags,
                ],
                env=env,
                check=True,
            )
            assert "panicked at" not in res_clone.stderr

        self_uid = cluster.state.self_user.id
        fwds = cluster.state.forwarded_messages
        assert len(fwds) == 2
        for fwd in fwds:
            assert fwd["peer_kind"] == "user"
            assert fwd["peer_id"] == self_uid
            assert fwd["reply_to_msg_id"] is None
            assert fwd["reply_to_top_id"] is None

        sent = cluster.state.sent_media
        assert len(sent) == 2
        for rec in sent:
            assert rec["peer_kind"] == "user"
            assert rec["peer_id"] == self_uid
            assert rec["reply_to_msg_id"] is None
            assert rec["reply_to_top_id"] is None
            assert rec["has_reply_to"] is False


@pytest.mark.parametrize(
    ("kind", "replace"), [("download", False), ("upload", False), ("upload", True)]
)
def test_interrupted_clone_retires_its_staging_task(
    runner: TdlRunner, sandbox: Sandbox, kind: str, replace: bool
) -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2001].noforwards = True
        cluster.state.channels[2002] = MockChannel(
            id=2002, access_hash=333344445555, title="Target", username="targetchan"
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(cluster, file_id=21200, msg_id=11, size=65536, noforwards=True)
        rpc = "upload.getFile" if kind == "download" else "upload.saveFilePart"
        cluster.faults.inject_stall(rpc, stall_seconds=15, times=1)
        proc = runner.spawn(
            [
                "fwd",
                "--from",
                "https://t.me/c/2001/11",
                "--to",
                "targetchan",
                "--mode",
                "clone",
            ],
            env=env,
        )
        db = tdln_db(sandbox)
        root = db.parent / "staging"
        deadline = time.monotonic() + 10
        with closing(sqlite3.connect(db)) as conn:
            while not conn.execute(
                "SELECT 1 FROM tasks WHERE kind=? AND state='running'", (kind,)
            ).fetchone() or not any(root.glob("clone_*/*")):
                assert proc.poll() is None and time.monotonic() < deadline
                time.sleep(0.02)
            runner.collect(proc, sig=signal.SIGKILL, timeout=5)
            (staged,) = [p for p in root.glob("clone_*/*") if p.is_file()]
            if kind == "upload":
                assert staged.stat().st_size == 65536
            if replace:
                replacement = root / "replacement.bin"
                replacement.write_bytes(b"x" * 65536)
                replacement.replace(staged)
            unrelated = root / "clone_unrelated"
            unrelated.mkdir()
            (unrelated / "user.bin").write_bytes(b"keep")
            cluster.faults.clear()
            runner.run(
                [
                    "chat",
                    "export",
                    "-c",
                    "testchannel",
                    "-T",
                    "last",
                    "-i",
                    "1",
                    "-o",
                    "out.json",
                ],
                env=env,
                check=True,
            )
            if replace:
                assert staged.read_bytes() == b"x" * 65536
            else:
                assert not staged.parent.exists()
            assert conn.execute(
                "SELECT count(*) FROM app_metadata WHERE key GLOB 'clone_staging:*'"
            ).fetchone() == (int(replace),)
            assert (unrelated / "user.bin").read_bytes() == b"keep"
            assert conn.execute(
                "SELECT state FROM tasks WHERE kind=?", (kind,)
            ).fetchall() == [("canceled",)]


def test_f21_t2_clone_failure_exits_nonzero(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """CHAT_WRITE_FORBIDDEN during `forward --mode clone` exits non-zero (fixing swallowed Go error)."""
    with MultiDcMockCluster() as cluster:
        seed_forward_target(cluster)
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=21102,
            size=65_536,
            seed=231,
            file_name="fail_clone.bin",
        )
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.sendMedia",
                action="rpc_error",
                error_code=403,
                error_message="CHAT_WRITE_FORBIDDEN",
                remaining=None,
            )
        )

        res = runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2001/11",
                "--to",
                "targetchan",
                "--mode",
                "clone",
            ],
            env=env,
        )
        assert res.returncode != 0


@pytest.mark.parametrize("mode", ["direct", "clone"])
def test_failed_batch_reports_what_was_sent(runner: TdlRunner, mode: str) -> None:
    """A retry can leave out the confirmed messages instead of sending them twice."""
    rpc = "messages.forwardMessages" if mode == "direct" else "messages.sendMedia"
    with authenticated_cluster(runner) as (cluster, env):
        args = ["fwd", "--mode", mode, "--json"]
        for msg_id in (11, 12, 13):
            seed_file(cluster, file_id=21200 + msg_id, msg_id=msg_id)
            args += ["--from", f"https://t.me/c/2001/{msg_id}"]
        # The first send succeeds and the second one is rejected.
        cluster.faults.inject_stall(rpc, stall_seconds=0.0, times=1)
        cluster.faults.add_rule(
            FaultRule(
                rpc_name=rpc,
                action="rpc_error",
                error_code=403,
                error_message="CHAT_WRITE_FORBIDDEN",
                remaining=1,
            )
        )
        failed = runner.run(args, env=env)

    assert failed.returncode == 5, failed.stderr
    summary = json.loads(failed.stdout)
    assert summary["incomplete"]
    assert len(summary["sent_message_ids"]) == 1
    assert [
        (item["message_ids"], item["sent_message_ids"], item["confirmed"])
        for item in summary["items"]
    ] == [([11], summary["sent_message_ids"], True), ([12], [], False)]


def test_f21_t2_private_c_url_and_comment_link_parsing(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Private `/c/<id>/<msg>` links resolve channel `<id>` (and `?comment=` never resolves username 'c')."""
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2001].linked_chat_id = 2003
        seed_forward_target(cluster)
        cluster.state.channels[2003] = MockChannel(
            id=2003,
            access_hash=444455556666,
            title="Linked Discussion",
            username="linkeddisc",
            megagroup=True,
            broadcast=False,
            participants=[cluster.state.self_user],
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=21103,
            size=32_768,
            seed=232,
            chat_id=2001,
            msg_id=11,
            file_name="priv.bin",
        )
        seed_file(
            cluster,
            file_id=21104,
            size=32_768,
            seed=233,
            chat_id=2003,
            msg_id=12,
            file_name="comment.bin",
            reply_to_msg_id=11,
        )

        # Standard private /c/2001/11 forwards cleanly.
        runner.run(
            ["forward", "--from", "https://t.me/c/2001/11", "--to", "targetchan"],
            env=env,
            check=True,
        )
        assert len(cluster.state.forwarded_messages) == 1

        # Private /c/2001/11?comment=12 resolves linked discussion 2003 and forwards msg 12
        # without triggering Go tutil.go:44 bug ("c" as username).
        cluster.clear_audit()
        res_comment = runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2001/11?comment=12",
                "--to",
                "targetchan",
            ],
            env=env,
            check=True,
        )
        assert "USERNAME_NOT_OCCUPIED" not in res_comment.stderr
        assert "panicked at" not in res_comment.stderr
        assert len(cluster.state.forwarded_messages) == 2
        assert cluster.state.forwarded_messages[1]["source_msg_ids"] == [12]
        assert cluster.state.forwarded_messages[1]["from_peer_id"] == 2003
        # Only `--to targetchan` resolves a username; `/c/2001/11?comment=12` must never resolve "c".
        resolve_count = cluster.state.rpc_names.count("contacts.resolveUsername")
        assert resolve_count == 1, (
            f"Expected only --to username lookup, got {resolve_count}"
        )

        # An unrelated partial update keeps the discussion link. An
        # explicit null removes it, so later previews cannot use it.
        preview = [
            "fwd",
            "--from",
            "https://t.me/c/2001/11?comment=12",
            "--dry-run",
            "--json",
        ]
        cluster.state._http.post("/v1/seed/channel", {"id": 2001, "title": "Updated"})
        linked = runner.run(preview, env=env, check=True).json()
        assert linked["dry_run_items"][0]["from_peer_id"] == 2003
        cluster.state.channels[2001].linked_chat_id = None
        unlinked = runner.run(preview, env=env)
        assert unlinked.returncode != 0
        assert "no linked discussion group" in unlinked.stderr
        assert len(cluster.state.forwarded_messages) == 2


def test_f21_t2_invalid_mode_and_bad_to_rejected(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Invalid --mode and unresolvable --to reject before sending."""
    with authenticated_cluster(runner) as (cluster, env):
        seed_file(
            cluster,
            file_id=21105,
            size=32_768,
            seed=234,
            file_name="bad_opts.bin",
        )

        bad_invocations = (
            ["forward", "--from", "https://t.me/c/2001/11", "--mode", "bogus_mode"],
            ["forward", "--from", "https://t.me/c/2001/11", "--to", "12345"],
        )
        for args in bad_invocations:
            res = runner.run(args, env=env)
            assert res.returncode != 0, (
                f"Expected failure for invalid forward args: {args!r}"
            )
            assert "panicked at" not in res.stderr

        assert not cluster.state.forwarded_messages
        assert not cluster.state.sent_media


def test_f21_t2_flood_wait_retry_and_no_temp_file_leak_on_clone_error(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """FLOOD_WAIT retries cleanly, and clone failure leaves zero leaked temp files in TMPDIR/workdir."""
    tmp_probe = sandbox.workdir / "isolated_tmpdir"
    tmp_probe.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        seed_forward_target(cluster)
        env = bootstrap_authenticated_cluster(runner, cluster)
        env["TMPDIR"] = str(tmp_probe)
        seed_file(
            cluster,
            file_id=21106,
            size=65_536,
            seed=235,
            file_name="fw_fwd.bin",
        )

        # 1. FLOOD_WAIT_1 on forwardMessages recovers cleanly.
        cluster.faults.inject_flood_wait("messages.forwardMessages", seconds=1, times=1)
        runner.run(
            ["forward", "--from", "https://t.me/c/2001/11", "--to", "targetchan"],
            env=env,
            timeout=20.0,
            check=True,
        )
        assert any("FLOOD_WAIT_1" in item for item in cluster.faults.triggered_history)
        assert len(cluster.state.forwarded_messages) == 1

        # 2. Clone error must leave zero leaked temp files in TMPDIR or sandbox.workdir.
        cluster.faults.clear()
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.sendMedia",
                action="rpc_error",
                error_code=403,
                error_message="CHAT_WRITE_FORBIDDEN",
                remaining=None,
            )
        )
        res_err = runner.run(
            [
                "forward",
                "--from",
                "https://t.me/c/2001/11",
                "--to",
                "targetchan",
                "--mode",
                "clone",
            ],
            env=env,
        )
        assert res_err.returncode != 0
        assert list(tmp_probe.iterdir()) == []
        leaked_parts = [
            p
            for p in sandbox.workdir.rglob("*")
            if p.is_file()
            and (p.name.startswith("tdl_") or p.name.endswith((".part", ".tmp")))
        ]
        assert leaked_parts == []
