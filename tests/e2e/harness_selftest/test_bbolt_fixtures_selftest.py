from __future__ import annotations

import json
import secrets
from pathlib import Path

import pytest
import zstandard as zstd
from harness.fixtures import (
    TdataAccount,
    build_bbolt_v2,
    build_gotd_session_json,
    write_backup_tdl,
    write_bolt_kv,
    write_legacy_kv,
    write_tdata,
)
from harness.pty_driver import PtySession
from helpers_m2 import headless_env

pytestmark = pytest.mark.selftest


def test_pure_python_bbolt_and_backup_fixtures_import_cleanly(
    runner, tdl_bin: Path, sandbox
) -> None:
    auth_key = secrets.token_bytes(256)
    sess = build_gotd_session_json(1, "127.0.0.1:10443", auth_key)
    meta = {
        "default": {"app": b"desktop", "session": sess},
        "work": {"app": b"desktop", "session": sess},
    }

    raw_bbolt = build_bbolt_v2(meta)
    assert len(raw_bbolt) >= 4096 * 4

    backup_in = write_backup_tdl(sandbox.workdir / "in.backup.tdl", meta)
    env = headless_env(sandbox)
    runner.run(["recover", "-f", str(backup_in)], env=env).assert_ok()

    backup_out = sandbox.workdir / "out.backup.tdl"
    runner.run(["backup", "-d", str(backup_out)], env=env).assert_ok()
    roundtrip = json.loads(zstd.ZstdDecompressor().decompress(backup_out.read_bytes()))
    assert {"default", "work"}.issubset(roundtrip.keys())

    bolt_dir = write_bolt_kv(sandbox.workdir / "bolt_helper", meta)
    assert (bolt_dir / "default").is_file() and (bolt_dir / "work").is_file()
    runner.run(
        ["migrate", "--storage", f"type=bolt,path={bolt_dir}", "--to", "sqlite", "-y"],
        env=env,
    ).assert_ok()

    legacy_db = write_legacy_kv(sandbox.workdir / "legacy.kv", meta)
    assert legacy_db.is_file()


def test_python_generated_tdata_imports_via_pty(tdl_bin: Path, sandbox) -> None:
    tdata_root = sandbox.workdir / "tgdesktop"
    tdata_dir = tdata_root / "tdata"
    acc = TdataAccount(user_id=778899, main_dc=2, dc_keys={2: secrets.token_bytes(256)})
    write_tdata(tdata_dir, accounts=[acc], passcode=b"secret", suffix="s")

    argv = [
        str(tdl_bin),
        "login",
        "-T",
        "desktop",
        "-d",
        str(tdata_root),
        "-p",
        "secret",
    ]
    with PtySession(
        argv, env=headless_env(sandbox), cwd=sandbox.workdir, cols=100, rows=28
    ) as pty_sess:
        pty_sess.read_until("778899", timeout=10.0)
        pty_sess.drain(idle_ms=100.0, max_s=0.5)
        pty_sess.send_key("Enter")
        pty_sess.read_until(r"(?i)logout", timeout=10.0)
        pty_sess.drain(idle_ms=100.0, max_s=0.5)
        pty_sess.send("n\r")
        assert pty_sess.wait(timeout=10.0) == 0
