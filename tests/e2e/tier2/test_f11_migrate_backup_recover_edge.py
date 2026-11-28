"""Feature F11 (Tier 2): Zstd bomb protection, corrupt archives, strict 0600 perms, declined migrate."""

from __future__ import annotations

import json
import re
import secrets
import subprocess
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
import zstandard as zstd
from harness.fixtures import (
    build_gotd_session_json,
    write_backup_tdl,
    write_bolt_kv,
    write_corrupted_file,
    write_file_kv,
)
from harness.pty_driver import PtySession
from helpers_m2 import (
    assert_mode_secure,
    write_custom_zstd_backup,
    write_zstd_bomb_backup_tdl,
)

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def _seed_good_namespace(runner: TdlRunner, sandbox: Sandbox) -> bytes:
    sess = build_gotd_session_json(1, "127.0.0.1:10443", secrets.token_bytes(256))
    seed_backup = write_backup_tdl(
        sandbox.workdir / "good_seed.backup.tdl",
        {"good": {"app": b"desktop", "session": sess}},
    )
    runner.run(["recover", "-f", str(seed_backup)]).assert_ok()
    return sess


def test_f11_t2_recover_rejects_zstd_decompression_bomb(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    _seed_good_namespace(runner, sandbox)

    bomb_path = write_zstd_bomb_backup_tdl(
        sandbox.workdir / "bomb.backup.tdl",
        uncompressed_bytes=128 * 1024 * 1024,
    )
    assert bomb_path.stat().st_size < 256 * 1024

    res = runner.run(["recover", "-f", str(bomb_path)], timeout=15.0)
    assert res.returncode != 0, "Expected zstd bomb backup to be rejected"
    combined = (res.stdout + res.stderr).lower()
    assert "panicked at" not in combined
    assert len(combined.strip()) > 0

    # Existing state must remain uncorrupted
    verify_path = sandbox.workdir / "after_bomb.backup.tdl"
    runner.run(["backup", "-d", str(verify_path)]).assert_ok()
    roundtrip = json.loads(zstd.ZstdDecompressor().decompress(verify_path.read_bytes()))
    assert "good" in roundtrip


def test_f11_t2_recover_rejects_corrupt_and_truncated_zstd_archive(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    _seed_good_namespace(runner, sandbox)

    valid_path = write_backup_tdl(
        sandbox.workdir / "valid.backup.tdl",
        {"evil": {"app": b"desktop"}},
    )
    valid_bytes = valid_path.read_bytes()
    truncated = write_corrupted_file(
        sandbox.workdir / "truncated.backup.tdl",
        valid_bytes[: max(1, len(valid_bytes) // 2)],
    )
    garbage = write_corrupted_file(
        sandbox.workdir / "garbage.backup.tdl",
        b"NOT_A_ZSTD_FRAME_" * 16,
    )

    for bad in (truncated, garbage):
        res = runner.run(["recover", "-f", str(bad)])
        assert res.returncode != 0, f"Expected failure recovering {bad}"
        assert "panicked at" not in (res.stdout + res.stderr).lower()

    verify_path = sandbox.workdir / "after_corrupt.backup.tdl"
    runner.run(["backup", "-d", str(verify_path)]).assert_ok()
    roundtrip = json.loads(zstd.ZstdDecompressor().decompress(verify_path.read_bytes()))
    assert "good" in roundtrip
    assert "evil" not in roundtrip


def test_f11_t2_recover_rejects_non_json_or_malformed_schema_inside_valid_zstd(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    _seed_good_namespace(runner, sandbox)

    non_json = write_custom_zstd_backup(
        sandbox.workdir / "non_json.backup.tdl",
        b"this is definitely not json",
    )
    bad_schema = write_custom_zstd_backup(
        sandbox.workdir / "bad_schema.backup.tdl",
        b'{"default":{"k":12345}}',
    )

    for bad in (non_json, bad_schema):
        res = runner.run(["recover", "-f", str(bad)])
        assert res.returncode != 0, f"Expected schema/JSON error on {bad}"
        assert "panicked at" not in (res.stdout + res.stderr).lower()


def test_f11_t2_recover_requires_file_flag_and_rejects_missing_file(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    res_no_flag = runner.run(["recover"])
    assert res_no_flag.returncode != 0
    assert (res_no_flag.stdout + res_no_flag.stderr).strip()

    missing = sandbox.workdir / "does_not_exist.backup.tdl"
    res_missing = runner.run(["recover", "-f", str(missing)])
    assert res_missing.returncode != 0
    assert "panicked at" not in (res_missing.stdout + res_missing.stderr).lower()


def test_f11_t2_backup_file_permissions_are_strict_0600(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    _seed_good_namespace(runner, sandbox)

    dst = sandbox.workdir / "strict_perm.backup.tdl"
    # Even under permissive umask 0000, Rust `tdl backup` must enforce 0600 on backup file
    proc = subprocess.run(
        [str(tdl_bin), "backup", "-d", str(dst)],
        env=sandbox.env(),
        cwd=str(sandbox.workdir),
        umask=0o000,
        capture_output=True,
        timeout=30.0,
        check=False,
    )
    assert proc.returncode == 0, (
        f"backup failed ({proc.returncode}):\n"
        f"{proc.stdout.decode(errors='replace')}\n{proc.stderr.decode(errors='replace')}"
    )
    assert_mode_secure(dst, expected_file_mode=0o600, expected_dir_mode=None)


def test_f11_t2_migrate_decline_confirmation_leaves_destination_unmodified(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
    tdl_go_bin: Path,
    tdl_target: str,
) -> None:
    sess_existing = build_gotd_session_json(1, "127.0.0.1:10443", secrets.token_bytes(256))
    sess_new = build_gotd_session_json(2, "127.0.0.1:10444", secrets.token_bytes(256))

    src_bolt = write_bolt_kv(
        sandbox.workdir / "src_bolt",
        {"overwrite_ns": {"app": b"desktop", "session": sess_new}},
        go_bin=tdl_go_bin,
    )

    argv = [str(tdl_bin), "migrate", "--storage", f"type=bolt,path={src_bolt}"]
    dst_file = sandbox.workdir / "dst_file_kv.json"
    if tdl_target == "go":
        write_file_kv(dst_file, {"existing": {"app": b"desktop", "session": sess_existing}})
        argv.extend(["--to", f"type=file,path={dst_file}"])
    else:
        existing_backup = write_backup_tdl(
            sandbox.workdir / "existing.backup.tdl",
            {"existing": {"app": b"desktop", "session": sess_existing}},
        )
        runner.run(["recover", "-f", str(existing_backup)]).assert_ok()

    with PtySession(argv, env=sandbox.env(), cwd=sandbox.workdir, cols=100, rows=28) as pty_sess:
        pty_sess.read_until(re.compile(r"(overwrite|continue|migrate)", re.IGNORECASE), timeout=10.0)
        pty_sess.drain(idle_ms=60.0, max_s=0.3)
        pty_sess.send("n\r")
        rc = pty_sess.wait(timeout=10.0)
        assert rc == 0

    if tdl_target == "go":
        parsed = json.loads(dst_file.read_text(encoding="utf-8"))
        assert "existing" in parsed
        assert "overwrite_ns" not in parsed
    else:
        verify_backup = sandbox.workdir / "declined_verify.backup.tdl"
        runner.run(["backup", "-d", str(verify_backup)]).assert_ok()
        parsed = json.loads(zstd.ZstdDecompressor().decompress(verify_backup.read_bytes()))
        assert "existing" in parsed
        assert "overwrite_ns" not in parsed
