from __future__ import annotations

import json
import os
import signal
import sqlite3
import sys
import time
from contextlib import closing
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import TYPE_CHECKING
from uuid import uuid4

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
from helpers_media import make_minimal_jpeg
from helpers_pty import wait_for_cluster_rpc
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


def test_checked_removal_checks_all_volumes_before_upload(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    device = sandbox.workdir.stat().st_dev
    for root in (Path("/dev/shm"), Path(__file__).resolve().parents[3] / "target"):
        if root.is_dir() and os.access(root, os.W_OK) and root.stat().st_dev != device:
            break
    else:
        pytest.skip("requires a second writable filesystem")
    with (
        TemporaryDirectory(dir=root) as other,
        authenticated_cluster(runner) as (cluster, env),
    ):
        local, _ = write_media_file(sandbox.workdir / "a.bin", 8192, seed=11)
        remote, _ = write_media_file(Path(other) / "z.bin", 8192, seed=12)
        args = ["up", "-p", str(local), "-p", str(remote), "--rm", "--json"]
        plan = sandbox.workdir / "checked.json"
        plan.write_text(
            runner.run([*args, "--dry-run", "--plan"], env=env, check=True).stdout
        )
        cluster.clear_audit()
        result = runner.run([*args, "--expect-plan", str(plan)], env=env).assert_exit(5)
        assert "same filesystem" in result.stderr
        assert local.exists() and remote.exists() and not cluster.state.sent_media
        assert not any(rpc.startswith("upload.") for rpc in cluster.state.rpc_names)


def _interrupt_album(
    runner: TdlRunner, env: dict[str, str], name: str, *, nested=False
):
    sandbox = runner.sandbox
    directory = sandbox.workdir / name
    first, _ = write_media_file(directory / "a.bin", 8192, seed=31)
    second, _ = write_media_file(
        directory / ("sub/b.bin" if nested else "b.bin"), 8192, seed=32
    )
    args = ["up", "-p", name, "--group", "--rm", "--json"]
    saved = sandbox.workdir / f"{name}.json"
    preview = [*args, "--dry-run", "--plan"]
    saved.write_text(runner.run(preview, env=env, check=True).stdout)
    checked = [*args, "--expect-plan", str(saved), "--json-errors"]
    with closing(sqlite3.connect(tdln_db(sandbox))) as db:
        db.execute(
            "CREATE TRIGGER interrupt_cleanup BEFORE DELETE ON app_metadata "
            "WHEN OLD.key GLOB 'upload_rm_recovery:checked:*' "
            "BEGIN SELECT RAISE(ABORT, 'interrupted cleanup'); END"
        )
        summary = runner.run(checked, env=env).assert_exit(5).json()
        db.execute("DROP TRIGGER interrupt_cleanup")
    assert summary["partial"]
    assert len(summary["outcomes"]) == json.loads(saved.read_text())["dry_run_count"]
    assert summary["removed_files"] == [str(first.relative_to(sandbox.workdir))]
    assert not first.exists() and second.exists()
    return preview, checked, saved, second


_CHECKED_JOURNALS = (
    "SELECT value_json FROM app_metadata WHERE key GLOB 'upload_rm_recovery:checked:*'"
)


def _stage_pending(conn: sqlite3.Connection, source: Path) -> Path:
    (raw,) = conn.execute(
        _CHECKED_JOURNALS + " AND json_extract(value_json, '$.source') = ?",
        (str(source.resolve()),),
    ).fetchone()
    slot = json.loads(raw)["quarantine"]
    assert slot.startswith("\0tdln-private-v1:")
    return source.rename(slot.split(":", 1)[1])


def _interrupt_restore_ack(runner: TdlRunner, env, db, checked):
    db.execute(
        "CREATE TRIGGER stop_restore BEFORE DELETE ON app_metadata "
        "WHEN OLD.key GLOB 'upload_rm_recovery:*' "
        "AND json_extract(OLD.value_json, '$.restoring') IS NOT NULL "
        "BEGIN SELECT RAISE(ABORT, 'restore acknowledgement failed'); END"
    )
    try:
        return runner.run(checked, env=env).assert_exit(5).json()
    finally:
        db.execute("DROP TRIGGER stop_restore")


def test_occupied_restore_keeps_its_journal_while_other_cleanup_finishes(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        other, _ = write_media_file(sandbox.workdir / "album/c.bin", 4096, seed=51)
        preview, checked, saved, source = _interrupt_album(runner, env, "album")
        source.write_bytes(b"replacement")
        legacy, _ = write_media_file(source.with_name("legacy.bin"), 4096, seed=48)
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            staged = _stage_pending(db, source)
            old_stage, _ = _legacy_removal(runner, env, db, legacy)
        old_stage.write_bytes(b"independent")
        restore = {str(old_stage): str(legacy.relative_to(sandbox.workdir))}
        source.write_bytes(b"occupied")
        blocked = {str(staged): str(source.resolve())}
        plan = runner.run(preview, env=env, check=True)
        assert plan.json()["blocked_restorations"] == blocked
        assert plan.json()["restorations"] == restore
        assert plan.json()["would_remove_files"] == [str(other.resolve())]
        saved.write_text(plan.stdout)
        old_stage.write_bytes(b"updated")
        runner.run(checked, env=env).assert_exit(1)
        assert other.exists() and not legacy.exists()
        saved.write_text(runner.run(preview, env=env, check=True).stdout)
        result = runner.run(checked, env=env).assert_exit(5).json()
        assert result["partial"] and result["blocked_restorations"] == blocked
        assert result["restorations"] == restore and legacy.read_bytes() == b"updated"
        assert not old_stage.exists()
        assert result["removed_files"] == [str(other.resolve())] and not other.exists()
        assert (
            staged.read_bytes() == b"replacement" and source.read_bytes() == b"occupied"
        )
        lone = runner.run(preview, env=env, check=True)
        only = lone.json()
        assert only["blocked_restorations"] == blocked
        assert not only["would_remove_files"] and "restorations" not in only
        saved.write_text(lone.stdout)
        conflict = runner.run(checked, env=env).assert_exit(5).json()
        assert conflict["partial"] and conflict["blocked_restorations"] == blocked
        assert not conflict["removed_files"] and not conflict["uploaded"]
        source.rename(source.with_suffix(".saved"))
        stale = runner.run(checked, env=env).assert_exit(1)
        assert json.loads(stale.stderr.splitlines()[-1])["code"] == "plan_changed"
        assert not source.exists() and staged.read_bytes() == b"replacement"
        retry = runner.run(preview, env=env, check=True)
        assert retry.json()["restorations"] == blocked
        saved.write_text(retry.stdout)
        runner.run(checked, env=env, check=True)
        assert source.read_bytes() == b"replacement" and not staged.exists()
        assert len(cluster.state.sent_media) == 2


def _wait_for_shared_lock(fcntl, guard):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        try:
            fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return
        fcntl.flock(guard, fcntl.LOCK_UN)
        time.sleep(0.02)
    pytest.fail("checked upload did not finish preflight")


def test_checked_upload_rechecks_files_excluded_by_pending_cleanup(
    runner: TdlRunner,
) -> None:
    fcntl = pytest.importorskip("fcntl")
    with authenticated_cluster(runner) as (cluster, env):
        _, _, saved, held = _interrupt_album(runner, env, "album")
        write_media_file(held.with_name("c.bin"), 4096, seed=57)
        args = ["up", "-p", "album", "--json", "--json-errors"]
        plan = runner.run([*args, "--dry-run", "--plan"], env=env, check=True)
        assert plan.json()["skipped_idempotent"] == 1
        saved.write_text(plan.stdout)
        data = tdln_db(runner.sandbox).parent
        (account,) = data.glob("tdln.transfer.*.lock")
        # The shared global lock is taken after plan comparison, before the account lock.
        with (
            account.open("r+b") as lock,
            (data / "tdln.transfer.lock").open("r+b") as guard,
        ):
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            proc = runner.spawn([*args, "--expect-plan", str(saved)], env=env)
            _wait_for_shared_lock(fcntl, guard)
            before = held.stat()
            held.write_bytes(b"x" * before.st_size)
            os.utime(held, ns=(before.st_atime_ns, before.st_mtime_ns))
        result = runner.collect(proc).assert_exit(1)
        error = json.loads(result.stderr.splitlines()[-1])
        assert error["code"] == "plan_changed" and error["phase"] == "execution"
        assert error["changes"][0]["field"] == "source_id"
        assert len(cluster.state.sent_media) == 1 and held.exists()


@pytest.mark.parametrize("change", ["occupy", "vacate", "move_parent"])
def test_restoration_conflict_changes_while_waiting_for_cleanup(
    runner: TdlRunner, sandbox: Sandbox, change: str
) -> None:
    fcntl = pytest.importorskip("fcntl")
    with authenticated_cluster(runner) as (cluster, env):
        write_media_file(sandbox.workdir / "album/other/c.bin", 4096, seed=52)
        preview, checked, saved, _ = _interrupt_album(runner, env, "album", nested=True)
        db_path = tdln_db(sandbox)
        with closing(sqlite3.connect(db_path)) as db:
            rows = db.execute(_CHECKED_JOURNALS + " ORDER BY key")
            remaining = (json.loads(raw) for (raw,) in rows)
            source, other = (
                Path(row["source"]) for row in remaining if not row.get("verified")
            )
            source.write_bytes(b"replacement")
            staged = _stage_pending(db, source)
            if change == "move_parent":
                saved.write_text(runner.run(preview, env=env, check=True).stdout)
                _interrupt_restore_ack(runner, env, db, checked)
                assert source.read_bytes() == b"replacement" and not staged.exists()
        (account,) = db_path.parent.glob("tdln.transfer.*.lock")
        if change == "vacate":
            source.write_bytes(b"occupied")
        saved.write_text(runner.run(preview, env=env, check=True).stdout)
        with (
            db_path.with_name("upload-rm.lock").open("r+b") as lock,
            account.open("r+b") as guard,
        ):
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            proc = runner.spawn(checked, env=env)
            # Checked execution takes the shared account lock after comparing the plan.
            _wait_for_shared_lock(fcntl, guard)
            if change == "move_parent":
                source.parent.rename(sandbox.workdir / "moved")
                source.parent.mkdir()
            elif change == "vacate":
                source.rename(source.with_suffix(".saved"))
            else:
                source.write_bytes(b"occupied")
        result = runner.collect(proc).assert_exit(1)
        error = json.loads(result.stderr.splitlines()[-1])
        assert error["code"] == "plan_changed" and error["phase"] == "execution"
        assert error["changes"][0]["field"] == "blocked_restorations"
        assert not other.exists()
        summary = result.json()
        assert summary["partial"] and summary["removed_files"] == [str(other)]
        if change == "move_parent":
            assert not source.exists() and not staged.exists()
            assert (
                sandbox.workdir / "moved" / source.name
            ).read_bytes() == b"replacement"
            assert summary["blocked_restorations"] == {str(staged): str(source)}
            assert "previously_restored_files" not in summary
        elif change == "vacate":
            assert staged.read_bytes() == b"replacement"
            assert not source.exists() and "blocked_restorations" not in summary
        else:
            assert staged.read_bytes() == b"replacement"
            assert source.read_bytes() == b"occupied"
            assert summary["blocked_restorations"] == {str(staged): str(source)}
        assert len(cluster.state.sent_media) == 1


def test_checked_removal_reports_a_replacement_restored_after_delivery(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        source, _ = write_media_file(sandbox.workdir / "source.bin", 8192, seed=37)
        args = ["up", "-p", source.name, "--rm", "--json"]
        preview = [*args, "--dry-run", "--plan"]
        saved = sandbox.workdir / "plan.json"
        saved.write_text(runner.run(preview, env=env, check=True).stdout)
        cluster.faults.inject_stall("messages.sendMedia", stall_seconds=1, times=1)
        proc = runner.spawn(
            [*args, "--expect-plan", str(saved), "--json-errors"], env=env
        )
        assert wait_for_cluster_rpc(cluster, "messages.sendMedia")
        source.write_bytes(b"replacement")
        result = runner.collect(proc).assert_exit(1)
        assert json.loads(result.stderr.splitlines()[-1])["code"] == "plan_changed"
        summary = result.json()
        assert summary["partial"] and not summary["removed_files"]
        ((staged, restored),) = summary["restorations"].items()
        assert not Path(staged).exists() and restored == str(source.resolve())
        assert source.read_bytes() == b"replacement"
        retry = runner.run(preview, env=env, check=True).json()
        assert retry["previously_restored_files"] == [restored]
        assert len(cluster.state.sent_media) == 1


@pytest.mark.parametrize("redirected", [False, True])
def test_replaced_parent_keeps_checked_restore_out_of_independent_legacy_cleanup(
    runner: TdlRunner, sandbox: Sandbox, redirected: bool
) -> None:
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(sandbox))) as db,
    ):
        preview, checked, saved, source = _interrupt_album(
            runner, env, "album", nested=True
        )
        source.write_bytes(b"replacement")
        staged = _stage_pending(db, source)
        original = source.parent.rename(sandbox.workdir / "original")
        if redirected:
            target = sandbox.workdir / "redirect"
            target.mkdir()
            source.parent.symlink_to(target, target_is_directory=True)
        else:
            source.parent.mkdir()
        legacy, _ = write_media_file(source.parent.parent / "later.bin", 4096, seed=55)
        old_stage, _ = _legacy_removal(runner, env, db, legacy)
        old_stage.write_bytes(b"independent")
        blocked = {str(staged): str(source)}
        restore = {str(old_stage): str(legacy.relative_to(sandbox.workdir))}
        plan = runner.run(preview, env=env, check=True)
        assert plan.json()["blocked_restorations"] == blocked
        assert plan.json()["restorations"] == restore
        saved.write_text(plan.stdout)
        result = runner.run(checked, env=env).assert_exit(5)
        assert "directory changed" in result.stderr
        receipt = result.json()
        assert receipt["partial"] and receipt["blocked_restorations"] == blocked
        assert (
            receipt["restorations"] == restore and legacy.read_bytes() == b"independent"
        )
        assert not source.exists() and staged.read_bytes() == b"replacement"
        source.parent.rename(sandbox.workdir / "later")
        original.rename(source.parent)
        runner.run(checked, env=env).assert_exit(1)
        saved.write_text(runner.run(preview, env=env, check=True).stdout)
        runner.run(checked, env=env, check=True)
        assert source.read_bytes() == b"replacement" and not staged.exists()
        assert len(cluster.state.sent_media) == 2


@pytest.mark.parametrize("linked", [False, True])
def test_checked_cleanup_restores_only_the_reviewed_replacement(
    runner: TdlRunner, sandbox: Sandbox, linked: bool
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        preview, checked, saved, source = _interrupt_album(runner, env, "album")
        source.write_bytes(b"replacement")
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            staged = _stage_pending(db, source)
        # A vacant name in a different directory cannot receive the replacement.
        original = source.parent.rename(sandbox.workdir / "original")
        source.parent.mkdir()
        runner.run(preview, env=env).assert_exit(5)
        assert staged.read_bytes() == b"replacement" and not source.exists()
        source.parent.rmdir()
        original.rename(source.parent)
        retry = runner.run(preview, env=env, check=True)
        assert retry.json()["restorations"] == {str(staged): str(source.resolve())}
        assert not retry.json()["would_remove_files"] and not source.exists()
        saved.write_text(retry.stdout)
        stat = staged.stat()
        staged.write_bytes(b"REPLACEMENT")
        os.utime(staged, ns=(stat.st_atime_ns, stat.st_mtime_ns))
        runner.run(checked, env=env).assert_exit(1)
        saved.write_text(runner.run(preview, env=env, check=True).stdout)
        source.write_bytes(b"keep")
        changed = runner.run(checked, env=env).assert_exit(1)
        assert json.loads(changed.stderr.splitlines()[-1])["code"] == "plan_changed"
        assert source.read_bytes() == b"keep" and staged.read_bytes() == b"REPLACEMENT"
        source.rename(source.with_suffix(".saved"))
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            done = _interrupt_restore_ack(runner, env, db, checked)
        assert done["partial"]
        assert done["restorations"] == retry.json()["restorations"]
        assert not done["removed_files"] and not done["uploaded"]
        assert not staged.exists() and source.read_bytes() == b"REPLACEMENT"
        # The same file number under a replacement parent cannot acknowledge the restore.
        original = source.parent.rename(sandbox.workdir / "moved")
        source.parent.mkdir()
        os.link(original / source.name, source)
        runner.run(preview, env=env).assert_exit(5)
        source.unlink()
        source.parent.rmdir()
        original.rename(source.parent)
        moved = source.rename(source.with_suffix(".moved"))
        blocked = runner.run(preview, env=env).assert_exit(5)
        assert "manual recovery" in blocked.stderr
        moved.rename(source)
        if linked:
            # Identical bytes in an unrelated file do not prove a hard link.
            staged.write_bytes(source.read_bytes())
            runner.run(preview, env=env).assert_exit(5)
            assert staged.read_bytes() == source.read_bytes() == b"REPLACEMENT"
            staged.unlink()
            # A stop between the fallback link and unlink leaves both names.
            os.link(source, staged)
        again = runner.run(preview, env=env, check=True)
        assert again.json()["previously_restored_files"] == [str(source.resolve())]
        assert not again.json()["would_remove_files"] and staged.exists() == linked
        saved.write_text(again.stdout)
        receipt = runner.run(checked, env=env, check=True).json()
        assert receipt["previously_restored_files"] == [str(source.resolve())]
        assert not receipt["removed_files"] and "unconfirmed_removals" not in receipt
        assert not staged.exists() and source.read_bytes() == b"REPLACEMENT"
        assert len(cluster.state.sent_media) == 1


@pytest.mark.parametrize("state", ["source", "quarantine", "replacement"])
def test_checked_cleanup_recovery_is_scoped_and_never_resends(
    runner: TdlRunner, sandbox: Sandbox, state: str
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        preview, checked, saved, second = _interrupt_album(runner, env, "album")
        _, other, _, preserved = _interrupt_album(runner, env, "other")
        assert len(cluster.state.sent_media) == 2
        with closing(sqlite3.connect(tdln_db(sandbox))) as conn:
            input_dir = second.parent
            if state == "quarantine":
                second = _stage_pending(conn, second)
                assert second.parent == tdln_db(sandbox).resolve().parent
                (input_dir / second.name).write_bytes(b"keep")

            cluster.clear_audit()
            runner.run(checked, env=env).assert_exit(1)
            retry = runner.run(preview, env=env, check=True)
            assert retry.json()["dry_run_count"] == 0
            assert retry.json()["would_remove_files"] == [str(second.resolve())]
            assert retry.json()["cleanup_sources"] == {
                str(second.resolve()): str(Path("album") / "b.bin")
            }
            assert retry.json()["previously_removed_files"] == [
                str(Path("album") / "a.bin")
            ]
            assert "unconfirmed_removals" not in retry.json()
            assert retry.json()["cleanup_id"] and second.exists()
            saved.write_text(retry.stdout)
            # A pending member must not block a fresh file or become part of
            # its delivery key. Another chat can still receive both files.
            ordinary, _ = write_media_file(sandbox.workdir / "plain.bin", 4096, seed=33)
            before = list(conn.execute(_CHECKED_JOURNALS))
            pair = [
                "up",
                "-p",
                str(preserved),
                "-p",
                str(ordinary),
                "--group",
                "--json",
            ]
            same = [*pair, "-c", "me", "--topic", "1"]
            fresh = runner.run([*same, "--dry-run", "--plan"], env=env, check=True)
            assert fresh.json()["skipped_items"][0]["source_path"] == str(preserved)
            sent = runner.run(same, env=env, check=True).json()
            assert sent["skipped_idempotent"] == 1
            assert [item["source_path"] for item in sent["uploaded"]] == [str(ordinary)]
            assert (
                runner.run(pair, env=env, check=True).json()["skipped_idempotent"] == 2
            )
            target = [*pair, "-c", "testchannel"]
            sent = runner.run(target, env=env, check=True).json()
            assert len(sent["uploaded"]) == 2
            assert (
                runner.run(target, env=env, check=True).json()["skipped_idempotent"]
                == 2
            )
            assert list(conn.execute(_CHECKED_JOURNALS)) == before
            assert second.exists() and preserved.exists()
            cluster.clear_audit()
            other[other.index("--expect-plan") + 1] = str(saved)
            runner.run(other, env=env).assert_exit(1)
            assert preserved.exists() and second.exists()

            def assert_no_resend() -> None:
                assert len(cluster.state.sent_media) == 4
                assert not any(
                    rpc.startswith(("upload.", "messages.send", "messages.upload"))
                    for rpc in cluster.state.rpc_names
                )

            if state == "replacement":
                second.write_bytes(b"replacement")
                runner.run(checked, env=env).assert_exit(1)
                assert second.read_bytes() == b"replacement" and preserved.exists()
                assert_no_resend()
                return
            done = runner.run(checked, env=env, check=True).json()
            assert done["removed_files"] == retry.json()["would_remove_files"]
            assert done["cleanup_sources"] == retry.json()["cleanup_sources"]
            assert (
                done["previously_removed_files"]
                == retry.json()["previously_removed_files"]
            )
            assert "unconfirmed_removals" not in done
            assert not done["uploaded"] and not second.exists() and preserved.exists()
            if state == "quarantine":
                assert (input_dir / second.name).read_bytes() == b"keep"
            # A retired cleanup plan cannot fall through to upload discovery,
            # even for an empty directory or when a new file has appeared.
            fresh = input_dir / "fresh.bin"
            for add_file in (False, True):
                if add_file:
                    write_media_file(fresh, 4096, seed=77)
                stale = runner.run(checked, env=env).assert_exit(1)
                error = json.loads(stale.stderr.splitlines()[-1])
                assert error["code"] == "plan_changed" and error["phase"] == "preflight"
                assert error["changes"][0]["field"] == "cleanup_id"
            assert fresh.exists()
            assert_no_resend()
            remaining = [
                Path(json.loads(raw)["source"]).parent
                for (raw,) in conn.execute(_CHECKED_JOURNALS)
            ]
            assert remaining == [preserved.parent.resolve()] * 2


def test_pending_cleanup_respects_caption_and_photo_mode(runner: TdlRunner) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        root = runner.sandbox.workdir
        image = root / "album/c.jpg"
        image.parent.mkdir()
        image.write_bytes(make_minimal_jpeg(42))
        preview, checked, saved, held = _interrupt_album(runner, env, "album")
        args = ["up", "-p", "album/c.jpg", "--json"]
        for flags, caption, kind in (
            (["--caption", "new caption"], "new caption", "document"),
            (["--photo"], "", "photo"),
        ):
            changed = [*args, *flags]
            plan = runner.run([*changed, "--dry-run", "--plan"], env=env, check=True)
            assert plan.json()["dry_run_count"] == 1
            saved.write_text(plan.stdout)
            runner.run([*changed, "--expect-plan", str(saved)], env=env, check=True)
            sent = cluster.state.sent_media[-1]
            assert sent["caption"] == caption and sent["media_kind"] == kind
            assert (
                runner.run(changed, env=env, check=True).json()["skipped_idempotent"]
                == 1
            )
        assert runner.run(args, env=env, check=True).json()["skipped_idempotent"] == 1
        assert image.exists() and held.exists() and len(cluster.state.sent_media) == 3
        saved.write_text(runner.run(preview, env=env, check=True).stdout)
        runner.run(checked, env=env, check=True)
        assert (
            not image.exists()
            and not held.exists()
            and len(cluster.state.sent_media) == 3
        )


@pytest.mark.parametrize("pending_size", [None, 2, 1])
def test_pending_cleanup_cannot_hide_an_album_restart(
    runner: TdlRunner, sandbox: Sandbox, pending_size: int | None
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        new, _ = write_media_file(held.with_name("c.bin"), 4096, seed=45)
        if pending_size == 1:
            # Filtering the held member shifts the last file into the first ten.
            for i in range(9):
                write_media_file(held.with_name(f"d{i}.bin"), 4096, seed=i)
        args = ["up", "-p", "album", "--group", "--json"]
        preview = [*args, "--dry-run", "--plan"]
        saved = sandbox.workdir / "retry.json"
        saved.write_text(runner.run(preview, env=env, check=True).stdout)
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            if pending_size:
                db.execute(
                    "CREATE TRIGGER stop BEFORE UPDATE ON app_metadata "
                    "WHEN NEW.key GLOB 'upload_idem:*' "
                    "AND json_extract(NEW.value_json, '$.completed') = 1 "
                    f"AND json_array_length(NEW.value_json, '$.sent_message_ids') = {pending_size} "
                    "BEGIN SELECT RAISE(ABORT, 'confirmation lost'); END"
                )
            runner.run([*args, "--restart"], env=env).assert_exit(
                5 if pending_size else 0
            )
            db.execute("DROP TRIGGER IF EXISTS stop")
        if pending_size == 1:
            new.write_bytes(b"first album changed")
        sent = len(cluster.state.sent_media)
        assert sent == (3 if pending_size == 1 else 2)
        cluster.clear_audit()
        runner.run([*args, "--expect-plan", str(saved)], env=env).assert_exit(
            4 if pending_size else 1
        )
        ungrouped = [arg for arg in args if arg != "--group"]
        for retry in (args, preview, ungrouped, [*ungrouped, "--dry-run", "--plan"]):
            result = runner.run(retry, env=env)
            if pending_size:
                assert "--restart" in result.assert_exit(4).stderr
            else:
                assert result.assert_ok().json()["skipped_idempotent"] == 2
        assert held.exists() and new.exists() and len(cluster.state.sent_media) == sent
        if not pending_size:
            # Use a separate invocation so this is an upload, not a cleanup-only plan.
            remove = [*args, "--rm", "-c", "me"]
            for flags in (["--dry-run"], ["--dry-run", "--plan"]):
                listing = runner.run([*remove, *flags], env=env, check=True).json()
                assert listing["would_remove_files"] == ["album/c.bin"]
            done = runner.run(remove, env=env, check=True).json()
            assert done["removed_files"] == ["album/c.bin"]
            assert held.exists() and not new.exists() and not done["uploaded"]
        assert not any(rpc.startswith("upload.") for rpc in cluster.state.rpc_names)


def test_confirmed_hard_link_album_leaves_fresh_files_eligible(
    runner: TdlRunner,
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        source, _ = write_media_file(held.with_name("c0.bin"), 4096, seed=46)
        for i in range(1, 10):
            os.link(source, held.with_name(f"c{i}.bin"))
        args = ["up", "-p", "album", "--group", "--json"]
        runner.run(args, env=env, check=True)
        write_media_file(held.with_name("d.bin"), 4096, seed=47)
        preview = runner.run([*args, "--dry-run", "--plan"], env=env, check=True).json()
        assert [i["source_path"] for i in preview["dry_run_items"]] == ["album/d.bin"]
        result = runner.run(args, env=env, check=True).json()
        assert [i["source_path"] for i in result["uploaded"]] == ["album/d.bin"]
        assert result["skipped_idempotent"] == 11 and len(cluster.state.sent_media) == 3


@pytest.mark.parametrize("legacy, copies", [(False, 1), (True, 1), (True, 9)])
def test_other_destination_cannot_block_a_retry_with_hard_links(
    runner: TdlRunner, legacy: bool, copies: int
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        other = ["up", "--group", "-c", "testchannel", "--json"]
        for i in range(4):
            source, _ = write_media_file(held.with_name(f"f{i}.bin"), 4096, seed=46 + i)
            other.extend(["-p", str(source)])
            for j in range(copies):
                os.link(source, held.with_name(f"z{i}-{j}.bin"))
        runner.run(other, env=env, check=True)
        if legacy:
            with closing(sqlite3.connect(tdln_db(runner.sandbox))) as db:
                db.execute(
                    "UPDATE app_metadata SET value_json = "
                    "json_remove(value_json, '$.album_scope', '$.member_ids') "
                    "WHERE key GLOB 'upload_idem:*'"
                )
                db.commit()
        args = ["up", "-p", "album", "--group", "--json"]
        preview = runner.run([*args, "--dry-run", "--plan"], env=env, check=True)
        count = 4 * (1 + copies)
        assert preview.json()["dry_run_count"] == count
        result = runner.run(args, env=env, check=True).json()
        assert len(result["uploaded"]) == count and result["skipped_idempotent"] == 1
        assert runner.run(other, env=env, check=True).json()["skipped_idempotent"] == 4
        assert len(cluster.state.sent_media) == 2 + (count + 9) // 10 and held.exists()


@pytest.mark.parametrize("restart", [False, True])
def test_added_file_does_not_resend_a_confirmed_album_during_cleanup(
    runner: TdlRunner, restart: bool
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        for name in ("c.bin", "e.bin"):
            write_media_file(held.with_name(name), 4096, seed=49)
        args = ["up", "-p", "album", "--group", "--json"]
        runner.run([*args, "--restart"] if restart else args, env=env, check=True)
        assert len(cluster.state.sent_media) == 2
        remove = [*args, "--rm", "-c", "me"]
        alias = held.with_name("z.bin")
        os.link(held.with_name("c.bin"), alias)
        conflict = runner.run(remove, env=env).assert_exit(2)
        assert "ambiguous" in conflict.stderr and len(cluster.state.sent_media) == 2
        assert alias.samefile(held.with_name("c.bin"))
        alias.unlink()
        added, _ = write_media_file(held.with_name("d.bin"), 4096, seed=50)
        inventory = runner.run([*remove, "--dry-run"], env=env, check=True).json()
        assert [i["source_path"] for i in inventory["dry_run_items"]] == ["album/d.bin"]
        result = runner.run(remove, env=env, check=True).json()
        assert [i["source_path"] for i in result["uploaded"]] == ["album/d.bin"]
        assert result["skipped_idempotent"] == 3
        assert result["removed_files"] == inventory["would_remove_files"]
        assert not added.exists() and list(held.parent.iterdir()) == [held]
        assert len(cluster.state.sent_media) == 3


def test_earlier_album_sharing_a_held_member_cannot_be_resent(
    runner: TdlRunner,
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        confirmed, _ = write_media_file(held.with_name("c.bin"), 4096, seed=51)
        args = ["up", "-p", "album", "--group", "--json"]
        runner.run([*args, "--restart"], env=env, check=True)
        # A second receipt now accounts for the entire first ten, including b.
        batch = ["up", "-p", "album/b.bin", "--group", "--restart"]
        for i in range(9):
            name = f"bb{i}.bin"
            write_media_file(held.with_name(name), 4096, seed=i)
            batch.extend(["-p", f"album/{name}"])
        runner.run(batch, env=env, check=True)
        added, _ = write_media_file(held.with_name("d.bin"), 4096, seed=52)
        for flags in (["--dry-run", "--plan"], []):
            result = runner.run([*args, "--rm", "-c", "me", *flags], env=env)
            assert "ambiguous" in result.assert_exit(2).stderr
        assert len(cluster.state.sent_media) == 3
        assert confirmed.exists() and added.exists() and held.exists()


@pytest.mark.parametrize("group_first", [True, False])
def test_retry_recognizes_filtered_deliveries_when_grouping_changes(
    runner: TdlRunner, group_first: bool
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        for i in range(11):
            write_media_file(held.with_name(f"c{i:02}.bin"), 4096, seed=i)
        args = ["up", "-p", "album", "--json"]
        grouped = [*args, "--group"]
        first, second = (grouped, args) if group_first else (args, grouped)
        sent = runner.run(first, env=env, check=True).json()
        assert len(sent["uploaded"]) == 11
        retry = runner.run(second, env=env, check=True).json()
        assert retry["skipped_idempotent"] == 12 and not retry["uploaded"]
        assert held.exists() and len(cluster.state.sent_media) == (
            3 if group_first else 12
        )


@pytest.mark.parametrize("size, single", [(3, 1), (10, 9)])
def test_individual_restart_does_not_split_a_confirmed_album(
    runner: TdlRunner, size: int, single: int
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        for i in range(size):
            write_media_file(held.with_name(f"c{i}.bin"), 4096, seed=i)
        args = ["up", "-p", "album", "--json"]
        grouped = [*args, "--group"]
        runner.run(grouped, env=env, check=True)
        runner.run(
            ["up", "-p", f"album/c{single}.bin", "--restart"], env=env, check=True
        )
        for retry in (grouped, args):
            result = runner.run(retry, env=env, check=True).json()
            assert result["skipped_idempotent"] == size + 1 and not result["uploaded"]
        assert len(cluster.state.sent_media) == 3


def test_removal_cannot_split_overlapping_confirmed_albums(runner: TdlRunner) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        for i in range(10):
            write_media_file(held.with_name(f"c{i:02}.bin"), 4096, seed=i)
        args = ["up", "-p", "album", "--group", "--json"]
        runner.run(args, env=env, check=True)
        write_media_file(held.with_name("c10.bin"), 4096, seed=10)
        remove = [*args, "--rm", "-c", "me"]
        saved = runner.sandbox.workdir / "remove.json"
        saved.write_text(
            runner.run([*remove, "--dry-run", "--plan"], env=env, check=True).stdout
        )
        # Removing c09 would hide the only receipt that also covers c10.
        pair = ["up", "-p", "album/c09.bin", "-p", "album/c10.bin"]
        runner.run([*pair, "--group", "--restart"], env=env, check=True)
        stale = runner.run(
            [*remove, "--expect-plan", str(saved), "--json-errors"], env=env
        )
        error = json.loads(stale.assert_exit(1).stderr.splitlines()[-1])
        assert error["code"] == "plan_changed" and error["phase"] == "preflight"
        assert error["changes"][0]["reason"] == "overlapping_album_receipts"
        for flags in (["--dry-run", "--plan"], ["--dry-run"], []):
            result = runner.run([*remove, *flags], env=env)
            assert "overlapping" in result.assert_exit(2).stderr
        assert runner.run(args, env=env, check=True).json()["skipped_idempotent"] == 12
        assert len(cluster.state.sent_media) == 3
        # The complete original layout covers all eleven eligible files.
        runner.run([*args, "--restart"], env=env, check=True)
        preview = runner.run(
            [*remove, "--dry-run", "--plan"], env=env, check=True
        ).json()
        done = runner.run(remove, env=env, check=True).json()
        assert done["removed_files"] == preview["would_remove_files"]
        assert len(set(done["removed_files"])) == 11 and held.exists()
        assert runner.run(args, env=env, check=True).json()["skipped_idempotent"] == 1
        assert len(cluster.state.sent_media) == 5


@pytest.mark.parametrize("singleton", [False, True])
def test_regrouped_retry_waits_for_an_album_restart(
    runner: TdlRunner, singleton: bool
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        for i in range(10 if singleton else 1):
            write_media_file(held.with_name(f"c{i}.bin"), 4096, seed=i)
        args = ["up", "-p", "album", "--group", "--json"]
        # The trailing singleton joins the album only after filtering the held file.
        target = ["up", "-p", "album/c9.bin", "--json"] if singleton else args
        rpc = "upload.saveFilePart" if singleton else "messages.uploadMedia"
        cluster.clear_audit()
        cluster.faults.inject_stall(rpc, stall_seconds=1, times=1)
        restart = runner.spawn([*target, "--restart"], env=env)
        assert wait_for_cluster_rpc(cluster, rpc)
        retry = runner.run(args, env=env)
        runner.collect(restart).assert_ok()
        assert retry.assert_ok().json()["skipped_idempotent"] == 2
        assert len(cluster.state.sent_media) == (3 if singleton else 2)


@pytest.mark.parametrize(
    "first, last, group, include_held",
    [
        (1, 1, False, False),
        (9, 1, False, False),
        (9, 2, False, False),
        (9, 1, True, False),
        (9, 2, True, False),
        (10, 1, True, False),
        (10, 2, True, False),
        (10, 1, True, True),
        (19, 2, True, False),
    ],
)
def test_pending_batch_does_not_block_an_earlier_independent_upload(
    runner: TdlRunner, first: int, last: int, group: bool, include_held: bool
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _interrupt_album(runner, env, "album")
        paths = [f"album/c{i:02}.bin" for i in range(first + last)]
        if include_held:
            paths[:first] = [f"album/a{i:02}.bin" for i in range(first)]
        for i, path in enumerate(paths):
            write_media_file(runner.sandbox.workdir / path, 4096, seed=i)
        flags = ["--group"] if group else []
        pending = ["up", "--group"] if last > 1 else ["up", *flags]
        if include_held:
            pending.extend(["--restart", "-p", "album/b.bin"])
        for path in paths[first:]:
            pending.extend(["-p", path])
        with closing(sqlite3.connect(tdln_db(runner.sandbox))) as db:
            db.execute(
                "CREATE TRIGGER stop BEFORE UPDATE ON app_metadata "
                "WHEN NEW.key GLOB 'upload_idem:*' AND json_extract(NEW.value_json, '$.completed') = 1 "
                "BEGIN SELECT RAISE(ABORT, 'confirmation lost'); END"
            )
            runner.run(pending, env=env).assert_exit(5)
            db.execute("DROP TRIGGER stop")
            if first == 19 or (first == 9 and not group):
                # A legacy receipt cannot tell us whether this was the first send.
                db.execute(
                    "UPDATE app_metadata SET value_json = json_remove(value_json, '$.standalone') "
                    "WHERE key GLOB 'upload_idem:*' AND json_extract(value_json, '$.completed') = 0"
                )
                db.commit()
        args = ["up", "-p", "album", "--json", *flags]
        runner.run([*args, "--dry-run", "--plan"], env=env).assert_exit(4)
        assert len(cluster.state.sent_media) == 2
        result = runner.run(args, env=env).assert_exit(4)
        summary = result.json()
        assert summary["partial"]
        assert [f["source_path"] for f in summary["uploaded"]] == paths[:first]
        if first == 19:
            # The held file took one slot in the first album. The second
            # complete album must stay together before the pending pair.
            sizes = [len(f["sent_message_ids"]) for f in summary["uploaded"]]
            assert sizes == [9] * 9 + [10] * 10
        sent = 2 + ((first + 9) // 10 if group else first)
        assert "--restart" in result.stderr and len(cluster.state.sent_media) == sent
        runner.run(args, env=env).assert_exit(4)
        assert len(cluster.state.sent_media) == sent
        if group and not include_held and first == 10:
            # Restart shifts the boundary. The new album must not hide the pending one.
            runner.run([*args, "--restart"], env=env, check=True)
            runner.run([*args, "--rm", "-c", "me"], env=env).assert_exit(4)
            assert len(cluster.state.sent_media) == 5
            assert all((runner.sandbox.workdir / path).exists() for path in paths)


def test_identity_free_album_limits_retries_before_an_uncertain_pair(
    runner: TdlRunner,
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        for i in range(11):
            write_media_file(held.with_name(f"c{i:02}.bin"), 4096, seed=102 + i)
        args = ["up", "-p", "album", "--json"]
        sent = runner.run([*args, "--group", "--restart"], env=env, check=True).json()[
            "uploaded"
        ]
        # The first album has a v0.1.x confirmation. The final pair lost its acknowledgement.
        album = {"completed": True, "sent_message_ids": sent[0]["sent_message_ids"]}
        assert len(album["sent_message_ids"]) == 10
        rows = " WHERE key GLOB 'upload_idem:*' AND json_extract(value_json, '$.sent_message_ids[0]') = ?"
        with closing(sqlite3.connect(tdln_db(runner.sandbox))) as db:
            db.execute(
                "UPDATE app_metadata SET value_json = ?" + rows,
                (json.dumps(album), album["sent_message_ids"][0]),
            )
            db.execute(
                "UPDATE app_metadata SET value_json = json_set(value_json, '$.completed', json('false'), '$.sent_message_ids', json('[]'))"
                + rows,
                (sent[-1]["sent_message_ids"][0],),
            )
            db.commit()
        held.with_name("c08.bin").write_bytes(b"edited")
        runner.run(args, env=env).assert_exit(4)
        assert len(cluster.state.sent_media) == 3


@pytest.mark.parametrize("recorded", ["none", "held", "spanning"])
@pytest.mark.parametrize("group", [False, True])
def test_held_document_separates_photos_before_a_legacy_pending_send(
    runner: TdlRunner, recorded: str, group: bool
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        for i, name in enumerate(["aa.jpg", "ab.jpg", "c.jpg"]):
            held.with_name(name).write_bytes(make_minimal_jpeg(i + 1))
        args = ["up", "--photo", "--json", "-p"]
        runner.run([*args, "album/c.jpg"], env=env, check=True)
        with closing(sqlite3.connect(tdln_db(runner.sandbox))) as db:
            # A pending single written before the standalone flag.
            db.execute(
                "UPDATE app_metadata SET value_json = json_set(value_json, "
                "'$.completed', json('false'), '$.sent_message_ids', json('[]')) "
                "WHERE key GLOB 'upload_idem:*' AND json_array_length(value_json, '$.sent_message_ids') = 1"
            )
            db.commit()
        if recorded == "held":
            runner.run(["up", "--restart", "-p", "album/b.bin"], env=env, check=True)
        if recorded == "spanning":
            # This confirmed album sorts first but ends after the pending photo.
            for i, name in enumerate(["a0.jpg", "z.jpg"]):
                held.with_name(name).write_bytes(make_minimal_jpeg(i + 4))
            held.with_name("y.bin").write_bytes(b"later document")
            runner.run(
                [*args, "album/a0.jpg", "-p", "album/z.jpg", "--group"],
                env=env,
                check=True,
            )
        before = len(cluster.state.sent_media)
        retry = [*args, "album"]
        if group:
            retry.append("--group")
        result = runner.run(retry, env=env).assert_exit(4)
        assert [item["source_path"] for item in result.json()["uploaded"]] == [
            "album/aa.jpg",
            "album/ab.jpg",
        ]
        runner.run(retry, env=env).assert_exit(4)
        assert len(cluster.state.sent_media) == before + (1 if group else 2)


@pytest.mark.skipif(os.name != "posix", reason="requires SIGSTOP and SIGCONT")
@pytest.mark.parametrize("earlier", [0, 1, 9])
def test_ungrouped_retry_waits_for_a_provisional_receipt(
    runner: TdlRunner, earlier: int
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        write_media_file(held.with_name("c.bin"), 4096, seed=44)
        args = ["up", "-p", "album", "--json"]
        cluster.clear_audit()
        cluster.faults.inject_stall("messages.sendMedia", stall_seconds=1, times=1)
        first = runner.spawn(args, env=env)
        assert wait_for_cluster_rpc(cluster, "messages.sendMedia")
        # Hold the last single through regrouping. A retry can deliver earlier
        # files but must wait for the sender before deciding about c.bin.
        first.send_signal(signal.SIGSTOP)
        try:
            cluster.clear_audit()
            paths = [f"album/aa{i}.bin" for i in range(earlier)]
            for i, path in enumerate(paths):
                write_media_file(runner.sandbox.workdir / path, 4096, seed=i)
            retry = runner.spawn(args, env=env)
            if earlier:
                assert wait_for_cluster_rpc(cluster, "messages.sendMedia")
        finally:
            first.send_signal(signal.SIGCONT)
        runner.collect(first).assert_ok()
        summary = runner.collect(retry).assert_ok().json()
        assert [i["source_path"] for i in summary["uploaded"]] == paths
        assert summary["skipped_idempotent"] == 2
        assert len(cluster.state.sent_media) == 2 + earlier


def test_ungrouped_retry_can_send_after_a_provisional_receipt_is_rolled_back(
    runner: TdlRunner,
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        write_media_file(held.with_name("c.bin"), 4096, seed=43)
        args = ["up", "-p", "album", "--json"]
        cluster.clear_audit()
        cluster.faults.inject_flood_wait("messages.sendMedia", seconds=2, times=1)
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="messages.sendMedia",
                error_code=403,
                error_message="CHAT_WRITE_FORBIDDEN",
            )
        )
        first = runner.spawn(args, env=env)
        assert wait_for_cluster_rpc(cluster, "messages.sendMedia")
        retry = runner.run(args, env=env)
        assert "CHAT_WRITE_FORBIDDEN" in runner.collect(first).assert_exit(5).stderr
        summary = retry.assert_ok().json()
        assert [i["source_path"] for i in summary["uploaded"]] == ["album/c.bin"]
        assert summary["skipped_idempotent"] == 1 and len(cluster.state.sent_media) == 2


def test_album_reads_cleanup_left_by_a_concurrent_upload(runner: TdlRunner) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        root = runner.sandbox.workdir
        for i, name in enumerate(("a.bin", "b.bin", "c.bin")):
            write_media_file(root / name, 4096, seed=i)
        args = ["up", "-p", "b.bin", "--group", "--json"]
        initial = [*args, "-p", "a.bin", "--rm"]
        saved = root / "plan.json"
        saved.write_text(
            runner.run([*initial, "--dry-run", "--plan"], env=env, check=True).stdout
        )
        cluster.faults.inject_stall("messages.uploadMedia", stall_seconds=1, times=1)
        first = runner.spawn([*initial, "--expect-plan", str(saved)], env=env)
        assert wait_for_cluster_rpc(cluster, "messages.uploadMedia")
        # Losing the first file interrupts cleanup after the album is delivered.
        (root / "a.bin").unlink()
        retry = runner.run([*args, "-p", "c.bin"], env=env, check=True).json()
        runner.collect(first).assert_exit(1)
        assert [item["source_path"] for item in retry["uploaded"]] == ["c.bin"]
        assert retry["skipped_idempotent"] == 1 and (root / "b.bin").exists()


@pytest.mark.parametrize("record", ["current", "legacy", "metadata"])
@pytest.mark.parametrize("group", [False, True])
def test_changed_album_does_not_resend_unchanged_siblings_on_retry(
    runner: TdlRunner, group: bool, record: str
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        sibling, _ = write_media_file(held.with_name("c.bin"), 4096, seed=45)
        changed, _ = write_media_file(held.with_name("d.bin"), 4096, seed=46)
        if record == "metadata" and group:
            sibling.with_suffix(".thumb").write_bytes(make_minimal_jpeg(42))
        args = ["up", "-p", "album", "--json"]
        runner.run([*args, "--group", "--restart"], env=env, check=True)
        if record != "current":
            with closing(sqlite3.connect(tdln_db(runner.sandbox))) as db:
                key, raw = db.execute(
                    "SELECT key, value_json FROM app_metadata WHERE key GLOB 'upload_idem:*' "
                    "AND json_array_length(value_json, '$.source_identities') = 3"
                ).fetchone()
                previous = json.loads(raw)
                del previous["album_scope"], previous["member_ids"]
                if record == "metadata":
                    del previous["thumb_digests"]
                    for identity in previous["source_identities"]:
                        del identity["sha256"]
                db.execute(
                    "UPDATE app_metadata SET value_json=? WHERE key=?",
                    (json.dumps(previous), key),
                )
                db.commit()
        else:
            changed = changed.rename(held.with_name("e.bin"))
        changed.write_bytes(b"replacement")
        if group:
            args.append("--group")
        for flags in (["--dry-run", "--plan"], ["--rm"]):
            result = runner.run([*args, *flags], env=env)
            assert "ambiguous" in result.assert_exit(2).stderr
        assert len(cluster.state.sent_media) == 2
        assert held.exists() and sibling.exists() and changed.exists()
        sibling.unlink()
        retry = runner.run(args, env=env, check=True).json()
        assert [i["source_path"] for i in retry["uploaded"]] == [
            f"album/{changed.name}"
        ]


@pytest.mark.parametrize("filtered", [False, True])
def test_changed_album_cannot_resend_a_confirmed_member(
    runner: TdlRunner, filtered: bool
) -> None:
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, "album")
        other, _ = write_media_file(held.with_name("c.bin"), 4096, seed=45)
        args = ["up", "-p", "album", "--group", "--json"]
        if filtered:
            write_media_file(held.with_name("d.bin"), 4096, seed=47)
            runner.run(args, env=env, check=True)
            runner.run(["up", "-p", "album/d.bin", "--restart"], env=env, check=True)
        else:
            runner.run([*args, "--restart"], env=env, check=True)
        sent = len(cluster.state.sent_media)
        # Hold the first batch after grouping, before the confirmed album's turn.
        for i in range(10):
            write_media_file(held.with_name(f"aa{i}.bin"), 4096, seed=i)
        cluster.clear_audit()
        cluster.faults.inject_stall("messages.uploadMedia", stall_seconds=1, times=1)
        retry = runner.spawn(args, env=env)
        assert wait_for_cluster_rpc(cluster, "messages.uploadMedia")
        stat = other.stat()
        write_media_file(other, stat.st_size, seed=46)
        os.utime(other, ns=(stat.st_atime_ns, stat.st_mtime_ns))
        runner.collect(retry).assert_exit(6)
        assert (
            len(cluster.state.sent_media) == sent + 1
            and held.exists()
            and other.exists()
        )
        resumed = runner.run(args, env=env, check=True).json()
        assert [item["source_path"] for item in resumed["uploaded"]] == ["album/c.bin"]
        assert resumed["skipped_idempotent"] == (12 if filtered else 11)


@pytest.mark.parametrize("change", ["replace", "shared"])
def test_pending_delivery_tracks_the_uploaded_thumbnail(
    runner: TdlRunner, sandbox: Sandbox, change: str
) -> None:
    folder = sandbox.workdir / "album"
    folder.mkdir()
    thumb = folder / "b.thumb"
    thumb.write_bytes(bytes.fromhex("ffd8ffe00010ffd9"))
    args = ["up", "-p", str(folder), "--group", "--json"]
    with authenticated_cluster(runner) as (cluster, env):
        _, _, _, held = _interrupt_album(runner, env, folder.name)
        assert runner.run(args, env=env, check=True).json()["skipped_idempotent"] == 1
        if change == "replace":
            stat = thumb.stat()
            thumb.write_bytes(bytes.fromhex("ffd8ffe00011ffd9"))
            os.utime(thumb, ns=(stat.st_atime_ns, stat.st_mtime_ns))
            expected = held
        else:
            expected, _ = write_media_file(folder / "b.dat", 4096, seed=5)
            args.append("--rm")
            recovery = runner.run(
                [*args, "--dry-run", "--plan"], env=env, check=True
            ).json()
            assert recovery["cleanup_id"] and not recovery["dry_run_items"]
            assert str(expected) not in recovery["would_remove_files"]
        plan = runner.run([*args, "--dry-run"], env=env, check=True).json()
        assert [item["source_path"] for item in plan["dry_run_items"]] == [
            str(expected)
        ]
        sent = runner.run(args, env=env, check=True).json()
        assert [item["source_path"] for item in sent["uploaded"]] == [str(expected)]
        assert sent["removed_files"] == plan["would_remove_files"]
        assert held.exists() and thumb.exists()
        assert runner.run(args, env=env, check=True).json()["skipped_idempotent"] == 1
        assert len(cluster.state.sent_media) == 2


def test_checked_cleanup_requires_durable_verification_before_unlink(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    folder = sandbox.workdir / "batch"
    first, digest = write_media_file(folder / "a.bin", 4096, seed=31)
    second, _ = write_media_file(folder / "b.bin", 4096, seed=32)
    saved = sandbox.workdir / "plan.json"
    args = ["up", "-p", str(folder), "--group", "--rm", "--json"]
    preview = [*args, "--dry-run", "--plan"]
    checked = [*args, "--expect-plan", str(saved)]
    with authenticated_cluster(runner) as (cluster, env):
        saved.write_text(runner.run(preview, env=env, check=True).stdout)
        with closing(sqlite3.connect(tdln_db(sandbox))) as db:
            db.execute(
                "CREATE TRIGGER reject_marker BEFORE UPDATE ON app_metadata "
                "WHEN OLD.key GLOB 'upload_rm_recovery:checked:*' "
                "BEGIN SELECT RAISE(IGNORE); END"
            )
            stopped = runner.run(checked, env=env).assert_exit(5).json()
            assert stopped["partial"] and not stopped["removed_files"]
            db.execute("DROP TRIGGER reject_marker")
        first.write_bytes(b"unrelated replacement")
        second.unlink()
        retry = runner.run(preview, env=env, check=True)
        (staged,) = retry.json()["would_remove_files"]
        assert sha256_file(Path(staged)) == digest
        assert retry.json()["unconfirmed_removals"] == [str(second)]
        assert "previously_removed_files" not in retry.json()
        saved.write_text(retry.stdout)
        done = runner.run(checked, env=env, check=True).json()
        assert done["removed_files"] == [staged] and not Path(staged).exists()
        assert done["partial"] is True
        assert done["unconfirmed_removals"] == [str(second)]
        assert first.read_bytes() == b"unrelated replacement"
        assert len(cluster.state.sent_media) == 1


_REMOVALS = "SELECT value_json FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*'"


def _interrupt_ordinary_removal(runner, env, db, source, *, pending=None):
    db.execute(
        "CREATE TRIGGER interrupt BEFORE DELETE ON app_metadata "
        "WHEN OLD.key GLOB 'upload_rm_recovery:*' "
        "BEGIN SELECT RAISE(ABORT, 'interrupted cleanup'); END"
    )
    runner.run(["up", "-p", str(source), "--rm"], env=env).assert_exit(5)
    db.execute("DROP TRIGGER interrupt")
    ((raw,),) = db.execute(
        _REMOVALS + " AND json_extract(value_json, '$.source') = ?",
        (str((pending or source).resolve()),),
    )
    return raw, json.loads(raw)


@pytest.mark.parametrize("thumbnail", [False, True])
def test_ordinary_retry_cannot_send_contents_of_a_restored_entry(
    runner: TdlRunner, thumbnail: bool
) -> None:
    if not thumbnail and sys.platform not in {"linux", "darwin"}:
        pytest.skip("directory restoration requires atomic no-replace rename")
    root = runner.sandbox.workdir / "input"
    source, _ = write_media_file(root / "clip.bin", 4096, seed=41)
    entry = source.with_suffix(".thumb") if thumbnail else source
    if thumbnail:
        entry.write_bytes(make_minimal_jpeg(66))
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(runner.sandbox))) as db,
    ):
        _, journal = _interrupt_ordinary_removal(runner, env, db, source, pending=entry)
        staged = Path(journal["quarantine"])
        args = ["up", "--rm", "-p", str(source), "--json"]
        if thumbnail:
            entry.unlink(missing_ok=True)
            source.write_bytes(b"fresh")
            staged.write_bytes(make_minimal_jpeg(87))
            result = runner.run(args, env=env).assert_exit(2)
            assert "restored thumbnail" in result.stderr
            receipt = result.json()
            assert receipt["partial"]
            assert receipt["restorations"] == {str(staged): str(entry.resolve())}
            assert not receipt["uploaded"] and not receipt["removed_files"]
            assert entry.read_bytes() == make_minimal_jpeg(87)
            assert source.read_bytes() == b"fresh"
        else:
            staged.mkdir()
            (staged / "keep").write_bytes(b"replacement")
            (staged / "empty").touch()
            (staged / "link").symlink_to("keep")
            _, intent = _interrupt_ordinary_removal(runner, env, db, source)
            assert intent["restoring"]
            fresh, _ = write_media_file(root / "fresh.bin", 4096, seed=42)
            # Retrying the restored directory itself must preserve its exact spelling.
            args = ["up", "--rm", "-p", str(source), "-p", str(root), "--json"]
            result = runner.run(args, env=env, check=True).json()
            assert result["previously_restored_files"] == [str(source)]
            assert len(result["uploaded"]) == 1 and result["removed_files"] == [
                str(fresh)
            ]
            assert not fresh.exists() and (entry / "empty").is_file()
            assert (entry / "keep").read_bytes() == b"replacement"
            assert (entry / "link").is_symlink()
        assert len(cluster.state.sent_media) == (1 if thumbnail else 2)


def _legacy_removal(runner, env, db, source, *, pending=None):
    raw, journal = _interrupt_ordinary_removal(runner, env, db, source, pending=pending)
    journal.pop("source_parent")
    staged = Path(journal["source"]).with_name(Path(journal["quarantine"]).name)
    journal["quarantine"] = str(staged)
    db.execute(
        "UPDATE app_metadata SET value_json = ? WHERE value_json = ?",
        (json.dumps(journal), raw),
    )
    db.commit()
    return staged, journal


@pytest.mark.parametrize(
    "suffix,directory", [(".thumb", False), (".bin.thumb", False), (".bin.thumb", True)]
)
def test_legacy_cleanup_finds_an_implicit_thumbnail(
    runner: TdlRunner, suffix: str, directory: bool
) -> None:
    root = runner.sandbox.workdir / "input"
    source, _ = write_media_file(root / "clip.bin", 4096, seed=47)
    thumb = source.with_suffix(suffix)
    thumb.write_bytes(make_minimal_jpeg(66))
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(runner.sandbox))) as db,
    ):
        staged, _ = _legacy_removal(runner, env, db, source, pending=thumb)
        thumb.unlink(missing_ok=True)
        staged.write_bytes(make_minimal_jpeg(87))
        args = ["up", "-p", str(root if directory else source), "--rm", "--json"]
        if directory:
            for flag, ext in [("--include", "txt"), ("--exclude", "bin")]:
                runner.run(
                    [*args, flag, ext, "--dry-run", "--plan"], env=env
                ).assert_exit(2)
            args.extend(["--include", "bin"])
            preview = ["--dry-run", "--plan", "--json"]
            named = ["up", "-p", str(thumb), "--rm", "--include", "bin"]
            runner.run([*named, *preview], env=env).assert_exit(5)
            args.extend(["-p", str(thumb)])
        paths = {str(staged): str(thumb.resolve())}
        retry = runner.run(args, env=env).assert_exit(0 if directory else 5).json()
        assert retry["partial"] and retry["blocked_restorations"] == paths
        assert not retry["skipped_idempotent"] and not thumb.exists()
        if suffix == ".thumb":
            source.write_bytes(b"new document")
            filtered = ["up", "--rm", "--dry-run", "--plan", "--json", "-p", str(root)]
            runner.run([*filtered, "--include", "txt"], env=env).assert_exit(2)
            listed = runner.run([*filtered, "--include", "bin"], env=env, check=True)
            assert listed.json()["restorations"] == paths
            assert not listed.json()["dry_run_count"]
        preview = runner.run([*args, "--dry-run", "--plan"], env=env, check=True)
        assert not preview.json()["dry_run_count"]
        assert preview.json()["restorations"] == paths
        saved = runner.sandbox.workdir / "plan.json"
        saved.write_text(preview.stdout)
        done = runner.run(
            [*args, "--expect-plan", str(saved)], env=env, check=True
        ).json()
        assert done["restorations"] == paths and not done["uploaded"]
        assert thumb.read_bytes() == make_minimal_jpeg(87) and not staged.exists()
        assert len(cluster.state.sent_media) == 1


@pytest.mark.parametrize("local", [False, True])
def test_recovery_unlinks_only_the_verified_legacy_stage(
    runner: TdlRunner, local: bool
) -> None:
    root = runner.sandbox.workdir
    source, _ = write_media_file(root / "original/a.bin", 4096, seed=36)
    alias = root / "keep.bin"
    os.link(source, alias)
    expected = alias.read_bytes()
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(runner.sandbox))) as db,
    ):
        staged, _ = _legacy_removal(runner, env, db, source)
        if local:
            staged = staged.with_suffix(".stage") / staged.name
            staged.parent.mkdir(mode=0o700)
        os.link(alias, staged)
        source.write_bytes(b"new contents")
        other, _ = write_media_file(root / "other.bin", 4096, seed=37)
        runner.run(["up", "-p", str(other)], env=env, check=True)
        assert alias.read_bytes() == expected and source.read_bytes() == b"new contents"
        assert not staged.exists() and not db.execute(_REMOVALS).fetchone()
        assert len(cluster.state.sent_media) == 2


@pytest.mark.parametrize("replacement", [False, True])
def test_single_file_retry_reports_only_its_confirmed_legacy_removal(
    runner: TdlRunner, replacement: bool
) -> None:
    root = runner.sandbox.workdir
    source, _ = write_media_file(root / "original/a.bin", 4096, seed=36)
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(runner.sandbox))) as db,
    ):
        if replacement:
            # Reuse the recorded file number deterministically on every filesystem.
            held = root / "original-inode"
            os.link(source, held)
        staged, _ = _legacy_removal(runner, env, db, source)
        if replacement:
            held.rename(staged)
            staged.write_bytes(b"replacement")
        retry = ["up", "--rm", "--json", "-p", str(source)]
        for extra in [["--caption", "other"], ["-c", "testchannel"], ["--restart"]]:
            runner.run([*retry, *extra], env=env).assert_exit(5)
            assert not source.exists() and db.execute(_REMOVALS).fetchone()
        # A matching path and caption alone cannot establish delivery.
        ((key, raw),) = db.execute(
            "SELECT key, value_json FROM app_metadata WHERE key GLOB 'upload_idem:*'"
        )
        changed = json.loads(raw)
        changed["source_identities"][0]["sha256"] = [0] * 32
        update = "UPDATE app_metadata SET value_json=? WHERE key=?"
        db.execute(update, (json.dumps(changed), key))
        db.commit()
        runner.run(retry, env=env).assert_exit(5)
        assert not source.exists() and db.execute(_REMOVALS).fetchone()
        db.execute(update, (raw, key))
        db.commit()
        done = runner.run(retry, env=env, check=True).json()
        assert done["skipped_idempotent"] == 1
        assert not done["uploaded"] and not done["removed_files"]
        assert done["partial"] and not source.exists()
        if replacement:
            assert done["blocked_restorations"] == {str(staged): str(source)}
            assert staged.read_bytes() == b"replacement"
        else:
            assert done["unconfirmed_removals"] == [str(source)]
        assert "source_parent" not in json.loads(db.execute(_REMOVALS).fetchone()[0])
        assert len(cluster.state.sent_media) == 1


@pytest.mark.parametrize("directory", [False, True])
@pytest.mark.parametrize("group,live", [(False, False), (True, False), (True, True)])
def test_batch_retry_recovers_legacy_removals_without_sending_replacements(
    runner: TdlRunner, directory: bool, group: bool, live: bool
) -> None:
    root = runner.sandbox.workdir / "batch"
    first, _ = write_media_file(root / "nested/a.bin", 4096, seed=38)
    second, _ = write_media_file(root / "b.bin", 4096, seed=39)
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(runner.sandbox))) as db,
    ):
        args = ["up", "--json"]
        if group:
            args.append("--group")
        runner.run([*args, "-p", str(root)], env=env, check=True)
        sent = len(cluster.state.sent_media)
        # Recreate v0.2.4 journals for the confirmed files in discovery order.
        rows = db.execute(
            "SELECT value_json FROM app_metadata WHERE key GLOB 'upload_idem:*' ORDER BY rowid"
        )
        identities = [
            item for (raw,) in rows for item in json.loads(raw)["source_identities"]
        ]
        stages = {}
        for path, identity in zip(sorted([first, second]), identities, strict=True):
            stages[path] = path.with_name(f".tdln-rm-{uuid4().hex}.tmp")
            journal = {
                "source": str(path),
                "quarantine": str(stages[path]),
                "identity": identity,
            }
            db.execute(
                "INSERT INTO app_metadata VALUES (?, ?, 0)",
                (f"upload_rm_recovery:{uuid4()}", json.dumps(journal)),
            )
            if path == first or not live:
                path.unlink()
        db.commit()
        replacement = stages[first]
        replacement.write_bytes(b"replacement")
        fresh, _ = write_media_file(root / "new.bin", 4096, seed=40)
        paths = [root] if directory else [second, fresh, first]
        args.append("--rm")
        for path in paths:
            args.extend(["-p", str(path)])
        done = runner.run(args, env=env, check=True).json()
        if live:
            assert "unconfirmed_removals" not in done
        else:
            assert done["partial"] and done["unconfirmed_removals"] == [str(second)]
        assert done["partial"] and not first.exists()
        assert done["blocked_restorations"] == {str(replacement): str(first)}
        assert done["skipped_idempotent"] == 2 and len(done["uploaded"]) == 1
        assert done["removed_files"] == [str(fresh)] and not fresh.exists()
        if directory:
            filtered = [*args, "--include", "txt", "--dry-run", "--plan"]
            runner.run(filtered, env=env).assert_exit(2)
            assert not first.exists() and replacement.read_bytes() == b"replacement"
        preview = runner.run([*args, "--dry-run", "--plan"], env=env, check=True)
        assert preview.json()["dry_run_count"] == 0
        assert preview.json()["restorations"] == done["blocked_restorations"]
        plan = root.parent / "cleanup.json"
        plan.write_text(preview.stdout)
        checked = [*args, "--expect-plan", str(plan)]
        moved = first.parent.rename(root / "moved")
        first.parent.mkdir()
        replacement.write_bytes(b"replacement")
        runner.run(checked, env=env).assert_exit(1)
        assert len(db.execute(_REMOVALS).fetchall()) == (1 if live else 2)
        replacement.unlink()
        first.parent.rmdir()
        moved.rename(first.parent)
        result = runner.run(checked, env=env, check=True).json()
        assert result["restorations"] == done["blocked_restorations"]
        assert result.get("unconfirmed_removals") == done.get("unconfirmed_removals")
        assert first.read_bytes() == b"replacement" and not second.exists()
        assert not replacement.exists() and not db.execute(_REMOVALS).fetchone()
        assert len(cluster.state.sent_media) == sent + 1


@pytest.mark.parametrize(
    "blocker",
    ["reservation", "missing_parent", "file_parent", "redirected", "occupied"],
)
def test_uncertain_legacy_stage_does_not_block_an_independent_restore(
    runner: TdlRunner, blocker: str
) -> None:
    folder = runner.sandbox.workdir / "legacy"
    first, _ = write_media_file(folder / "old/a.bin", 4096, seed=58)
    last, _ = write_media_file(folder / "z.bin", 4096, seed=59)
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(runner.sandbox))) as db,
    ):
        uncertain, _ = _legacy_removal(runner, env, db, first)
        ready, _ = _legacy_removal(runner, env, db, last)
        ready.write_bytes(b"replacement")
        args = ["up", "--rm", "--json"]
        requested = first
        if blocker == "reservation":
            uncertain.touch()  # An old rename reservation cannot prove what was removed.
            args.extend(["-p", str(folder)])
        else:
            uncertain.write_bytes(b"keep")
            if blocker == "occupied":
                first.write_bytes(b"occupant")
            else:
                moved = first.parent.rename(folder.parent / "away")
                if blocker == "file_parent":
                    first.parent.write_bytes(b"unrelated")
                elif blocker == "redirected":
                    first.parent.symlink_to(moved, target_is_directory=True)
                    requested = folder / ".." / folder.name / "old" / first.name
            args.extend(["-p", str(requested), "-p", str(last)])
        preview = runner.run([*args, "--dry-run", "--plan"], env=env, check=True)
        blocked = {str(uncertain): str(requested)}
        assert preview.json()["blocked_restorations"] == blocked
        plan = folder.parent / "approve.json"
        plan.write_text(preview.stdout)
        done = (
            runner.run([*args, "--expect-plan", str(plan)], env=env)
            .assert_exit(5)
            .json()
        )
        assert done["partial"] and done["blocked_restorations"] == blocked
        assert done["restorations"] == {str(ready): str(last)}
        assert last.read_bytes() == b"replacement" and not ready.exists()
        assert len(db.execute(_REMOVALS).fetchall()) == 1
        assert len(cluster.state.sent_media) == 2
        if blocker == "reservation":
            assert not first.exists() and uncertain.read_bytes() == b""
            return
        if blocker == "occupied":
            assert first.read_bytes() == b"occupant"
            first.rename(folder.parent / "occupant")
        else:
            if blocker == "file_parent":
                assert first.parent.read_bytes() == b"unrelated"
                first.parent.unlink()
            elif blocker == "redirected":
                assert first.parent.readlink() == moved
                first.parent.unlink()
            assert not first.parent.exists()
            moved.rename(first.parent)
        assert not first.exists() and uncertain.read_bytes() == b"keep"
        runner.run([*args, "--expect-plan", str(plan)], env=env).assert_exit(1)
        fresh = runner.run([*args, "--dry-run", "--plan"], env=env, check=True)
        plan.write_text(fresh.stdout)
        runner.run([*args, "--expect-plan", str(plan)], env=env, check=True)
        assert first.read_bytes() == b"keep" and not db.execute(_REMOVALS).fetchone()
        assert len(cluster.state.sent_media) == 2


def test_missing_legacy_removal_can_be_acknowledged_by_plan(runner: TdlRunner) -> None:
    root = runner.sandbox.workdir
    source, _ = write_media_file(root / "original/a.bin", 4096, seed=36)
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(runner.sandbox))) as db,
    ):
        staged, journal = _legacy_removal(runner, env, db, source)
        args = ["up", "--rm", "--json", "--json-errors", "-p"]
        preview = [*args, str(source), "--dry-run"]
        runner.run(preview, env=env).assert_exit(5)
        directory = [*args, str(source) + "/", "--dry-run", "--plan"]
        runner.run(directory, env=env).assert_exit(5)
        plan = runner.run([*preview, "--plan"], env=env, check=True)
        fields = plan.json()
        assert fields["unconfirmed_removals"] == [str(source)]
        assert fields["dry_run_count"] == fields["would_remove_count"] == 0
        assert json.loads(db.execute(_REMOVALS).fetchone()[0]) == journal
        saved = root / "plan.json"
        saved.write_text(plan.stdout)
        checked = [*args, str(source), "--expect-plan", str(saved)]
        for path in [source, staged]:
            path.write_bytes(b"keep")
            result = runner.run(checked, env=env).assert_exit(1)
            assert json.loads(result.stderr.splitlines()[-1])["code"] == "plan_changed"
            assert path.read_bytes() == b"keep" and db.execute(_REMOVALS).fetchone()
            if path == source:
                path.unlink()
        restore = runner.run([*preview, "--plan"], env=env, check=True).json()
        assert restore["restorations"] == {str(staged): str(source)}
        assert restore["dry_run_count"] == restore["would_remove_count"] == 0
        preserved = staged.rename(root / "preserved.bin")
        done = runner.run(checked, env=env, check=True).json()
        assert done["partial"] and done["unconfirmed_removals"] == [str(source)]
        assert not done["removed_files"] and not db.execute(_REMOVALS).fetchone()
        runner.run(checked, env=env).assert_exit(1)
        assert preserved.read_bytes() == b"keep"
        assert len(cluster.state.sent_media) == 1


def test_legacy_replacement_is_restored_only_as_reviewed(runner: TdlRunner) -> None:
    root = runner.sandbox.workdir
    source, _ = write_media_file(root / "original/a.bin", 4096, seed=36)
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(runner.sandbox))) as db,
    ):
        staged, _ = _legacy_removal(runner, env, db, source)
        staged.write_bytes(b"replacement")
        args = ["up", "--rm", "--json", "--json-errors", "-p", str(source)]
        preview = [*args, "--dry-run", "--plan"]
        saved = root / "plan.json"
        checked = [*args, "--expect-plan", str(saved)]
        saved.write_text(runner.run(preview, env=env, check=True).stdout)
        times = staged.stat()
        staged.write_bytes(b"other bytes")
        os.utime(staged, ns=(times.st_atime_ns, times.st_mtime_ns))
        changed = runner.run(checked, env=env).assert_exit(1)
        assert json.loads(changed.stderr.splitlines()[-1])["code"] == "plan_changed"
        assert not source.exists() and staged.read_bytes() == b"other bytes"
        saved.write_text(runner.run(preview, env=env, check=True).stdout)
        source.write_bytes(b"occupied")
        runner.run(checked, env=env).assert_exit(1)
        assert source.read_bytes() == b"occupied" and db.execute(_REMOVALS).fetchone()
        source.unlink()
        db.execute(
            "CREATE TRIGGER block_intent BEFORE UPDATE ON app_metadata "
            "WHEN OLD.key GLOB 'upload_rm_recovery:*' "
            "BEGIN SELECT RAISE(ABORT, 'intent failed'); END"
        )
        runner.run(checked, env=env).assert_exit(5)
        db.execute("DROP TRIGGER block_intent")
        assert staged.read_bytes() == b"other bytes" and not source.exists()
        done = runner.run(checked, env=env, check=True).json()
        assert done["restorations"] == {str(staged): str(source)}
        assert not done["uploaded"] and not done["removed_files"]
        assert source.read_bytes() == b"other bytes" and not staged.exists()
        assert not db.execute(_REMOVALS).fetchone()
        assert len(cluster.state.sent_media) == 1


@pytest.mark.parametrize(
    ("alias", "checked_retry"),
    [
        (alias, checked)
        for alias in (None, "adjacent", "local")
        for checked in (False, True)
    ]
    + [("intent", False), ("changed", False), ("changed-ready", False)],
)
def test_legacy_replacement_survives_failed_acknowledgement(
    runner: TdlRunner, alias: str | None, checked_retry: bool
) -> None:
    root = runner.sandbox.workdir
    source, _ = write_media_file(root / "original/a.bin", 4096, seed=36)
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(runner.sandbox))) as db,
    ):
        staged, _ = _legacy_removal(runner, env, db, source)
        staged.write_bytes(b"replacement")
        args = ["up", "--rm", "--json", "--json-errors", "-p", str(source)]
        saved = root / "plan.json"
        preview = runner.run([*args, "--dry-run", "--plan"], env=env, check=True)
        saved.write_text(preview.stdout)
        checked = [*args, "--expect-plan", str(saved)]
        done = _interrupt_restore_ack(runner, env, db, checked)
        assert (
            done["partial"] and done["restorations"] == preview.json()["restorations"]
        )
        assert source.read_bytes() == b"replacement" and not staged.exists()
        assert json.loads(db.execute(_REMOVALS).fetchone()[0])["restoring"]
        runner.run(checked, env=env).assert_exit(1)
        if alias in ("intent", "changed", "changed-ready"):
            # Replay the state after persisting the intent but before its rename.
            source.rename(staged)
            source.write_bytes(b"another occupant")
            if alias != "intent":
                first, _ = write_media_file(source.with_name("0.bin"), 4096, seed=53)
                _legacy_removal(runner, env, db, first)
                last, _ = write_media_file(source.with_name("z.bin"), 4096, seed=54)
                later, _ = _legacy_removal(runner, env, db, last)
                later.write_bytes(b"independent")
                if alias == "changed-ready":
                    source.unlink()
                batch = [*args, "-p", str(first), "-p", str(last)]
                plan = runner.run([*batch, "--dry-run", "--plan"], env=env, check=True)
                saved.write_text(plan.stdout)
                db.execute(
                    "CREATE TRIGGER change_middle AFTER DELETE ON app_metadata "
                    "WHEN OLD.key GLOB 'upload_rm_recovery:*' BEGIN UPDATE app_metadata "
                    "SET value_json=value_json||' ' WHERE key GLOB 'upload_rm_recovery:*' "
                    "AND json_extract(value_json, '$.source') LIKE '%a.bin'; END"
                )
                result = runner.run([*batch, "--expect-plan", str(saved)], env=env)
                report = result.assert_exit(1).json()
                assert report["partial"] and "blocked_restorations" not in report
                assert report["restorations"] == {str(later): str(last)}
                assert last.read_bytes() == b"independent" and not later.exists()
                assert (
                    "plan_changed" in result.stderr and db.execute(_REMOVALS).fetchone()
                )
                if alias == "changed-ready":
                    assert not source.exists()
                else:
                    assert source.read_bytes() == b"another occupant"
                assert staged.read_bytes() == b"replacement"
                return
            conflict = {str(staged): str(source)}
            blocked = runner.run([*args, "--dry-run", "--plan"], env=env, check=True)
            assert blocked.json()["blocked_restorations"] == conflict
            assert not blocked.json()["dry_run_count"]
            saved.write_text(blocked.stdout)
            for cmd in [checked, args]:
                report = runner.run(cmd, env=env).assert_exit(5).json()
                assert report["partial"] and report["blocked_restorations"] == conflict
                assert not report["uploaded"] and not report["removed_files"]
                assert source.read_bytes() == b"another occupant"
                assert (
                    staged.read_bytes() == b"replacement"
                    and db.execute(_REMOVALS).fetchone()
                )
            source.unlink()
            runner.run(checked, env=env).assert_exit(1)
            fresh = runner.run([*args, "--dry-run", "--plan"], env=env, check=True)
            assert fresh.json()["restorations"] == preview.json()["restorations"]
            saved.write_text(fresh.stdout)
            held = staged.rename(root / "approved.bin")
            staged.write_bytes(b"other bytes")
            runner.run([*args, "--dry-run", "--plan"], env=env).assert_exit(5)
            runner.run(checked, env=env).assert_exit(1)
            assert staged.read_bytes() == b"other bytes" and not source.exists()
            staged.unlink()
            held.rename(staged)
            original = source.parent.rename(root / "moved")
            other, _ = write_media_file(root / "later.bin", 4096, seed=56)
            later, _ = _legacy_removal(runner, env, db, other)
            later.write_bytes(b"independent")
            batch = [*args, "-p", str(other)]
            missing = runner.run([*batch, "--dry-run", "--plan"], env=env, check=True)
            assert missing.json()["blocked_restorations"] == conflict
            assert not source.parent.exists()
            source.parent.mkdir()
            os.link(original / staged.name, staged)
            runner.run(checked, env=env).assert_exit(1)
            assert not source.exists() and staged.read_bytes() == b"replacement"
            review = runner.run([*batch, "--dry-run", "--plan"], env=env, check=True)
            assert review.json()["blocked_restorations"] == conflict
            path = root / "batch.json"
            path.write_text(review.stdout)
            result = runner.run(
                [*batch, "--expect-plan", str(path)], env=env
            ).assert_exit(5)
            assert result.json()["blocked_restorations"] == conflict
            assert result.json()["restorations"] == {str(later): str(other)}
            assert other.read_bytes() == b"independent" and not source.exists()
            assert staged.read_bytes() == b"replacement"
            staged.unlink()
            source.parent.rmdir()
            original.rename(source.parent)
            done = runner.run(checked, env=env, check=True).json()
            assert done["restorations"] == fresh.json()["restorations"]
            assert source.read_bytes() == b"replacement" and not staged.exists()
            assert not db.execute(_REMOVALS).fetchone()
            assert len(cluster.state.sent_media) == 2
            return
        if not alias:
            saved_file = source.rename(root / "returned.bin")
            source.write_bytes(b"another occupant")
            blocked = runner.run(args, env=env).assert_exit(2)
            assert "cleanup is pending" in blocked.stderr
            assert source.read_bytes() == b"another occupant"
            assert db.execute(_REMOVALS).fetchone()
            source.unlink()
            saved_file.rename(source)
        else:
            # Interruption between linking the replacement and retiring its alias.
            if alias == "local":
                staged = staged.with_suffix(".stage") / staged.name
                staged.parent.mkdir(mode=0o700)
            os.link(source, staged)
        if checked_retry:
            again = runner.run([*args, "--dry-run", "--plan"], env=env, check=True)
            assert again.json()["previously_restored_files"] == [str(source)]
            assert not again.json()["dry_run_count"]
            saved.write_text(again.stdout)
            if alias:
                staged.unlink()
                runner.run(checked, env=env).assert_exit(1)
                assert db.execute(_REMOVALS).fetchone()
                os.link(source, staged)
        retry = runner.run(
            checked if checked_retry else args, env=env, check=True
        ).json()
        assert retry["previously_restored_files"] == [str(source)]
        assert not retry["uploaded"] and not retry["removed_files"]
        assert not staged.exists()
        assert (
            source.read_bytes() == b"replacement"
            and not db.execute(_REMOVALS).fetchone()
        )
        assert len(cluster.state.sent_media) == 1


@pytest.mark.parametrize(
    "staging", ["missing", "private", "local", "adjacent", "legacy", "legacy-replaced"]
)
def test_ordinary_recovery_waits_for_the_original_source_directory(
    runner: TdlRunner, sandbox: Sandbox, staging: str
) -> None:
    folder = sandbox.workdir / "original"
    source, _ = write_media_file(folder / "a.bin", 4096, seed=36)
    other, _ = write_media_file(sandbox.workdir / "other.bin", 4096, seed=37)
    original_file = sandbox.workdir / "original.bin"
    if staging.startswith("legacy"):
        os.link(source, original_file)
    with (
        authenticated_cluster(runner) as (cluster, env),
        closing(sqlite3.connect(tdln_db(sandbox))) as db,
    ):
        raw, journal = _interrupt_ordinary_removal(runner, env, db, source)
        staged = Path(journal["quarantine"])
        retry = ["up", "-p", str(other)]
        if staging == "missing":
            folder.rmdir()
            runner.run(retry, env=env, check=True)
            assert not folder.exists() and not db.execute(_REMOVALS).fetchone()
            assert len(cluster.state.sent_media) == 2
            return
        original = Path(journal["source"]).parent
        if staging != "private":
            staged = original / staged.name
            if staging.startswith("legacy"):
                journal.pop("source_parent")
                original_file.rename(staged)
            if staging == "local":
                staged = staged.with_suffix(".stage") / staged.name
                staged.parent.mkdir(mode=0o700)
            prefix = "\0tdln-private-v1:" if staging == "local" else ""
            journal["quarantine"] = prefix + str(staged)
            db.execute(
                "UPDATE app_metadata SET value_json = ? WHERE value_json = ?",
                (json.dumps(journal), raw),
            )
            db.commit()
        staged.write_bytes(b"replacement")
        moved = folder.rename(folder.with_name("moved"))
        live = staged if staging == "private" else moved / staged.relative_to(original)
        if staging != "legacy-replaced":
            runner.run(retry, env=env, check=True)
            assert not folder.exists()
            (raw,) = db.execute(_REMOVALS).fetchone()
            if staging == "legacy":
                assert json.loads(raw)["quarantine"] == f"\0tdln-private-v1:{staged}"
        folder.mkdir()
        if staging == "legacy-replaced":
            # A copied directory has the same staging name but different files.
            staged.write_bytes(live.read_bytes())
        result = runner.run(retry, env=env, check=True)
        assert not source.exists() and live.read_bytes() == b"replacement"
        assert db.execute(_REMOVALS).fetchone()
        if staging == "legacy-replaced":
            assert (
                str(staged) in result.stderr and str(source.resolve()) in result.stderr
            )
            assert staged.read_bytes() == b"replacement"
            for path in [source, folder]:
                args = ["up", "--rm", "--json", "-p", str(path)]
                blocked = runner.run(args, env=env, check=True).json()
                assert blocked["blocked_restorations"] == {str(staged): str(source)}
                assert "source_parent" not in json.loads(
                    db.execute(_REMOVALS).fetchone()[0]
                )
                assert not source.exists() and staged.read_bytes() == live.read_bytes()
            staged.unlink()
            os.link(live, staged)
            runner.run(retry, env=env, check=True)
            assert not source.exists() and staged.samefile(live)
            assert "source_parent" not in json.loads(
                db.execute(_REMOVALS).fetchone()[0]
            )
            staged.unlink()
        folder.rmdir()
        moved.rename(folder)
        if staging.startswith("legacy"):
            runner.run(retry, env=env, check=True)
            # A changed stage cannot identify the directory on an unrelated upload.
            assert staged.read_bytes() == b"replacement" and not source.exists()
            args = ["up", "--rm", "--json", "-p", str(source)]
            plan = folder.parent / "recovery.json"
            plan.write_text(
                runner.run([*args, "--dry-run", "--plan"], env=env, check=True).stdout
            )
            runner.run([*args, "--expect-plan", str(plan)], env=env, check=True)
        else:
            args = ["up", "--rm", "--json", "-p", str(folder)]
            if staging == "private":
                db.execute(
                    "CREATE TRIGGER stop_ack BEFORE DELETE ON app_metadata "
                    "WHEN OLD.key GLOB 'upload_rm_recovery:*' "
                    "BEGIN SELECT RAISE(ABORT, 'ack failed'); END"
                )
                partial = runner.run(args, env=env).assert_exit(5).json()
                assert partial["partial"] and partial["restorations"] == {
                    str(staged): str(source)
                }
                assert json.loads(db.execute(_REMOVALS).fetchone()[0])["restoring"]
                db.execute("DROP TRIGGER stop_ack")
            done = runner.run(args, env=env, check=True).json()
            assert not done["uploaded"] and not done["removed_files"]
            if staging == "private":
                assert done["previously_restored_files"] == [str(source)]
            else:
                assert done["restorations"] == {str(staged): str(source)}
            if staging == "local":
                assert not staged.parent.exists()
        assert source.read_bytes() == b"replacement" and not staged.exists()
        assert not db.execute(_REMOVALS).fetchone()
        assert len(cluster.state.sent_media) == 2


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
            entries = conn.execute(
                "SELECT value_json FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*'"
            )
            journals = [json.loads(raw) for (raw,) in entries]
            assert len(journals) == 2
            assert all(
                Path(row["quarantine"]).parent == db.resolve().parent
                for row in journals
            )
            if blocked:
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
                # Ordinary uploads can finish an independent earlier batch.
                fresh, _ = write_media_file(directory / "0.bin", 4096, seed=33)
                separate = [*args[:-1], "--rm"]
                preview = runner.run([*separate, "--dry-run", "--plan"], env=env)
                assert "cleanup is pending" in preview.stderr and fresh.exists()
                retry = runner.run([*separate, "--json", "--json-errors"], env=env)
                summary = retry.assert_exit(2).json()
                assert summary["partial"] and summary["removed_files"] == [str(fresh)]
                assert summary["uploaded"][0]["sent_message_ids"] and not fresh.exists()
                assert json.loads(retry.stderr.splitlines()[-1])["exit_code"] == 2
                assert len(cluster.state.sent_media) == 2 and second.exists()
                # An unrelated replacement at the same name is a new upload.
                second.write_bytes(b"new contents")
                runner.run(args, env=env, check=True)
                assert len(cluster.state.sent_media) == 3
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
            # Older journals put the temporary name beside the source.
            legacy = (
                directory.resolve() / ".tdln-rm-0123456789abcdef0123456789abcdef.tmp"
            )
            conn.execute(
                "UPDATE app_metadata SET value_json = json_set(value_json, '$.quarantine', ?) "
                "WHERE key GLOB 'upload_rm_recovery:*' AND json_extract(value_json, '$.source') = ?",
                (str(legacy), str(second.resolve())),
            )
            conn.commit()
            second.chmod(0)
            try:
                runner.run(["up", "-p", str(other)], env=env, check=True)
                ((raw,),) = conn.execute(
                    "SELECT value_json FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*'"
                )
                assert json.loads(raw)["quarantine"] == f"\0tdln-private-v1:{legacy}"
            finally:
                second.chmod(0o600)
            runner.run(args, env=env)
            assert not second.exists()
            assert len(cluster.state.sent_media) == 2
            assert not conn.execute(
                "SELECT 1 FROM app_metadata WHERE key GLOB 'upload_rm_recovery:*'"
            ).fetchone()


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
