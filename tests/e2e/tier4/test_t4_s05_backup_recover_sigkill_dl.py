"""Tier 4 Scenario 05: Multi-namespace native `backup` -> `recover` -> WAL `SIGKILL` resumed `dl`."""

from __future__ import annotations

import json
import signal
from pathlib import Path

import pytest
import zstandard as zstd

from conftest import Sandbox
from harness.cli import TdlRunner
from harness.mock_dc_client import MockUser, MultiDcMockCluster
from helpers_cluster import bootstrap_authenticated_cluster, seed_file, sha256_file
from helpers_media import non_part_files, part_files
from helpers_state import (
    assert_mode_secure,
    find_sqlite_dbs,
    inspect_sqlite_wal_and_integrity,
    wait_chunks_committed,
)

pytestmark = pytest.mark.tier4


def test_t4_s05_backup_recover_and_resumed_dl(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S05: 2-ns `login -T code` -> 0600 `backup` -> `recover` -> `dl -n work` WAL SIGKILL resume."""
    with MultiDcMockCluster() as cluster:
        _, expected_sha = seed_file(
            cluster,
            file_id=40501,
            dc_id=2,
            size=2 * 1024 * 1024,
            seed=501,
            msg_id=11,
            file_name="backup_resumed.bin",
        )

        # 1. Seed 2 namespaces (`default` and `work`) via `tdl login -T code`.
        env = sandbox.env(cluster.dc_map_env())
        cluster.state.self_user = MockUser(
            id=1001, username="def_user", phone="8613800001001"
        )
        bootstrap_authenticated_cluster(runner, cluster, phone="+8613800001001")

        cluster.state.self_user = MockUser(
            id=1002, username="work_user", phone="8613800001002"
        )
        bootstrap_authenticated_cluster(
            runner, cluster, ns="work", phone="+8613800001002"
        )

        # 2. Export backup from primary sandbox and verify strict 0600 permissions.
        backup_out = sandbox.workdir / "native.backup.tdln"
        runner.run(["backup", "-d", str(backup_out)], env=env, check=True)
        assert_mode_secure(backup_out, expected_file_mode=0o600, expected_dir_mode=None)
        decoded = json.loads(
            zstd.ZstdDecompressor().decompress(backup_out.read_bytes()).decode("utf-8")
        )
        ns_container = (
            decoded["namespaces"]
            if isinstance(decoded, dict) and isinstance(decoded.get("namespaces"), dict)
            else decoded
        )
        assert {"default", "work"}.issubset(ns_container.keys())

        # 3. Recover into a fresh wiped sandbox, verify 0600/WAL, and resume SIGKILL'd dl.
        clean_sb = Sandbox.create(sandbox.root / "clean_recovered")
        clean_runner = TdlRunner(tdl_bin, clean_sb)
        try:
            clean_env = clean_sb.env(cluster.dc_map_env())
            clean_runner.run(
                ["recover", "-f", str(backup_out)], env=clean_env, check=True
            )

            dbs = find_sqlite_dbs(clean_sb)
            assert dbs
            for db in dbs:
                assert_mode_secure(
                    db, expected_file_mode=0o600, expected_dir_mode=0o700
                )
                journal, integrity = inspect_sqlite_wal_and_integrity(db)
                assert journal == "wal"
                assert integrity == "ok"

            dl_dir = clean_sb.workdir / "resumed_dl"
            dl_dir.mkdir(parents=True, exist_ok=True)
            cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
            cluster.faults.inject_stall("upload.getFile", stall_seconds=6.0, times=4)

            proc = clean_runner.spawn(
                [
                    "-n",
                    "work",
                    "dl",
                    "-u",
                    "https://t.me/c/2001/11",
                    "-t",
                    "1",
                    "-d",
                    str(dl_dir),
                ],
                env=clean_env,
            )
            wait_chunks_committed(clean_sb, dl_dir, timeout=15.0)
            clean_runner.kill_and_collect(proc, sig=signal.SIGKILL, timeout=5.0)
            cluster.faults.clear()
            assert part_files(dl_dir)

            clean_runner.run(
                [
                    "-n",
                    "work",
                    "dl",
                    "-u",
                    "https://t.me/c/2001/11",
                    "-t",
                    "1",
                    "--continue",
                    "-d",
                    str(dl_dir),
                ],
                env=clean_env,
                check=True,
            )

            assert not part_files(dl_dir)
            finals = non_part_files(dl_dir)
            assert len(finals) == 1
            assert sha256_file(finals[0]) == expected_sha

            # 4. A backup taken after the SIGKILL'd and resumed download is still 0600,
            # and the recovered databases kept their permissions, WAL mode and integrity.
            rebackup = clean_sb.workdir / "after_resume.backup.tdln"
            clean_runner.run(["backup", "-d", str(rebackup)], env=clean_env, check=True)
            assert_mode_secure(
                rebackup, expected_file_mode=0o600, expected_dir_mode=None
            )
            raw_rebackup = zstd.ZstdDecompressor().decompress(rebackup.read_bytes())
            assert b"default" in raw_rebackup and b"work" in raw_rebackup
            for db in find_sqlite_dbs(clean_sb):
                assert_mode_secure(
                    db, expected_file_mode=0o600, expected_dir_mode=0o700
                )
                journal, integrity = inspect_sqlite_wal_and_integrity(db)
                assert journal == "wal"
                assert integrity == "ok"
        finally:
            clean_runner.cleanup()
