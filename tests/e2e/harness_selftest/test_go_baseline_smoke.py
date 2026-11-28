from __future__ import annotations

import json
import secrets
from pathlib import Path

import pytest
import zstandard as zstd
from harness.fixtures import (
    TdataAccount,
    build_gotd_session_json,
    write_backup_tdl,
    write_bolt_kv,
    write_legacy_kv,
    write_tdata,
)
from harness.pty_driver import PtySession

pytestmark = pytest.mark.selftest


def test_go_baseline_version_help_and_recover_backup_roundtrip(
    go_runner, tdl_go_bin: Path, sandbox
) -> None:
    ver = go_runner.run(["version"]).assert_ok()
    assert "Version:" in ver.stdout

    hlp = go_runner.run(["--help"]).assert_ok()
    assert "download" in hlp.stdout and "upload" in hlp.stdout

    # Python-generated .backup.tdl -> Go `recover` into `bolt` and `file` storage -> Go `backup`
    auth_key = secrets.token_bytes(256)
    sess = build_gotd_session_json(1, "127.0.0.1:10443", auth_key)
    meta = {
        "default": {
            "app": b"desktop",
            "session": sess,
        }
    }
    backup_in = write_backup_tdl(sandbox.workdir / "in.backup.tdl", meta)
    bolt_dir = sandbox.workdir / "bolt_data"
    go_runner.run(
        ["recover", "-f", str(backup_in), "--storage", f"type=bolt,path={bolt_dir}"]
    ).assert_ok()
    assert (bolt_dir / "default").is_file()

    backup_out = sandbox.workdir / "out.backup.tdl"
    go_runner.run(
        ["backup", "-d", str(backup_out), "--storage", f"type=bolt,path={bolt_dir}"]
    ).assert_ok()
    assert backup_out.is_file()
    roundtrip = json.loads(zstd.ZstdDecompressor().decompress(backup_out.read_bytes()))
    assert roundtrip["default"]["app"] == "ZGVza3RvcA=="
    assert "session" in roundtrip["default"]

    # Also verify `write_bolt_kv` and `write_legacy_kv` helpers directly
    bolt_dir2 = write_bolt_kv(sandbox.workdir / "bolt_helper", meta, go_bin=tdl_go_bin)
    assert (bolt_dir2 / "default").is_file()
    legacy_db = write_legacy_kv(sandbox.workdir / "legacy.kv", meta, go_bin=tdl_go_bin)
    assert legacy_db.is_file()


def test_go_baseline_imports_python_generated_tdata_via_pty(
    tdl_go_bin: Path, sandbox
) -> None:
    tdata_root = sandbox.workdir / "tgdesktop"
    tdata_dir = tdata_root / "tdata"
    acc = TdataAccount(user_id=778899, main_dc=2, dc_keys={2: secrets.token_bytes(256)})
    write_tdata(tdata_dir, accounts=[acc], passcode=b"secret", suffix="s")

    bolt_dir = sandbox.workdir / "imported_bolt"
    argv = [
        str(tdl_go_bin),
        "login",
        "-T",
        "desktop",
        "-d",
        str(tdata_root),
        "-p",
        "secret",
        "--storage",
        f"type=bolt,path={bolt_dir}",
    ]
    with PtySession(argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28) as pty_sess:
        pty_sess.read_until("778899", timeout=10.0)
        pty_sess.drain(idle_ms=100.0, max_s=0.5)
        pty_sess.send_key("Enter")
        pty_sess.read_until(r"Do you want to logout.*\(y/N\)", timeout=10.0)
        pty_sess.drain(idle_ms=100.0, max_s=0.5)
        pty_sess.send("n\r")
        rc = pty_sess.wait(timeout=10.0)
        assert rc == 0
        assert pty_sess.slave_termios_is_canonical_echo() is True
    assert (bolt_dir / "default").is_file()
