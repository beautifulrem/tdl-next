from __future__ import annotations

import json
import os
import sqlite3
from contextlib import closing
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import write_media_file
from harness.mock_dc_client import FaultRule, MockUser, MultiDcMockCluster
from helpers_cluster import (
    authenticated_cluster,
    bootstrap_authenticated_cluster,
    seed_file,
    sha256_file,
    uploaded_hashes,
)
from helpers_state import tdln_db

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


@pytest.mark.parametrize("prior_receipt", [False, True])
@pytest.mark.parametrize("blocked", [False, True])
def test_partial_album_cleanup_cannot_resend_the_remaining_file(
    runner: TdlRunner, sandbox: Sandbox, prior_receipt: bool, blocked: bool
) -> None:
    directory = sandbox.workdir / "album"
    first, _ = write_media_file(directory / "a.bin", 8192, seed=31)
    second, _ = write_media_file(directory / "b.bin", 8192, seed=32)
    args = ["up", "-p", str(directory), "-c", "testchannel", "--group"]
    with authenticated_cluster(runner) as (cluster, env):
        if prior_receipt:
            runner.run(args, env=env, check=True)
        db = tdln_db(sandbox)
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
                    assert retry.returncode != 0
                    assert "b.bin' was delivered" in retry.stderr
                    assert "cleanup is pending" in retry.stderr
                    assert len(cluster.state.sent_media) == 1
                    assert second.exists() and quarantine.read_bytes() == b"keep"
                # An unrelated replacement at the same name is a new upload.
                second.write_bytes(b"new contents")
                sent = runner.run(args, env=env, check=True)
                assert str(quarantine) in sent.stderr
                assert len(cluster.state.sent_media) == 2
                assert second.exists() and quarantine.read_bytes() == b"keep"
                quarantine.unlink()
                assert not runner.run(args, env=env, check=True).stderr
                return
            other, _ = write_media_file(sandbox.workdir / "other.bin", 1024, seed=33)
            checked = ["up", "-p", str(other), "-c", "testchannel"]
            saved = sandbox.workdir / "plan.json"
            plan = runner.run([*checked, "--dry-run", "--plan"], env=env, check=True)
            saved.write_text(plan.stdout)
            runner.run([*checked, "--expect-plan", str(saved)], env=env, check=True)
            assert second.exists(), "a checked run must leave older cleanup alone"
            runner.run([*args, "--rm"], env=env, check=True)
            assert len(cluster.state.sent_media) == 2
            assert not first.exists() and not second.exists()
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
    with authenticated_cluster(runner) as (cluster, env):
        db = tdln_db(sandbox)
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
            runner.run(args, env=env, check=True)
            assert not second.exists()
            assert len(cluster.state.sent_media) == 2
            assert not conn.execute(
                "SELECT 1 FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*'"
            ).fetchone()


def test_recovery_reports_a_deletion_when_a_new_file_took_the_name(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    first, _ = write_media_file(sandbox.workdir / "a.bin", 8192, seed=36)
    second, _ = write_media_file(sandbox.workdir / "b.bin", 8192, seed=37)
    other, _ = write_media_file(sandbox.workdir / "other.bin", 1024, seed=38)
    with authenticated_cluster(runner) as (_, env):
        with closing(sqlite3.connect(tdln_db(sandbox))) as conn:
            conn.execute(
                "CREATE TRIGGER stop_after_first BEFORE DELETE ON app_metadata "
                "WHEN OLD.key GLOB 'upload_rm_recovery:*' "
                "BEGIN SELECT RAISE(ABORT, 'interrupted cleanup'); END"
            )
            args = ["up", "-p", str(first), "-p", str(second), "--group", "--rm"]
            assert runner.run(args, env=env).returncode != 0
            conn.execute("DROP TRIGGER stop_after_first")
            entries = conn.execute(
                "SELECT value_json FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*'"
            )
            journals = [json.loads(raw) for (raw,) in entries]
        (quarantine,) = [
            Path(row["quarantine"])
            for row in journals
            if Path(row["source"]).name == second.name
        ]
        second.rename(quarantine)
        second.write_bytes(b"new contents")
        result = runner.run(["up", "-p", str(other), "--json"], env=env, check=True)
        assert [Path(path).name for path in result.json()["removed_files"]] == ["b.bin"]
        assert not quarantine.exists() and second.read_bytes() == b"new contents"


def test_retry_accepts_a_finished_removal_and_sends_the_rest(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    first, _ = write_media_file(sandbox.workdir / "a.bin", 8192, seed=36)
    second, _ = write_media_file(sandbox.workdir / "b.bin", 8192, seed=37)
    args = ["up", "-p", first.name, "-p", second.name, "--rm", "--json"]
    with authenticated_cluster(runner) as (cluster, env):
        with closing(sqlite3.connect(tdln_db(sandbox))) as conn:
            conn.execute(
                "CREATE TRIGGER stop_after_first BEFORE DELETE ON app_metadata "
                "WHEN OLD.key GLOB 'upload_rm_recovery:*' "
                "BEGIN SELECT RAISE(ABORT, 'interrupted cleanup'); END"
            )
            assert runner.run(args, env=env).returncode != 0
            assert not first.exists() and second.exists()
            conn.execute("DROP TRIGGER stop_after_first")
        # The file is gone, but no run recorded that it was the one to delete it.
        retry = runner.run(args, env=env, check=True)
        assert "a.bin' was sent by an earlier" in retry.stderr
        summary = retry.json()
        assert [Path(row["source_path"]).name for row in summary["uploaded"]] == [
            "b.bin"
        ]
        assert [Path(path).name for path in summary["removed_files"]] == ["b.bin"]
        assert len(cluster.state.sent_media) == 2
        # Nothing was recovered this time, so a missing path is an error again.
        assert runner.run(args, env=env).returncode != 0


@pytest.mark.parametrize("failure", ["ABORT, 'second journal failed'", "IGNORE"])
def test_failed_album_journal_does_not_authorize_partial_cleanup(
    runner: TdlRunner, sandbox: Sandbox, failure: str
) -> None:
    directory = sandbox.workdir / "album_atomic"
    first, _ = write_media_file(directory / "a.bin", 8192, seed=33)
    second, _ = write_media_file(directory / "b.bin", 8192, seed=34)
    args = ["up", "-p", str(directory), "-c", "testchannel", "--group", "--rm"]
    with authenticated_cluster(runner) as (cluster, env):
        db = tdln_db(sandbox)
        with closing(sqlite3.connect(db)) as conn:
            conn.execute(
                "CREATE TRIGGER reject_second BEFORE INSERT ON app_metadata "
                "WHEN NEW.key GLOB 'upload_rm_recovery:*' AND EXISTS "
                "(SELECT 1 FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*') "
                f"BEGIN SELECT RAISE({failure}); END"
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

    with authenticated_cluster(runner) as (cluster, env):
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

    with authenticated_cluster(runner) as (cluster, env):
        cluster.faults.inject_flood_wait("upload.saveFilePart", seconds=1, times=1)

        runner.run(
            ["up", "-p", str(src_path), "-c", "testchannel"],
            env=env,
            timeout=20.0,
            check=True,
        )

        assert any("FLOOD_WAIT_1" in item for item in cluster.faults.triggered_history)
        assert len(cluster.state.sent_media) == 1
        assert uploaded_hashes(cluster) == [expected_sha]


def test_f20_t2_conflicting_flags_rejected(runner: TdlRunner, sandbox: Sandbox) -> None:
    """Conflicting upload flags (--topic without --chat, -i + -e) exit non-zero."""
    src_path, _ = write_media_file(sandbox.workdir / "flags.bin", 16 * 1024, seed=214)

    with authenticated_cluster(runner) as (cluster, env):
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


def test_f20_t2_data_directory_is_never_an_upload_source(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Neither a preview nor an upload accepts the vault, its key, or the database."""
    data_dir = sandbox.home / ".tdl-next"
    with authenticated_cluster(runner) as (cluster, env):
        for name in ("vault.key", "vault.enc", "tdln.sqlite"):
            assert (data_dir / name).is_file()
        for source, extra in (
            (data_dir / "vault.key", []),
            (data_dir / "vault.enc", ["--dry-run"]),
            (data_dir / "tdln.sqlite", []),
        ):
            res = runner.run(
                [
                    "up",
                    "-p",
                    str(source),
                    "-c",
                    "me",
                    *extra,
                    "--json",
                    "--json-errors",
                ],
                env=env,
            )
            error = json.loads(res.stderr.splitlines()[-1])
            assert (res.returncode, error["code"]) == (5, "unsafe_path"), res.stderr
            assert not res.stdout
        # A folder fails as a whole, whichever of its files is rejected first.
        for folder in (data_dir, sandbox.home):
            res = runner.run(["up", "-p", str(folder), "-c", "me", "--json"], env=env)
            assert res.returncode != 0 and not res.stdout, res.stderr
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

    with authenticated_cluster(runner) as (cluster, env):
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

    with authenticated_cluster(runner) as (cluster, env):
        # -i txt uploads only keep.txt.
        runner.run(
            ["up", "-p", str(filter_dir), "-c", "testchannel", "-i", "txt"],
            env=env,
            check=True,
        )
        assert len(cluster.state.sent_media) == 1
        assert uploaded_hashes(cluster) == [txt_sha]

        # tcp_reset on saveFilePart retries cleanly and sends exactly one message (no duplicate).
        cluster.state.sent_media.clear()
        cluster.clear_uploaded()
        cluster.faults.inject_tcp_reset("upload.saveFilePart", times=1)
        runner.run(
            ["up", "-p", str(multi_part_path), "-c", "testchannel"],
            env=env,
            timeout=20.0,
            check=True,
        )
        assert any("tcp_reset" in item for item in cluster.faults.triggered_history)
        assert len(cluster.state.sent_media) == 1
        assert uploaded_hashes(cluster) == [multi_sha]
