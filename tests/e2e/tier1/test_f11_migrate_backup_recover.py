"""Feature F11 (Tier 1): Legacy Go `tdl` migration, backup, recover, and auto-import."""

from __future__ import annotations

import base64
import json
import re
import secrets
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
import zstandard as zstd
from harness.fixtures import (
    build_gotd_session_json,
    write_backup_tdl,
    write_bolt_kv,
    write_file_kv,
    write_legacy_kv,
)
from harness.pty_driver import PtySession
from helpers_m2 import assert_mode_secure, find_sqlite_dbs

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier1


def _sample_meta() -> dict[str, dict[str, bytes]]:
    sess_default = build_gotd_session_json(1, "127.0.0.1:10443", secrets.token_bytes(256))
    sess_alt = build_gotd_session_json(2, "127.0.0.1:10444", secrets.token_bytes(256))
    return {
        "default": {
            "app": b"desktop",
            "session": sess_default,
        },
        "alt": {
            "app": b"desktop",
            "session": sess_alt,
        },
    }


def _decode_backup(path: Path) -> dict[str, dict[str, str]]:
    raw = zstd.ZstdDecompressor().decompress(path.read_bytes())
    parsed = json.loads(raw.decode("utf-8"))
    assert isinstance(parsed, dict)
    return parsed


def test_f11_t1_backup_creates_valid_archive_at_custom_dst(
    runner: TdlRunner,
    sandbox: Sandbox,
    tdl_target: str,
) -> None:
    meta = {"default": _sample_meta()["default"]}
    in_backup = write_backup_tdl(sandbox.workdir / "seed.backup.tdl", meta)
    runner.run(["recover", "-f", str(in_backup)]).assert_ok()

    out_path = sandbox.workdir / "exports" / "custom.backup.tdl"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    runner.run(["backup", "-d", str(out_path)]).assert_ok()

    assert out_path.is_file()
    if tdl_target != "go":
        assert_mode_secure(out_path, expected_file_mode=0o600, expected_dir_mode=None)

    decoded = _decode_backup(out_path)
    assert "default" in decoded
    assert decoded["default"]["app"] == base64.b64encode(b"desktop").decode("ascii")
    assert "session" in decoded["default"]


def test_f11_t1_backup_default_filename_in_workdir(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    meta = {"default": _sample_meta()["default"]}
    in_backup = write_backup_tdl(sandbox.workdir / "in" / "seed.backup.tdl", meta)
    runner.run(["recover", "-f", str(in_backup)]).assert_ok()

    runner.run(["backup"]).assert_ok()

    backups = list(sandbox.workdir.glob("*.backup.tdl"))
    assert len(backups) == 1, f"Expected 1 default backup file, found {backups}"
    assert re.match(r"^\d{4}-\d{2}-\d{2}-\d{2}_\d{2}_\d{2}\.backup\.tdl$", backups[0].name)
    decoded = _decode_backup(backups[0])
    assert "default" in decoded


def test_f11_t1_recover_restores_multiple_namespaces_from_go_backup(
    runner: TdlRunner,
    sandbox: Sandbox,
    tdl_target: str,
) -> None:
    meta = _sample_meta()
    in_backup = write_backup_tdl(sandbox.workdir / "multi.backup.tdl", meta)

    runner.run(["recover", "-f", str(in_backup)]).assert_ok()

    verify_backup = sandbox.workdir / "roundtrip.backup.tdl"
    runner.run(["backup", "-d", str(verify_backup)]).assert_ok()
    decoded = _decode_backup(verify_backup)
    assert {"default", "alt"}.issubset(decoded.keys())
    assert decoded["default"]["app"] == base64.b64encode(b"desktop").decode("ascii")
    assert decoded["alt"]["app"] == base64.b64encode(b"desktop").decode("ascii")

    if tdl_target != "go":
        acct = runner.run(["account", "ls", "--json"]).assert_ok()
        assert "default" in acct.stdout and "alt" in acct.stdout


def test_f11_t1_migrate_imports_go_bolt_directory(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
    tdl_go_bin: Path,
    tdl_target: str,
) -> None:
    meta = {
        "default": _sample_meta()["default"],
        "work": _sample_meta()["alt"],
    }
    bolt_dir = write_bolt_kv(sandbox.workdir / "legacy_bolt", meta, go_bin=tdl_go_bin)
    assert (bolt_dir / "default").is_file()
    assert (bolt_dir / "work").is_file()

    argv = [str(tdl_bin), "migrate", "--storage", f"type=bolt,path={bolt_dir}"]
    dst_file = sandbox.workdir / "migrated.json"
    if tdl_target == "go":
        argv.extend(["--to", f"type=file,path={dst_file}"])

    with PtySession(argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28) as pty_sess:
        pty_sess.read_until(re.compile(r"(overwrite|continue|migrate)", re.IGNORECASE), timeout=10.0)
        pty_sess.drain(idle_ms=60.0, max_s=0.3)
        pty_sess.send("y\r")
        rc = pty_sess.wait(timeout=15.0)
        output = pty_sess.raw_output.decode("utf-8", errors="replace")
        assert rc == 0, f"migrate from bolt failed ({rc}):\n{output}"

    # Source bolt directory must remain intact
    assert (bolt_dir / "default").is_file()
    assert (bolt_dir / "work").is_file()

    if tdl_target == "go":
        migrated = json.loads(dst_file.read_text(encoding="utf-8"))
        assert {"default", "work"}.issubset(migrated.keys())
    else:
        dbs = find_sqlite_dbs(sandbox)
        assert dbs, "Expected SQLite DB after migrating bolt storage"
        for db in dbs:
            assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)
        acct = runner.run(["account", "ls", "--json"]).assert_ok()
        assert "default" in acct.stdout and "work" in acct.stdout


def test_f11_t1_migrate_imports_go_file_kv_json(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
    tdl_target: str,
) -> None:
    meta = {"default": _sample_meta()["default"]}
    kv_json = write_file_kv(sandbox.workdir / "legacy_kv.json", meta)
    assert (kv_json.stat().st_mode & 0o777) == 0o644

    argv = [str(tdl_bin), "migrate", "--storage", f"type=file,path={kv_json}"]
    dst_bolt = sandbox.workdir / "migrated_bolt"
    if tdl_target == "go":
        argv.extend(["--to", f"type=bolt,path={dst_bolt}"])

    with PtySession(argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28) as pty_sess:
        pty_sess.read_until(re.compile(r"(overwrite|continue|migrate)", re.IGNORECASE), timeout=10.0)
        pty_sess.drain(idle_ms=60.0, max_s=0.3)
        pty_sess.send("y\r")
        rc = pty_sess.wait(timeout=15.0)
        output = pty_sess.raw_output.decode("utf-8", errors="replace")
        assert rc == 0, f"migrate from file kv failed ({rc}):\n{output}"

    if tdl_target == "go":
        assert (dst_bolt / "default").is_file()
    else:
        dbs = find_sqlite_dbs(sandbox)
        assert dbs
        for db in dbs:
            assert_mode_secure(db, expected_file_mode=0o600, expected_dir_mode=0o700)
        acct = runner.run(["account", "ls", "--json"]).assert_ok()
        assert "default" in acct.stdout


def test_f11_t1_auto_import_legacy_data_kv_on_startup(
    runner: TdlRunner,
    sandbox: Sandbox,
    tdl_go_bin: Path,
    tdl_target: str,
) -> None:
    meta = {"default": _sample_meta()["default"]}
    legacy_path = sandbox.home / ".tdl" / "data.kv"
    write_legacy_kv(legacy_path, meta, go_bin=tdl_go_bin)
    assert legacy_path.is_file()

    if tdl_target == "go":
        out_backup = sandbox.workdir / "auto_imported.backup.tdl"
        runner.run(["backup", "-d", str(out_backup)]).assert_ok()
        decoded = _decode_backup(out_backup)
        assert "default" in decoded
    else:
        acct = runner.run(["account", "ls", "--json"]).assert_ok()
        assert "default" in acct.stdout
