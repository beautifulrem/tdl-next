"""Feature F11 (Tier 2): Zstd bomb protection, corrupt archives, strict 0600 perms."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
import zstandard as zstd

from harness.fixtures import (
    write_backup_tdl,
    write_corrupted_file,
)
from harness.mock_dc_client import MultiDcMockCluster
from helpers_state import (
    assert_mode_secure,
    headless_env,
    write_custom_zstd_backup,
    write_zstd_bomb_backup_tdl,
)
from helpers_pty import provision_mock_session

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier2


def _seed_good_namespace(runner: TdlRunner, sandbox: Sandbox) -> None:
    with MultiDcMockCluster() as cluster:
        provision_mock_session(runner, sandbox, cluster, namespace="good")


def test_f11_t2_recover_rejects_zstd_decompression_bomb(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    _seed_good_namespace(runner, sandbox)

    bomb_path = write_zstd_bomb_backup_tdl(
        sandbox.workdir / "bomb.backup.tdln",
        uncompressed_bytes=128 * 1024 * 1024,
    )
    assert bomb_path.stat().st_size < 256 * 1024

    res = runner.run(["recover", "-f", str(bomb_path)], env=headless_env(sandbox), timeout=15.0)
    assert res.returncode != 0, "Expected zstd bomb backup to be rejected"
    combined = (res.stdout + res.stderr).lower()
    assert "panicked at" not in combined
    assert len(combined.strip()) > 0

    # Existing state must remain uncorrupted
    verify_path = sandbox.workdir / "after_bomb.backup.tdln"
    runner.run(["backup", "-d", str(verify_path)], env=headless_env(sandbox)).assert_ok()
    roundtrip = json.loads(zstd.ZstdDecompressor().decompress(verify_path.read_bytes()))
    assert "good" in json.dumps(roundtrip)


def test_f11_t2_recover_rejects_corrupt_and_truncated_zstd_archive(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    _seed_good_namespace(runner, sandbox)

    valid_path = write_backup_tdl(
        sandbox.workdir / "valid.backup.tdln",
        {"evil": {"app": b"desktop"}},
    )
    valid_bytes = valid_path.read_bytes()
    truncated = write_corrupted_file(
        sandbox.workdir / "truncated.backup.tdln",
        valid_bytes[: max(1, len(valid_bytes) // 2)],
    )
    garbage = write_corrupted_file(
        sandbox.workdir / "garbage.backup.tdln",
        b"NOT_A_ZSTD_FRAME_" * 16,
    )

    for bad in (truncated, garbage):
        res = runner.run(["recover", "-f", str(bad)], env=headless_env(sandbox))
        assert res.returncode != 0, f"Expected failure recovering {bad}"
        assert "panicked at" not in (res.stdout + res.stderr).lower()

    verify_path = sandbox.workdir / "after_corrupt.backup.tdln"
    runner.run(["backup", "-d", str(verify_path)], env=headless_env(sandbox)).assert_ok()
    roundtrip = json.loads(zstd.ZstdDecompressor().decompress(verify_path.read_bytes()))
    serialized = json.dumps(roundtrip)
    assert "good" in serialized
    assert "evil" not in serialized


def test_f11_t2_recover_rejects_non_json_or_malformed_schema_inside_valid_zstd(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    _seed_good_namespace(runner, sandbox)

    non_json = write_custom_zstd_backup(
        sandbox.workdir / "non_json.backup.tdln",
        b"this is definitely not json",
    )
    bad_schema = write_custom_zstd_backup(
        sandbox.workdir / "bad_schema.backup.tdln",
        b'{"default":{"k":12345}}',
    )

    for bad in (non_json, bad_schema):
        res = runner.run(["recover", "-f", str(bad)], env=headless_env(sandbox))
        assert res.returncode != 0, f"Expected schema/JSON error on {bad}"
        assert "panicked at" not in (res.stdout + res.stderr).lower()


def test_f11_t2_recover_requires_file_flag_and_rejects_missing_file(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    res_no_flag = runner.run(["recover"], env=headless_env(sandbox))
    assert res_no_flag.returncode != 0
    assert (res_no_flag.stdout + res_no_flag.stderr).strip()

    missing = sandbox.workdir / "does_not_exist.backup.tdln"
    res_missing = runner.run(["recover", "-f", str(missing)], env=headless_env(sandbox))
    assert res_missing.returncode != 0
    assert "panicked at" not in (res_missing.stdout + res_missing.stderr).lower()


def test_f11_t2_backup_file_permissions_are_strict_0600(
    tdl_bin: Path,
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    _seed_good_namespace(runner, sandbox)

    dst = sandbox.workdir / "strict_perm.backup.tdln"
    # Even under permissive umask 0000, Rust `tdl backup` must enforce 0600 on backup file
    proc = subprocess.run(
        [str(tdl_bin), "backup", "-d", str(dst)],
        env=headless_env(sandbox),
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
