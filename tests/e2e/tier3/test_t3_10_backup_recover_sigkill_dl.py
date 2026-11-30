"""Tier 3 Pair 10: Native `backup` / `recover` + `SIGKILL` + Resumed `dl`."""

from __future__ import annotations

import signal
import time
from pathlib import Path

import pytest
import zstandard as zstd

from conftest import Sandbox
from harness.cli import TdlRunner
from harness.mock_dc_client import MultiDcMockCluster
from helpers_cluster import seed_file, sha256_file
from helpers_state import (
    assert_mode_secure,
    find_sqlite_dbs,
    headless_env,
    inspect_sqlite_wal_and_integrity,
)
from helpers_media import non_part_files, part_files

pytestmark = pytest.mark.tier3


@pytest.mark.feature("F09", "F10", "F11", "F19")
def test_t3_recover_backup_tdl_then_sigkill_dl_continue_and_rebackup(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`login` -> `backup` -> fresh `recover` -> mid-`dl` `SIGKILL` -> `dl --continue` -> `backup` keeps 0600 & WAL integrity."""
    out_dir = sandbox.workdir / "recover_dl"
    out_dir.mkdir(parents=True, exist_ok=True)
    seed_backup = sandbox.workdir / "seed.backup.tdln"

    with MultiDcMockCluster() as cluster:
        seed_sb = Sandbox.create(sandbox.root / "seed_sb")
        seed_runner = TdlRunner(tdl_bin, seed_sb)
        try:
            seed_env = headless_env(seed_sb, cluster.dc_map_env())
            code = cluster.state.expected_phone_code
            raw_phone = cluster.state.self_user.phone.lstrip("+") or "8613858528382"
            seed_runner.run(
                ["login", "-T", "code"],
                input_text=f"+{raw_phone}\n{code}\n",
                env=seed_env,
                timeout=20.0,
                check=True,
            )
            seed_runner.run(["backup", "-d", str(seed_backup)], env=seed_env, check=True)
        finally:
            seed_runner.cleanup()

        env = headless_env(sandbox, cluster.dc_map_env())
        runner.run(["recover", "-f", str(seed_backup)], env=env, check=True)

        _, expected_sha = seed_file(
            cluster,
            file_id=31001,
            dc_id=2,
            size=2 * 1024 * 1024,
            seed=391,
            msg_id=11,
            file_name="rec_resume_2m.bin",
        )
        cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
        cluster.faults.inject_stall("upload.getFile", stall_seconds=5.0, times=1)

        proc = runner.spawn(
            ["dl", "-u", "https://t.me/c/2001/11", "-t", "1", "-d", str(out_dir)],
            env=env,
        )
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            fetched = sum(
                1 for e in cluster.state.audit_log if e.rpc_name == "upload.getFile"
            )
            if fetched >= 1 and part_files(out_dir):
                break
            time.sleep(0.03)
        else:
            runner.kill_and_collect(proc, signal.SIGKILL)
            raise TimeoutError("Timed out waiting for initial chunk and .part file")

        time.sleep(0.15)
        runner.kill_and_collect(proc, signal.SIGKILL, timeout=5.0)
        assert part_files(out_dir)

        cluster.faults.clear()
        runner.run(
            ["dl", "-u", "https://t.me/c/2001/11", "-t", "1", "-d", str(out_dir), "--continue"],
            env=env,
            timeout=25.0,
            check=True,
        )

        assert not part_files(out_dir)
        files = non_part_files(out_dir)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha

        rebackup = sandbox.workdir / "after.backup.tdln"
        runner.run(["backup", "-d", str(rebackup)], env=env, check=True)
        assert_mode_secure(rebackup, expected_file_mode=0o600, expected_dir_mode=None)
        raw_backup = zstd.ZstdDecompressor().decompress(rebackup.read_bytes())
        assert b"default" in raw_backup

        dbs = find_sqlite_dbs(sandbox)
        assert dbs
        for db in dbs:
            assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)
            journal_mode, integrity = inspect_sqlite_wal_and_integrity(db)
            assert journal_mode == "wal"
            assert integrity == "ok"
