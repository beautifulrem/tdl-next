from __future__ import annotations

import os
import signal
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from harness.fixtures import create_symlink_escape_fixture, write_corrupted_file
from harness.mock_dc_client import FaultRule, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def _non_part_files(directory: Path) -> list[Path]:
    return sorted(
        p for p in directory.iterdir() if p.is_file() and not p.name.endswith((".part", ".tmp"))
    )


def _part_files(directory: Path) -> list[Path]:
    return sorted(
        p for p in directory.iterdir() if p.is_file() and p.name.endswith((".part", ".tmp"))
    )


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

        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "--rewrite-ext", "-d", str(out_dir)],
            env=env,
            check=True,
        )
        first_files = _non_part_files(out_dir)
        assert len(first_files) == 1
        assert first_files[0].suffix.lower() == ".png"
        assert sha256_file(first_files[0]) == expected_sha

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
        ), "Expected --skip-same to skip already-downloaded post-rewrite .png without upload.getFile"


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

        files = _non_part_files(out_dir)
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
            cluster, file_id=19130, dc_id=2, size=65_536, seed=170, msg_id=11, file_name="ok11.bin"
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
        ok_files = _non_part_files(out_del)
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
        assert not _non_part_files(out_fail)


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
            runner.run(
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

        assert secret_file.read_bytes() == b"OUTSIDE_SECRET_DO_NOT_OVERWRITE"
        assert not (sandbox.workdir / "evil.bin").exists()
        assert not (secret_file.parent / "pwned.bin").exists()
        assert not (secret_file.parent / "evil.bin").exists()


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
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.5, dc_id=2, times=8)

        proc1 = runner.spawn(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "-t", "1"],
            env=env,
        )
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline:
            if _part_files(out_dir) or any(
                e.rpc_name == "upload.getFile" for e in cluster.state.audit_log
            ):
                time.sleep(0.15)
                break
            time.sleep(0.05)

        runner.kill_and_collect(proc1, sig=signal.SIGKILL, timeout=5.0)
        assert not _non_part_files(out_dir)

        cluster.faults.clear()
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--continue"],
            env=env,
            check=True,
        )
        files = _non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
        assert not _part_files(out_dir)

        # Remove finalized file, kill a second run mid-way, then verify --restart completes cleanly.
        files[0].unlink()
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.5, dc_id=2, times=8)
        proc2 = runner.spawn(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "-t", "1"],
            env=env,
        )
        deadline2 = time.monotonic() + 8.0
        while time.monotonic() < deadline2:
            if _part_files(out_dir):
                break
            time.sleep(0.05)
        runner.kill_and_collect(proc2, sig=signal.SIGKILL, timeout=5.0)

        cluster.faults.clear()
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-d", str(out_dir), "--restart"],
            env=env,
            check=True,
        )
        restarted = _non_part_files(out_dir)
        assert len(restarted) == 1
        assert sha256_file(restarted[0]) == expected_sha
        assert not _part_files(out_dir)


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
        seed_file(cluster, file_id=19160, dc_id=2, size=32_768, seed=195, file_name="x.bin")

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
