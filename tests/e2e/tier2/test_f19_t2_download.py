from __future__ import annotations

import json
import os
import signal
import sqlite3
import time
from contextlib import closing
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import create_symlink_escape_fixture, write_corrupted_file
from harness.mock_dc_client import FaultRule, MockFile, MockMessage, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files, part_files
from helpers_state import find_sqlite_dbs, wait_chunks_committed

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def test_registered_file_keeps_its_id_until_replaced(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with MultiDcMockCluster() as cluster:
        original = MockFile(file_id=9001, data=b"old")
        message = cluster.state.register_file(original)
        with pytest.raises(ValueError, match="file_id"):
            original.file_id = 9002
        assert original.file_id == 9001
        assert cluster.state.files[9001] is message.file is original
        assert 9002 not in cluster.state.files
        original.data = b"updated"
        env = bootstrap_authenticated_cluster(runner, cluster)
        directory = sandbox.workdir / "updated"
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(directory)],
            env=env,
            check=True,
        )
        (downloaded,) = non_part_files(directory, recursive=False)
        assert downloaded.read_bytes() == b"updated"
        replacement = MockFile(file_id=9001, data=b"new")
        cluster.state.register_file(replacement)
        original.file_id = 9002
        assert cluster.state.files[9001] is replacement
        assert 9002 not in cluster.state.files


def test_rejected_history_replacement_preserves_downloaded_bytes(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        original = MockFile(file_id=9001, data=b"original")
        cluster.state.register_file(original)
        bad = MockMessage(
            id=11, peer_channel_id=2002, file=MockFile(file_id=9001, data=b"replaced")
        )
        with pytest.raises(ValueError, match="peer"):
            cluster.state.messages[2001] = [bad]
        directory = sandbox.workdir / "preserved"
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(directory)],
            env=env,
            check=True,
        )
        (downloaded,) = non_part_files(directory, recursive=False)
        assert downloaded.read_bytes() == original.data


@pytest.mark.parametrize("initial", ["absent", "other", "current"])
def test_batch_file_references_use_the_last_definition(
    runner: TdlRunner, sandbox: Sandbox, initial: str
) -> None:
    with MultiDcMockCluster() as cluster:
        first = MockFile(file_id=1201, data=b"first", file_name="first.bin")
        current = MockFile(file_id=1201, data=b"final", file_name="final.bin")
        if initial == "other":
            cluster.state.register_file(MockFile(file_id=1201, data=b"older"))
        elif initial == "current":
            cluster.state.register_file(current)
        cluster.state.messages[2001] = [
            MockMessage(id=11, peer_channel_id=2001, file=first),
            MockMessage(id=12, peer_channel_id=2001, file=current),
        ]
        assert cluster.state.files[1201] is current
        assert all(m.file is current for m in cluster.state.messages[2001])
        first.data = b"stale"
        env = bootstrap_authenticated_cluster(runner, cluster)
        for mid in (11, 12):
            directory = sandbox.workdir / str(mid)
            runner.run(
                ["dl", "-u", f"https://t.me/c/2001/{mid}", "-d", str(directory)],
                env=env,
                check=True,
            )
            (downloaded,) = non_part_files(directory, recursive=False)
            assert downloaded.read_bytes() == b"final"


@pytest.mark.parametrize("replace", ["message", "append", "batch", "file", "reset"])
def test_replaced_file_fixtures_cannot_overwrite_current_downloads(
    runner: TdlRunner, sandbox: Sandbox, replace: str
) -> None:
    with MultiDcMockCluster() as cluster:
        old = MockFile(file_id=1201, data=b"old data", file_name="old.bin")
        prior = cluster.state.register_file(old, msg_id=11)
        if replace == "reset":
            cluster.reset()
        current = MockFile(
            file_id=1201 if replace in ("file", "reset") else 1202,
            data=b"new data",
            file_name="new.bin",
        )
        msg_id = 12 if replace == "file" else 11
        if replace in ("append", "batch"):
            latest = MockMessage(id=msg_id, peer_channel_id=2001, file=current)
            if replace == "append":
                cluster.state.messages[2001].append(latest)
            else:
                cluster.state.messages[2001] = [prior, latest]
        else:
            latest = cluster.state.register_file(current, msg_id=msg_id)
        if replace in ("message", "append", "batch"):
            prior.text = "stale edit"
        else:
            old.data = b"obsolete"
        env = bootstrap_authenticated_cluster(runner, cluster)
        directory = sandbox.workdir / "current"
        runner.run(
            ["dl", "-u", f"https://t.me/c/2001/{msg_id}", "-d", str(directory)],
            env=env,
            check=True,
        )
        (downloaded,) = non_part_files(directory, recursive=False)
        assert downloaded.read_bytes() == current.data
        assert [m for m in cluster.state.messages[2001] if m.id == msg_id] == [latest]
        if replace == "file":
            assert prior.file is current


def test_f19_t2_skip_same_post_rewrite_ext_order(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """--skip-same checks the post-rewrite-ext target path (fixing Go iter.go:260 bug)."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)
    png_magic = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=19101,
            dc_id=2,
            size=65_536,
            seed=140,
            msg_id=11,
            file_name="photo.bin",
            magic_prefix=png_magic,
        )

        first = runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "--rewrite-ext", "-d", str(out_dir)],
            env=env,
            check=True,
        )
        first_files = non_part_files(out_dir, recursive=False)
        assert len(first_files) == 1
        assert first_files[0].suffix.lower() == ".png"
        assert sha256_file(first_files[0]) == expected_sha
        assert f"done: {first_files[0].name} (" in first.stderr

        cluster.state.audit_log.clear()
        runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "--rewrite-ext",
                "--skip-same",
                "-d",
                str(out_dir),
            ],
            env=env,
            check=True,
        )

        assert not any(
            e.rpc_name == "upload.getFile" for e in cluster.state.audit_log
        ), (
            "Expected --skip-same to skip already-downloaded post-rewrite .png without upload.getFile"
        )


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
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=19102,
            dc_id=2,
            size=3 * block,
            seed=141,
            msg_id=11,
            file_name="photo.bin",
            magic_prefix=b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
        )
        runner.run(args, env=env).assert_exit(2)
        (staged,) = part_files(out_dir)
        # Keep the length, the first 4 KiB and the tail intact.
        with staged.open("r+b") as f:
            f.seek(block)
            f.write(bytes(block))
        cluster.state.audit_log.clear()
        receipt = runner.run([*args, "--overwrite"], env=env, check=True).json()
        assert sha256_file(target) == expected_sha
        assert receipt["completed"][0]["resumed_bytes"] == 2 * block
        assert sum(e.rpc_name == "upload.getFile" for e in cluster.state.audit_log) == 1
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

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=19101,
            dc_id=2,
            size=65_536,
            seed=140,
            msg_id=11,
            file_name="photo.bin",
            magic_prefix=png_magic,
        )
        target = out_dir / "file.png"
        target.write_bytes(b"old")

        for expected_chunks in (1, 0):
            cluster.state.audit_log.clear()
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
                assert not any(
                    e.rpc_name == "upload.getFile" for e in cluster.state.audit_log
                )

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
        cluster.state.audit_log.clear()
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
        assert not any(e.rpc_name == "upload.getFile" for e in cluster.state.audit_log)


@pytest.mark.parametrize("nested_first", [True, False])
@pytest.mark.parametrize("descending", [False, True])
@pytest.mark.parametrize("limit", [1, 4])
def test_batch_file_directory_conflict_follows_plan_order(
    runner: TdlRunner,
    sandbox: Sandbox,
    nested_first: bool,
    descending: bool,
    limit: int,
) -> None:
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        out = sandbox.workdir / "batch"
        args = [
            "dl",
            "--json",
            "--overwrite",
            "-l",
            str(limit),
            "-d",
            str(out),
            "--template",
            "{{ .FileCaption }}",
        ]
        if descending:
            args.append("--desc")
        captions = ["report", "report/clip.bin"]
        if nested_first:
            captions.reverse()
        # This sibling is a string prefix match only. It must remain eligible.
        captions.append("report-old")
        digests = {}
        for mid, caption in enumerate(captions, 11):
            _, digests[caption] = seed_file(
                cluster,
                file_id=19240 + mid,
                msg_id=mid,
                text=caption,
                seed=mid,
                size=4096,
            )
            args.extend(["-u", f"https://t.me/c/2001/{mid}"])
        winner, loser = (12, 11) if descending else (11, 12)
        preview = runner.run([*args, "--dry-run"], env=env).assert_exit(1).json()
        assert not out.exists()
        assert {item["message_id"] for item in preview["dry_run_items"]} == {
            winner,
            13,
        }
        assert len(preview["failed"]) == 1
        assert preview["failed"][0]["source"] == f"2001/{loser}"
        assert "file/directory conflict" in preview["failed"][0]["error"]
        actual = runner.run(args, env=env).assert_exit(1).json()
        assert actual["failed"] == preview["failed"]
        assert len(actual["completed"]) == 2
        for filename in [captions[winner - 11], "report-old"]:
            assert sha256_file(out / filename) == digests[filename]
        assert not part_files(out)


@pytest.mark.parametrize(
    "second,second_size",
    [
        ("a.dat", 65_536),
        ("a.png", 65_536),
        ("a.dat", 131_072),
        ("a.png", 131_072),
    ],
)
def test_rewrite_batch_collisions(
    runner: TdlRunner, sandbox: Sandbox, second: str, second_size: int
) -> None:
    """Two items rewriting to one target: first wins, second fails; no --overwrite clobber."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)
    png_magic = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"
    args = [
        "dl",
        "-u",
        "https://t.me/c/2001/11",
        "-u",
        "https://t.me/c/2001/12",
        "-d",
        str(out_dir),
        "--template",
        "{{ .FileName }}",
        "--rewrite-ext",
        "--overwrite",
        "-l",
        "1",
        "--json",
    ]

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, first_sha = seed_file(
            cluster,
            file_id=19101,
            dc_id=2,
            size=65_536,
            seed=140,
            msg_id=11,
            file_name="a.bin",
            magic_prefix=png_magic,
        )
        seed_file(
            cluster,
            file_id=19102,
            dc_id=2,
            size=second_size,
            seed=141,
            msg_id=12,
            file_name=second,
            magic_prefix=png_magic,
        )

        res = runner.run(args, env=env).assert_exit(1)
        rec = res.json()
        assert len(rec["completed"]) == 1 and len(rec["failed"]) == 1
        assert "duplicate destination" in rec["failed"][0]["error"]
        assert sha256_file(out_dir / "a.png") == first_sha
        assert len(part_files(out_dir)) == 1

        if second_size != 65_536:
            # Retry with --skip-same: a.bin is skipped via existing a.png, and the
            # second item must fail instead of overwriting that skipped target —
            # whether it plans a.png itself or only reaches it via the staged rewrite.
            cluster.state.audit_log.clear()
            retry = runner.run([*args, "--skip-same"], env=env)
            assert retry.returncode != 0
            assert "duplicate destination" in retry.stderr
            assert sha256_file(out_dir / "a.png") == first_sha
            assert len(part_files(out_dir)) == 1
            assert not any(
                e.rpc_name == "upload.getFile" for e in cluster.state.audit_log
            )

            # Same guarantee without --rewrite-ext, in dry-run and real planning.
            plain_args = [arg for arg in args if arg != "--rewrite-ext"]
            plain_args[plain_args.index("{{ .FileName }}")] = "a.png"
            preview = runner.run([*plain_args, "--skip-same", "--dry-run"], env=env)
            assert preview.returncode != 0
            assert "duplicate destination" in preview.stdout + preview.stderr
            plain = runner.run([*plain_args, "--skip-same"], env=env)
            assert plain.returncode != 0
            assert "duplicate destination" in plain.stdout + plain.stderr
            assert sha256_file(out_dir / "a.png") == first_sha
            assert len(part_files(out_dir)) == 1


def test_f19_t2_group_exceeding_10_items_no_deadlock(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """--group with >10 grouped album items completes without deadlock (Go iter.go:118 fix)."""
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        expected_shas: set[str] = set()
        for idx in range(12):
            _, sha = seed_file(
                cluster,
                file_id=19110 + idx,
                dc_id=2,
                size=32_768,
                seed=150 + idx,
                msg_id=11 + idx,
                file_name=f"album12_{idx}.bin",
                grouped_id=9002,
            )
            expected_shas.add(sha)

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "--group", "-d", str(out_dir)],
            env=env,
            timeout=20.0,
            check=True,
        )

        files = non_part_files(out_dir, recursive=False)
        assert len(files) == 12
        assert {sha256_file(p) for p in files} == expected_shas


def test_f19_t2_deleted_message_summary_and_nonzero_on_failed_transfer(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Deleted messages are reported and failed transfers exit non-zero without finalizing .part."""
    out_del = sandbox.workdir / "out_del"
    out_fail = sandbox.workdir / "out_fail"
    out_del.mkdir(parents=True, exist_ok=True)
    out_fail.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, sha11 = seed_file(
            cluster,
            file_id=19130,
            dc_id=2,
            size=65_536,
            seed=170,
            msg_id=11,
            file_name="ok11.bin",
        )

        # 1. Missing/deleted message 999 alongside existing message 11
        res_del = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-u",
                "https://t.me/c/2001/999",
                "-d",
                str(out_del),
            ],
            env=env,
        )
        ok_files = non_part_files(out_del, recursive=False)
        assert len(ok_files) == 1
        assert sha256_file(ok_files[0]) == sha11
        combined = f"{res_del.stdout}\n{res_del.stderr}"
        assert "999" in combined

        # 2. Failed transfer must exit non-zero and never rename incomplete .part (Go downloader.go fix)
        cluster.faults.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=500,
                error_message="RPC_CALL_FAIL",
                remaining=None,
            )
        )
        res_fail = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-d",
                str(out_fail),
                "--reconnect-timeout",
                "2s",
            ],
            env=env,
            timeout=20.0,
        )
        assert res_fail.returncode != 0
        assert not non_part_files(out_fail, recursive=False)


def test_f19_t2_template_path_traversal_and_symlink_escape_blocked(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Path traversal in --template / FileName and symlink escapes never write outside --dir."""
    out_dir = sandbox.workdir / "downloads"
    secret_file, _escape_link = create_symlink_escape_fixture(out_dir)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=19140,
            dc_id=2,
            size=65_536,
            seed=180,
            msg_id=11,
            file_name="../../evil.bin",
        )

        for template in ("../../{{ .FileName }}", "escape_link/pwned.bin"):
            res = runner.run(
                [
                    "dl",
                    "-u",
                    "https://t.me/c/2001/11",
                    "-d",
                    str(out_dir),
                    "--template",
                    template,
                ],
                env=env,
                timeout=15.0,
            )
            assert res.returncode != 0, (
                f"Expected traversal/symlink template {template!r} to fail, got rc=0:\n{res.stdout}\n{res.stderr}"
            )
            assert "panicked at" not in (res.stdout + res.stderr).lower()

        assert secret_file.read_bytes() == b"OUTSIDE_SECRET_DO_NOT_OVERWRITE"
        assert not (sandbox.workdir / "evil.bin").exists()
        assert not (secret_file.parent / "pwned.bin").exists()
        assert not (secret_file.parent / "evil.bin").exists()
        assert not non_part_files(out_dir, recursive=True)


def test_queued_download_reuses_a_retry_paused_by_another_process(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    out = sandbox.workdir / "queued"
    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(cluster, file_id=19601, msg_id=11, file_name="first.bin")
        _, expected = seed_file(
            cluster, file_id=19602, msg_id=12, file_name="retry.bin", size=2 << 20
        )
        first = "https://t.me/c/2001/11"
        retry = "https://t.me/c/2001/12"
        args = ["dl", "-d", str(out), "-t", "1", "--template", "{{ .FileName }}"]
        runner.run([*args, "-u", retry], env=env, check=True)
        (out / "retry.bin").unlink()
        (database,) = [p for p in find_sqlite_dbs(sandbox) if p.name == "tdln.sqlite"]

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
                runner.kill_and_collect(
                    other, sig=signal.SIGINT, timeout=15
                ).assert_exit(130)
                (paused,) = db.execute(
                    "SELECT id FROM tasks WHERE state='paused'"
                ).fetchall()
                committed = wait_chunks_committed(sandbox, out)
                cluster.faults.clear()
            finally:
                batch.send_signal(signal.SIGCONT)
            stdout, stderr = batch.communicate(timeout=20)
            assert batch.returncode == 0, stderr
            completed = json.loads(stdout)["completed"]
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

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        _, expected_sha = seed_file(
            cluster,
            file_id=19150,
            dc_id=2,
            size=2 * 1024 * 1024,
            seed=190,
            msg_id=11,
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
        runner.kill_and_collect(proc1, sig=signal.SIGKILL, timeout=5.0)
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
        runner.kill_and_collect(proc2, sig=signal.SIGKILL, timeout=5.0)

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


def test_f19_t2_mutually_exclusive_flags_corrupt_json_and_unwritable_dir(
    runner: TdlRunner, sandbox: Sandbox
) -> None:
    """Mutually exclusive flags, corrupted -f JSON, and unwritable --dir exit non-zero cleanly."""
    corrupt_json = write_corrupted_file(sandbox.workdir / "bad.json")
    out_dir = sandbox.workdir / "out"
    out_dir.mkdir(parents=True, exist_ok=True)
    ro_dir = sandbox.workdir / "ro_out"
    ro_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster, file_id=19160, dc_id=2, size=32_768, seed=195, file_name="x.bin"
        )

        res_inc_exc = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "-i",
                "mp4",
                "-e",
                "mp4",
                "-d",
                str(out_dir),
            ],
            env=env,
        )
        assert res_inc_exc.returncode != 0

        res_cont_rst = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "--continue",
                "--restart",
                "-d",
                str(out_dir),
            ],
            env=env,
        )
        assert res_cont_rst.returncode != 0

        res_bad_json = runner.run(
            ["dl", "-f", str(corrupt_json), "-d", str(out_dir)],
            env=env,
        )
        assert res_bad_json.returncode != 0
        assert "panicked at" not in (res_bad_json.stdout + res_bad_json.stderr).lower()

        if os.geteuid() != 0:
            os.chmod(ro_dir, 0o555)
            try:
                res_ro = runner.run(
                    ["dl", "-u", "https://t.me/c/2001/11", "-d", str(ro_dir)],
                    env=env,
                )
                assert res_ro.returncode != 0
            finally:
                os.chmod(ro_dir, 0o755)
