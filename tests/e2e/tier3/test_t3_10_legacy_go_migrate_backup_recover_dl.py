"""Tier 3 Pair 10: Legacy Go (`bbolt`/`file`/`.backup.tdl`) + `migrate`/`backup`/`recover` + Resumed `dl`."""

from __future__ import annotations

import hashlib
import re
import signal
import struct
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
import zstandard as zstd
from harness.fixtures import (
    build_gotd_session_json,
    make_deterministic_bytes,
    write_backup_tdl,
    write_bolt_kv,
    write_file_kv,
)
from harness.mock_mtproto import MultiDcMockCluster
from harness.pty_driver import PtySession
from helpers_m2 import (
    assert_mode_secure,
    find_sqlite_dbs,
    headless_env,
    inspect_sqlite_wal_and_integrity,
)
from helpers_cluster import seed_file, sha256_file
from helpers_media import non_part_files, part_files

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


def _cluster_dc_options(cluster: MultiDcMockCluster) -> list[dict[str, object]]:
    opts: list[dict[str, object]] = []
    for (dc_id, media_only), port in sorted(cluster.state.dc_ports.items()):
        flags = 0
        if media_only:
            flags |= 1 << 1
        if dc_id == 203:
            flags |= 1 << 3
        opts.append(
            {
                "Flags": flags,
                "Ipv6": False,
                "MediaOnly": media_only,
                "TcpoOnly": False,
                "Cdn": dc_id == 203,
                "Static": False,
                "ThisPortOnly": False,
                "ID": dc_id,
                "IPAddress": cluster.host,
                "Port": port,
                "Secret": None,
            }
        )
    return opts


def _register_session_bytes(cluster: MultiDcMockCluster, seed: int) -> bytes:
    auth_key = make_deterministic_bytes(256, seed=seed)
    auth_key_id = struct.unpack("<q", hashlib.sha1(auth_key).digest()[12:20])[0]
    cluster.state.auth_keys[auth_key_id] = auth_key
    cluster.state.authorized_keys.add(auth_key_id)
    return build_gotd_session_json(
        1,
        cluster.dc1_endpoint,
        auth_key,
        dc_options=_cluster_dc_options(cluster),
    )


@pytest.mark.feature("F09", "F10", "F11", "F19")
def test_t3_recover_backup_tdl_then_sigkill_dl_continue_and_rebackup(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """`recover` -> mid-`dl` `SIGKILL` -> `dl --continue` -> `backup` keeps 0600 & WAL integrity."""
    out_dir = sandbox.workdir / "recover_dl"
    out_dir.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        sess_bytes = _register_session_bytes(cluster, seed=390)
        seed_backup = write_backup_tdl(
            sandbox.workdir / "seed.backup.tdl",
            {"default": {"app": b"desktop", "session": sess_bytes}},
        )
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

        rebackup = sandbox.workdir / "after.backup.tdl"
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


@pytest.mark.feature("F08", "F09", "F10", "F11", "F19")
def test_t3_migrate_bolt_and_file_kv_multi_ns_then_resumed_dl(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
    tdl_go_bin: Path,
) -> None:
    """Migrate legacy Go `file` KV and multi-ns `bbolt` storage -> 0600 SQLite WAL -> `dl -n work`."""
    out_work = sandbox.workdir / "work_dl"
    out_work.mkdir(parents=True, exist_ok=True)

    with MultiDcMockCluster() as cluster:
        sess_default = _register_session_bytes(cluster, seed=392)
        sess_work = _register_session_bytes(cluster, seed=393)
        sess_file = _register_session_bytes(cluster, seed=394)
        _, expected_sha = seed_file(
            cluster,
            file_id=31002,
            dc_id=2,
            size=128 * 1024,
            seed=395,
            msg_id=11,
            file_name="bolt_work_dl.bin",
        )

        kv_json = write_file_kv(
            sandbox.workdir / "legacy_file_kv.json",
            {"file_ns": {"app": b"desktop", "session": sess_file}},
        )
        bolt_dir = write_bolt_kv(
            sandbox.workdir / "legacy_bolt",
            {
                "default": {"app": b"desktop", "session": sess_default},
                "work": {"app": b"desktop", "session": sess_work},
            },
            go_bin=tdl_go_bin,
        )

        env = headless_env(sandbox, cluster.dc_map_env())
        for storage_spec in (f"type=file,path={kv_json}", f"type=bolt,path={bolt_dir}"):
            argv = [str(tdl_bin), "migrate", "--storage", storage_spec]
            with PtySession(argv, env=env, cwd=sandbox.workdir, cols=100, rows=28) as pty_sess:
                pty_sess.read_until(
                    re.compile(r"(overwrite|continue|migrate)", re.IGNORECASE),
                    timeout=10.0,
                )
                pty_sess.drain(idle_ms=60.0, max_s=0.3)
                pty_sess.send("y\r")
                rc = pty_sess.wait(timeout=15.0)
                output = pty_sess.raw_output.decode("utf-8", errors="replace")
                assert rc == 0, f"migrate ({storage_spec}) failed ({rc}):\n{output}"

        # Legacy source fixtures remain intact.
        assert kv_json.is_file()
        assert (bolt_dir / "default").is_file()
        assert (bolt_dir / "work").is_file()

        dbs = find_sqlite_dbs(sandbox)
        assert dbs, "Expected SQLite DBs after legacy migration"
        for db in dbs:
            assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)
            journal_mode, integrity = inspect_sqlite_wal_and_integrity(db)
            assert journal_mode == "wal"
            assert integrity == "ok"

        runner.run(
            ["-n", "work", "dl", "-u", "https://t.me/c/2001/11", "-d", str(out_work)],
            env=env,
            check=True,
        )
        files = non_part_files(out_work)
        assert len(files) == 1
        assert sha256_file(files[0]) == expected_sha
