"""Tier 4 Scenario 05: Legacy Go tdl (bbolt, file, .backup.tdl) -> migrate/backup/recover -> resumed dl."""

from __future__ import annotations

import hashlib
import json
import re
import signal
import struct
import time
from pathlib import Path

import pytest
import zstandard as zstd
from conftest import Sandbox
from harness.cli import TdlRunner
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

pytestmark = pytest.mark.tier4


def _dc_options_from_cluster(cluster: MultiDcMockCluster) -> list[dict[str, object]]:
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


def _register_session_entry(
    cluster: MultiDcMockCluster,
    *,
    seed: int,
) -> dict[str, bytes]:
    auth_key = make_deterministic_bytes(256, seed=seed)
    auth_key_id = struct.unpack("<q", hashlib.sha1(auth_key).digest()[12:20])[0]
    cluster.state.auth_keys[auth_key_id] = auth_key
    cluster.state.authorized_keys.add(auth_key_id)
    sess = build_gotd_session_json(
        1,
        cluster.dc1_endpoint,
        auth_key,
        dc_options=_dc_options_from_cluster(cluster),
    )
    return {"app": b"desktop", "session": sess}


def test_t4_s05_legacy_go_migrate_backup_recover_and_resumed_dl(
    tdl_bin: Path,
    tdl_go_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """E2E S05: Go bbolt/file/.backup.tdl -> Rust migrate -> 0600 backup -> recover -> WAL SIGKILL resume."""
    with MultiDcMockCluster() as cluster:
        _, expected_sha = seed_file(
            cluster,
            file_id=40501,
            dc_id=2,
            size=2 * 1024 * 1024,
            seed=501,
            msg_id=11,
            file_name="legacy_resumed.bin",
        )
        meta_bolt = {
            "default": _register_session_entry(cluster, seed=51),
            "work": _register_session_entry(cluster, seed=52),
        }
        meta_file = {"file_ns": _register_session_entry(cluster, seed=53)}

        bolt_dir = write_bolt_kv(
            sandbox.workdir / "go_bolt", meta_bolt, go_bin=tdl_go_bin
        )
        assert (bolt_dir / "default").is_file()
        assert (bolt_dir / "work").is_file()

        file_kv = write_file_kv(sandbox.workdir / "go_file.json", meta_file)
        assert (file_kv.stat().st_mode & 0o777) == 0o644

        seed_backup = write_backup_tdl(
            sandbox.workdir / "seed_legacy.backup.tdl", meta_bolt
        )
        assert seed_backup.is_file()

        # 1. Migrate Go bbolt storage into primary headless sandbox.
        env = headless_env(sandbox, cluster.dc_map_env())
        with PtySession(
            [str(tdl_bin), "migrate", "--storage", f"type=bolt,path={bolt_dir}"],
            env=env,
            cwd=sandbox.workdir,
            cols=100,
            rows=28,
        ) as pty_sess:
            pty_sess.read_until(
                re.compile(r"(overwrite|continue|migrate)", re.IGNORECASE),
                timeout=10.0,
            )
            pty_sess.drain(idle_ms=60.0, max_s=0.3)
            pty_sess.send("y\r")
            rc = pty_sess.wait(timeout=15.0)
            assert rc == 0, f"migrate from Go bolt failed ({rc}):\n{pty_sess.raw_output!r}"

        # Also verify file KV migration in an isolated sub-sandbox.
        file_sb = Sandbox.create(sandbox.root / "file_mig_sb")
        file_runner = TdlRunner(tdl_bin, file_sb)
        try:
            with PtySession(
                [str(tdl_bin), "migrate", "--storage", f"type=file,path={file_kv}"],
                env=headless_env(file_sb, cluster.dc_map_env()),
                cwd=file_sb.workdir,
                cols=100,
                rows=28,
            ) as pty_file:
                pty_file.read_until(
                    re.compile(r"(overwrite|continue|migrate)", re.IGNORECASE),
                    timeout=10.0,
                )
                pty_file.drain(idle_ms=60.0, max_s=0.3)
                pty_file.send("y\r")
                assert pty_file.wait(timeout=15.0) == 0
            file_acct = file_runner.run(
                ["account", "ls", "--json"], env=headless_env(file_sb)
            ).assert_ok()
            assert "file_ns" in file_acct.stdout
        finally:
            file_runner.cleanup()

        # 2. Export backup from migrated primary sandbox and verify strict 0600 permissions.
        backup_out = sandbox.workdir / "migrated.backup.tdl"
        runner.run(["backup", "-d", str(backup_out)], env=env, check=True)
        assert_mode_secure(backup_out, expected_file_mode=0o600, expected_dir_mode=None)
        decoded = json.loads(
            zstd.ZstdDecompressor().decompress(backup_out.read_bytes()).decode("utf-8")
        )
        assert {"default", "work"}.issubset(decoded.keys())

        # 3. Recover into a fresh wiped sandbox, verify 0600/WAL, and resume SIGKILL'd dl.
        clean_sb = Sandbox.create(sandbox.root / "clean_recovered")
        clean_runner = TdlRunner(tdl_bin, clean_sb)
        try:
            clean_env = headless_env(clean_sb, cluster.dc_map_env())
            clean_runner.run(
                ["recover", "-f", str(backup_out)], env=clean_env, check=True
            )

            dbs = find_sqlite_dbs(clean_sb)
            assert dbs
            for db in dbs:
                assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)
                journal, integrity = inspect_sqlite_wal_and_integrity(db)
                assert journal == "wal"
                assert integrity == "ok"

            dl_dir = clean_sb.workdir / "resumed_dl"
            dl_dir.mkdir(parents=True, exist_ok=True)
            cluster.faults.inject_stall("upload.getFile", stall_seconds=0.0, times=1)
            cluster.faults.inject_stall("upload.getFile", stall_seconds=6.0, times=4)

            proc = clean_runner.spawn(
                ["-n", "work", "dl", "-u", "https://t.me/c/2001/11", "-t", "1", "-d", str(dl_dir)],
                env=clean_env,
            )
            deadline = time.monotonic() + 15.0
            while time.monotonic() < deadline:
                if (
                    sum(1 for e in cluster.state.audit_log if e.rpc_name == "upload.getFile") >= 1
                    and part_files(dl_dir)
                ):
                    break
                time.sleep(0.03)
            else:
                clean_runner.kill_and_collect(proc, sig=signal.SIGKILL, timeout=5.0)
                raise AssertionError("Timed out waiting for chunk + .part before SIGKILL")

            time.sleep(0.15)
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
        finally:
            clean_runner.cleanup()

