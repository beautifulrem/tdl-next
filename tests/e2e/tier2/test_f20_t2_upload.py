from __future__ import annotations

import json
import os
import signal
import sqlite3
import time
from contextlib import closing
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_media_file
from harness.mock_dc_client import FaultRule, MockUser, MultiDcMockCluster
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    reassemble_uploaded_parts,
    seed_file,
    sha256_bytes,
    sha256_file,
)
from helpers_state import find_sqlite_dbs

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


@pytest.mark.parametrize("limited_probe", [False, True])
def test_same_numbered_recipients_require_a_typed_target(
    runner: TdlRunner, sandbox: Sandbox, limited_probe: bool
) -> None:
    source, _ = write_media_file(sandbox.workdir / "peer.bin", 2048, seed=19)
    with MultiDcMockCluster() as cluster:
        cluster.state.channels[2001].participants.append(
            MockUser(id=2001, access_hash=555123, username="recipient")
        )
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(cluster, file_id=20201, msg_id=11)
        up = ["up", "-p", str(source), "-c"]
        forward = ["fwd", "--from", "https://t.me/c/2001/11", "--to"]
        for command in [up, forward]:
            if limited_probe:
                cluster.faults.add_rule(
                    FaultRule(
                        rpc_name="channels.getChannels",
                        action="rpc_error",
                        error_code=400,
                        error_message="CHANNEL_INVALID",
                        remaining=1,
                    )
                )
            result = runner.run([*command, "2001"], env=env)
            assert result.returncode == 2 and "ambiguous" in result.stderr
            assert not cluster.state.sent_media and not cluster.state.forwarded_messages
            cluster.faults.clear()
        args = [*up, "user:2001", "--json"]
        plan = runner.run([*args, "--dry-run"], env=env, check=True).json()
        assert plan["dry_run_items"][0]["target_peer_kind"] == "user"
        sent = runner.run(args, env=env, check=True).json()["uploaded"][0]
        assert sent["target_peer_kind"] == "user" and sent["target_peer_id"] == 2001
        plan = runner.run(
            [*forward, "-1000000002001", "--dry-run", "--json"], env=env, check=True
        ).json()
        assert plan["dry_run_items"][0]["to_peer_kind"] == "channel"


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
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        runner.run(args, env=env, check=True)
        (db,) = [p for p in find_sqlite_dbs(sandbox) if p.name == "tdln.sqlite"]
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
                e.rpc_name.startswith("upload.save") for e in cluster.state.audit_log
            )
        runner.run([*args, "--restart"], env=env, check=True)
        assert len(cluster.state.sent_media) == 2


@pytest.mark.parametrize("block_first_write", [True, False])
def test_upload_receipt_write_failure_does_not_repeat_delivery(
    runner: TdlRunner, sandbox: Sandbox, block_first_write: bool
) -> None:
    source, _ = write_media_file(sandbox.workdir / "receipt.bin", 65536, seed=255)
    args = ["up", "-p", str(source), "-c", "testchannel", "--rm"]
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        (db,) = [p for p in find_sqlite_dbs(sandbox) if p.name == "tdln.sqlite"]
        with closing(sqlite3.connect(db)) as conn:
            condition = (
                "1"
                if block_first_write
                else "json_extract(NEW.value_json, '$.completed') = 1"
            )
            conn.execute(
                "CREATE TRIGGER reject_receipt BEFORE INSERT ON app_metadata "
                f"WHEN NEW.key GLOB 'upload_idem:*' AND {condition} "
                "BEGIN SELECT RAISE(FAIL, 'simulated receipt write failure'); END"
            )
            failed = runner.run(args, env=env)
            assert failed.returncode != 0
            assert source.is_file()
            assert len(cluster.state.sent_media) == (0 if block_first_write else 1)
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


@pytest.mark.parametrize("prior_receipt", [False, True])
@pytest.mark.parametrize("blocked", [False, True])
def test_partial_album_cleanup_cannot_resend_the_remaining_file(
    runner: TdlRunner, sandbox: Sandbox, prior_receipt: bool, blocked: bool
) -> None:
    directory = sandbox.workdir / "album"
    first, _ = write_media_file(directory / "a.bin", 8192, seed=31)
    second, _ = write_media_file(directory / "b.bin", 8192, seed=32)
    args = ["up", "-p", str(directory), "-c", "testchannel", "--group"]
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        if prior_receipt:
            runner.run(args, env=env, check=True)
        (db,) = [p for p in find_sqlite_dbs(sandbox) if p.name == "tdln.sqlite"]
        with closing(sqlite3.connect(db)) as conn:
            conn.execute(
                "CREATE TRIGGER interrupt_cleanup BEFORE DELETE ON app_metadata "
                "WHEN OLD.key GLOB 'upload_rm_recovery:*' "
                "BEGIN SELECT RAISE(ABORT, 'interrupted cleanup'); END"
            )
            result = runner.run([*args, "--rm"], env=env)
            assert result.returncode != 0
            assert [e["rpc"] for e in cluster.state.sent_media] == [
                "messages.sendMultiMedia"
            ]
            assert not first.exists() and second.exists()
            conn.execute("DROP TRIGGER interrupt_cleanup")
            if blocked:
                entries = conn.execute(
                    "SELECT value_json FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*'"
                )
                journals = [json.loads(raw) for (raw,) in entries]
                (journal,) = [
                    row for row in journals if Path(row["source"]).name == second.name
                ]
                quarantine = Path(journal["quarantine"])
                quarantine.write_bytes(b"keep")
                for extra in (["--dry-run"], [], []):
                    retry = runner.run([*args, "--rm", *extra], env=env)
                    assert (
                        retry.returncode != 0 and "cleanup is pending" in retry.stderr
                    )
                    assert len(cluster.state.sent_media) == 1
                    assert second.exists() and quarantine.read_bytes() == b"keep"
                # An unrelated replacement at the same name is a new upload.
                second.write_bytes(b"new contents")
                runner.run(args, env=env, check=True)
                assert len(cluster.state.sent_media) == 2
                assert second.exists() and quarantine.read_bytes() == b"keep"
                return
            retry = runner.run([*args, "--rm"], env=env)
            assert len(cluster.state.sent_media) == 1
            assert not first.exists() and not second.exists()
            assert retry.returncode == 0 or "no eligible files" in retry.stderr
            assert not conn.execute(
                "SELECT 1 FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*'"
            ).fetchone()


@pytest.mark.skipif(
    os.name != "posix" or os.geteuid() == 0,
    reason="requires unprivileged Unix file permissions",
)
def test_unreadable_album_member_retains_its_removal_journal(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    directory = sandbox.workdir / "unreadable"
    first, _ = write_media_file(directory / "a.bin", 8192, seed=36)
    second, _ = write_media_file(directory / "b.bin", 8192, seed=37)
    other, _ = write_media_file(sandbox.workdir / "other.bin", 1024, seed=38)
    args = ["up", "-p", str(directory), "-c", "testchannel", "--group", "--rm"]
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        (db,) = [p for p in find_sqlite_dbs(sandbox) if p.name == "tdln.sqlite"]
        with closing(sqlite3.connect(db)) as conn:
            conn.execute(
                "CREATE TRIGGER stop_after_first BEFORE DELETE ON app_metadata "
                "WHEN OLD.key GLOB 'upload_rm_recovery:*' "
                "BEGIN SELECT RAISE(ABORT, 'interrupted cleanup'); END"
            )
            assert runner.run(args, env=env).returncode != 0
            assert not first.exists() and second.exists()
            conn.execute("DROP TRIGGER stop_after_first")
            second.chmod(0)
            try:
                runner.run(["up", "-p", str(other)], env=env, check=True)
                assert conn.execute(
                    "SELECT count(*) FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*'"
                ).fetchone() == (1,)
            finally:
                second.chmod(0o600)
            runner.run(args, env=env)
            assert not second.exists()
            assert len(cluster.state.sent_media) == 2
            assert not conn.execute(
                "SELECT 1 FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*'"
            ).fetchone()


def test_failed_album_journal_does_not_authorize_partial_cleanup(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    directory = sandbox.workdir / "album_atomic"
    first, _ = write_media_file(directory / "a.bin", 8192, seed=33)
    second, _ = write_media_file(directory / "b.bin", 8192, seed=34)
    args = ["up", "-p", str(directory), "-c", "testchannel", "--group", "--rm"]
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        (db,) = [p for p in find_sqlite_dbs(sandbox) if p.name == "tdln.sqlite"]
        with closing(sqlite3.connect(db)) as conn:
            conn.execute(
                "CREATE TRIGGER reject_second BEFORE INSERT ON app_metadata "
                "WHEN NEW.key GLOB 'upload_rm_recovery:*' AND EXISTS "
                "(SELECT 1 FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*') "
                "BEGIN SELECT RAISE(ABORT, 'second journal failed'); END"
            )
            assert runner.run(args, env=env).returncode != 0
            assert first.exists() and second.exists()
            assert not conn.execute(
                "SELECT 1 FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*'"
            ).fetchone()
            conn.execute("DROP TRIGGER reject_second")
        runner.run(args, env=env, check=True)
        assert len(cluster.state.sent_media) == 1
        assert not first.exists() and not second.exists()


def test_interrupted_send_requires_a_deliberate_restart(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    source, _ = write_media_file(sandbox.workdir / "pending.bin", 65536, seed=256)
    args = ["up", "-p", str(source), "-c", "testchannel", "--rm"]
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        (db,) = [p for p in find_sqlite_dbs(sandbox) if p.name == "tdln.sqlite"]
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
        runner.kill_and_collect(proc, sig=signal.SIGKILL)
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
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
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
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_stall("messages.uploadMedia", stall_seconds=15, times=1)
        proc = runner.spawn(args, env=env)
        try:
            deadline = time.monotonic() + 10
            while not any(
                e.rpc_name == "messages.uploadMedia" for e in cluster.state.audit_log
            ):
                assert proc.poll() is None and time.monotonic() < deadline
                time.sleep(0.02)
        finally:
            runner.kill_and_collect(proc, sig=signal.SIGKILL)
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


@pytest.mark.parametrize(
    ("code", "message", "exit_code"),
    [
        (403, "CHAT_WRITE_FORBIDDEN", 5),
        (406, "AUTH_KEY_DUPLICATED", 3),
        (401, "SESSION_PASSWORD_NEEDED", 3),
    ],
)
def test_f20_t2_rm_preserves_local_files_when_send_fails_single_and_group(
    runner: TdlRunner, sandbox: Sandbox, code: int, message: str, exit_code: int
) -> None:
    """`--rm` must NOT delete local files when sendMedia or sendMultiMedia fails (Go uploader.go:71 fix)."""
    single_file, single_sha = write_media_file(
        sandbox.workdir / "keep_single.bin", 64 * 1024, seed=210
    )
    grp_dir = sandbox.workdir / "keep_group"
    grp_a, sha_a = write_media_file(grp_dir / "a.bin", 32 * 1024, seed=211)
    grp_b, sha_b = write_media_file(grp_dir / "b.bin", 32 * 1024, seed=212)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)

        # Single-file send failure must preserve source and exit non-zero.
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.sendMedia",
                action="rpc_error",
                error_code=code,
                error_message=message,
                remaining=None,
            )
        )
        res_single = runner.run(
            ["up", "-p", str(single_file), "-c", "testchannel", "--rm"],
            env=env,
        )
        res_single.assert_exit(exit_code)
        assert single_file.exists()
        assert sha256_file(single_file) == single_sha

        # Grouped sendMultiMedia failure must also preserve all source files and exit non-zero.
        cluster.faults.clear()
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.sendMultiMedia",
                action="rpc_error",
                error_code=code,
                error_message=message,
                remaining=None,
            )
        )
        res_group = runner.run(
            ["up", "-p", str(grp_dir), "-c", "testchannel", "--group", "--rm"],
            env=env,
        )
        res_group.assert_exit(exit_code)
        assert not cluster.state.sent_media
        assert grp_a.exists() and sha256_file(grp_a) == sha_a
        assert grp_b.exists() and sha256_file(grp_b) == sha_b

        # A definite RPC rejection leaves delivery safe to retry without --restart.
        cluster.faults.clear()
        runner.run(
            ["up", "-p", str(single_file), "-c", "testchannel", "--rm"],
            env=env,
            check=True,
        )
        assert not single_file.exists()
        assert len(cluster.state.sent_media) == 1
        runner.run(
            ["up", "-p", str(grp_dir), "-c", "testchannel", "--group", "--rm"],
            env=env,
            check=True,
        )
        assert not grp_a.exists() and not grp_b.exists()
        assert len(cluster.state.sent_media) == 2


def test_f20_t2_flood_wait_on_save_file_part_retries_and_succeeds(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """FLOOD_WAIT_1 on upload.saveFilePart waits/retries and completes upload intact."""
    src_path, expected_sha = write_media_file(
        sandbox.workdir / "fw_up.bin", 256 * 1024, seed=213
    )

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        cluster.faults.inject_flood_wait("upload.saveFilePart", seconds=1, times=1)

        runner.run(
            ["up", "-p", str(src_path), "-c", "testchannel"],
            env=env,
            timeout=20.0,
            check=True,
        )

        assert any("FLOOD_WAIT_1" in item for item in cluster.faults.triggered_history)
        assert len(cluster.state.sent_media) == 1
        fid = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid)) == expected_sha


def test_f20_t2_conflicting_flags_rejected(runner: TdlRunner, sandbox: Sandbox) -> None:
    """Conflicting upload flags (--topic without --chat, -i + -e) exit non-zero."""
    src_path, _ = write_media_file(sandbox.workdir / "flags.bin", 16 * 1024, seed=214)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)

        bad_invocations = (
            ["up", "-p", str(src_path), "--topic", "42"],
            ["up", "-p", str(src_path), "-i", "jpg", "-e", "png"],
        )
        for args in bad_invocations:
            res = runner.run(args, env=env)
            assert res.returncode != 0, (
                f"Expected failure for conflicting args: {args!r}"
            )
            assert "panicked at" not in res.stderr

        assert not cluster.state.sent_media


def test_f20_t2_invalid_thumb_missing_path_and_zero_byte_file(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Non-image .thumb sidecars, missing -p paths, and 0-byte files fail/handle cleanly."""
    bad_thumb_dir = sandbox.workdir / "bad_thumb"
    bad_thumb_dir.mkdir(parents=True, exist_ok=True)
    write_media_file(bad_thumb_dir / "clip.mp4", 16 * 1024, seed=215)
    (bad_thumb_dir / "clip.thumb").write_bytes(b"NOT_A_VALID_IMAGE_PAYLOAD_123456")

    empty_file = sandbox.workdir / "empty.bin"
    empty_file.write_bytes(b"")

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)

        # Non-image .thumb must be rejected without sending media.
        res_thumb = runner.run(
            ["up", "-p", str(bad_thumb_dir), "-c", "testchannel"],
            env=env,
        )
        assert res_thumb.returncode != 0
        assert not cluster.state.sent_media

        # Missing -p target must fail cleanly.
        res_missing = runner.run(
            [
                "up",
                "-p",
                str(sandbox.workdir / "no_such_file.bin"),
                "-c",
                "testchannel",
            ],
            env=env,
        )
        assert res_missing.returncode != 0

        # 0-byte file must be rejected cleanly with usage error (exit 2) and no media sent.
        res_zero = runner.run(
            ["up", "-p", str(empty_file), "-c", "testchannel"],
            env=env,
        )
        res_zero.assert_exit(2)
        assert "panicked at" not in (res_zero.stdout + res_zero.stderr).lower()
        assert any(w in res_zero.stderr.lower() for w in ("0-byte", "empty"))
        assert not cluster.state.sent_media


def test_f20_t2_filters_and_tcp_reset_idempotency(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """`-i` filters uploaded files, and tcp_reset retry is idempotent."""
    filter_dir = sandbox.workdir / "filtered"
    _, txt_sha = write_media_file(filter_dir / "keep.txt", 8 * 1024, seed=216)
    write_media_file(filter_dir / "skip.bin", 8 * 1024, seed=217)
    multi_part_path, multi_sha = write_media_file(
        sandbox.workdir / "multipart.bin", 768 * 1024, seed=218
    )

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)

        # -i txt uploads only keep.txt.
        runner.run(
            ["up", "-p", str(filter_dir), "-c", "testchannel", "-i", "txt"],
            env=env,
            check=True,
        )
        assert len(cluster.state.sent_media) == 1
        assert len(cluster.state.uploaded_parts) == 1
        fid_txt = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid_txt)) == txt_sha

        # tcp_reset on saveFilePart retries cleanly and sends exactly one message (no duplicate).
        cluster.state.sent_media.clear()
        cluster.state.uploaded_parts.clear()
        cluster.faults.inject_tcp_reset("upload.saveFilePart", times=1)
        runner.run(
            ["up", "-p", str(multi_part_path), "-c", "testchannel"],
            env=env,
            timeout=20.0,
            check=True,
        )
        assert any("tcp_reset" in item for item in cluster.faults.triggered_history)
        assert len(cluster.state.sent_media) == 1
        assert len(cluster.state.uploaded_parts) == 1
        fid_mp = next(iter(cluster.state.uploaded_parts))
        assert sha256_bytes(reassemble_uploaded_parts(cluster, fid_mp)) == multi_sha
